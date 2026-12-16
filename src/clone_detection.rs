//! Native token-based clone detection (Rabin-Karp).
//!
//! - Parse each file with tree-sitter, extract leaf tokens
//! - Hash sliding windows of `min_tokens` tokens (`[rules.no-clones]`)
//! - Cross-file collisions with token-by-token verification = clones

use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tree_sitter::Parser;

use crate::config::Config;
use crate::cross_file_cache::{CacheDir, Consumer, Detector, FileVisit, PerFile};
use crate::diagnostic::{Diagnostic, Severity};
use crate::files::{Language, SourceFile};
use crate::parsing::{self, SharedParse};

pub const RULE_ID: &str = "no-clones";
/// Polynomial multiplier for the sliding-window Rabin-Karp hash.
const WINDOW_HASH_MULT: u64 = 6_364_136_223_846_793_005;
const BUCKET_SATURATED: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Token {
    kind_id: u16,
    start_byte: usize,
    end_byte: usize,
    line: usize,
    hash: u64,
}

/// A `Token` as `tokenize_file` emits and the cache stores it: the line and
/// hash are recomputed from the source by `expand_tokens`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LeafToken {
    kind_id: u16,
    /// tree-sitter byte offsets are `u32`.
    start_byte: u32,
    len: u32,
}

struct FileTokens {
    source: Arc<str>,
    tokens: Vec<Token>,
}

impl FileTokens {
    fn text(&self, token: &Token) -> &[u8] {
        &self.source.as_bytes()[token.start_byte..token.end_byte]
    }
}

struct Occurrence {
    file_idx: usize,
    start_token: usize,
    start_line: usize,
}

// (reporter_fi, reporter_tok_start, reporter_line, canonical_fi, canonical_tok_start, canonical_line)
type RawClone = (usize, usize, usize, usize, usize, usize);

/// Catalog entry only; `main.rs` runs the detector itself.
pub fn register() -> crate::rules::RuleDef {
    crate::rules::RuleDef {
        meta: crate::rules::meta::RuleMeta {
            id: RULE_ID,
            description: "A block of 100 or more tokens must not be duplicated across files.",
            remediation: "Extract the duplicated block into a shared function or module.",
            severity: Severity::Error,
            doc_url: None,
            categories: &["code-quality"],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        },
        backends: vec![],
    }
}

/// The clone pass, fed by `cross_file_cache::prepass`.
pub struct Pass<'f> {
    per_file: PerFile<'f, Option<Vec<LeafToken>>>,
    /// The first `reference_count` files are canonical candidates only: a
    /// clone never reports on them.
    reference_count: usize,
    min_tokens: usize,
    min_distinct_trigrams: usize,
}

impl<'f> Detector<'f> for Pass<'f> {
    fn new(
        files: &[&'f SourceFile],
        reference: &[&'f SourceFile],
        config: &Config,
        cache_dir: Option<&CacheDir>,
    ) -> Self {
        // One window serves all languages; lookup language is immaterial.
        let min_tokens = config.threshold(RULE_ID, "min_tokens", Language::TypeScript);
        let min_distinct_trigrams =
            config.threshold(RULE_ID, "min_distinct_trigrams", Language::TypeScript);
        assert!(
            min_tokens > 0,
            "config key `[rules.\"no-clones\"] min_tokens` must be at least 1"
        );

        // Sample/example/docs/fixture/bench directories hold intentionally
        // self-contained, duplicated code (multi-bundler demos, standalone sample
        // apps). Generated files (e.g. TanStack Router's `routeTree.gen.ts`) are
        // machine-emitted and structurally repetitive by design. Drop both up front
        // so a relaxed file is neither reported nor used as a canonical match, and
        // downstream `file_data`/`files` indices stay internally consistent.
        let is_checked = |file: &&SourceFile| {
            !crate::rules::file_ctx::scan_path(&file.path).is_relaxed_dir
                && !crate::rules::file_ctx::is_generated_path(&file.path)
        };
        // The first file seen is canonical, so references go first.
        let mut checked: Vec<&SourceFile> = reference.iter().copied().filter(is_checked).collect();
        let reference_count = checked.len();
        checked.extend(files.iter().copied().filter(is_checked));
        // Below two files there is nothing to compare: extract nothing.
        if checked.len() < 2 {
            checked.clear();
        }
        Self {
            per_file: PerFile::new(checked, cache_dir, RULE_ID, ()),
            reference_count,
            min_tokens,
            min_distinct_trigrams,
        }
    }

    fn finish(self) -> Vec<Diagnostic> {
        let files: Vec<&SourceFile> = self.per_file.files().to_vec();
        if files.len() < 2 {
            return vec![];
        }
        let file_data: Vec<Option<FileTokens>> = self
            .per_file
            .finish()
            .into_par_iter()
            .zip(&files)
            .map(|((source, tokens), file)| {
                let grammar_tag = grammar_family(file.language)?;
                let tokens = expand_tokens(&tokens?, source.as_bytes(), grammar_tag);
                Some(FileTokens { source, tokens })
            })
            .collect();

        let mut raw = find_raw_clones(&file_data, self.min_tokens, self.reference_count);
        merge_and_emit(
            &mut raw,
            &file_data,
            &files,
            self.min_tokens,
            self.min_distinct_trigrams,
        )
    }
}

impl Consumer for Pass<'_> {
    fn files(&self) -> &[&SourceFile] {
        self.per_file.files()
    }

    fn visit(&self, pos: usize, file: &mut FileVisit<'_>) {
        self.per_file.visit(pos, file, tokenize_file);
    }
}

/// Number of hash shards `find_raw_clones` fans out over. Each window hash
/// belongs to exactly one shard, and a shard processes its windows in the
/// same `(file, window)` order as a sequential scan would — so results are
/// identical to a single-threaded run, including first-seen-is-canonical
/// and bucket-saturation behaviour, which both only depend on the insertion
/// order *within* one bucket.
const FIND_SHARDS: u64 = 16;

/// Files before `first_reporter` are matched against but never report.
fn find_raw_clones(
    file_data: &[Option<FileTokens>],
    min_tokens: usize,
    first_reporter: usize,
) -> Vec<RawClone> {
    (0..FIND_SHARDS)
        .into_par_iter()
        .flat_map_iter(|shard| find_raw_clones_shard(file_data, shard, min_tokens, first_reporter))
        .collect()
}

/// Sequential scan restricted to windows whose hash lands in `shard`. The
/// rolling hash is recomputed per shard — a handful of integer ops per
/// window, far cheaper than sharing materialized hashes across threads.
fn find_raw_clones_shard(
    file_data: &[Option<FileTokens>],
    shard: u64,
    min_tokens: usize,
    first_reporter: usize,
) -> Vec<RawClone> {
    // Weight of the token leaving the window when rolling one step right, i.e.
    // `WINDOW_HASH_MULT^(min_tokens - 1)`.
    let k_pow: u64 = std::iter::repeat_n(WINDOW_HASH_MULT, min_tokens.saturating_sub(1))
        .fold(1, u64::wrapping_mul);

    let mut index: FxHashMap<u64, Vec<Occurrence>> = FxHashMap::default();
    let mut raw: Vec<RawClone> = Vec::new();

    for (fi, ft) in file_data.iter().enumerate() {
        let Some(ft) = ft else { continue };
        if ft.tokens.len() < min_tokens {
            continue;
        }
        // Rabin-Karp rolling hash: hash the first window in full, then derive
        // each subsequent window in O(1) by dropping the outgoing token and
        // folding in the incoming one. Yields the same value as `window_hash`
        // applied to each window, at ~min_tokens× less work.
        let n_windows = ft.tokens.len().saturating_sub(min_tokens).saturating_add(1);
        let mut wh = window_hash(&ft.tokens[0..min_tokens]);
        for start in 0..n_windows {
            if start > 0 {
                let outgoing = ft.tokens[start - 1].hash;
                let incoming = ft.tokens[start.saturating_add(min_tokens).saturating_sub(1)].hash;
                wh = wh
                    .wrapping_sub(outgoing.wrapping_mul(k_pow))
                    .wrapping_mul(WINDOW_HASH_MULT)
                    .wrapping_add(incoming);
            }

            // Mix the high bits in before sharding — the multiplicative
            // rolling hash concentrates entropy there.
            if (wh ^ (wh >> 32)) % FIND_SHARDS != shard {
                continue;
            }

            let bucket = index.entry(wh).or_default();

            if bucket.len() >= BUCKET_SATURATED {
                continue;
            }

            let mut matched = false;
            for occ in bucket.iter() {
                if occ.file_idx != fi
                    && let Some(ref canon_ft) = file_data[occ.file_idx]
                    && verify_tokens(ft, start, canon_ft, occ.start_token, min_tokens)
                {
                    // A reference window still matches, so it stays out of
                    // the bucket exactly as a reported one does.
                    if fi >= first_reporter {
                        raw.push((
                            fi,
                            start,
                            ft.tokens[start].line,
                            occ.file_idx,
                            occ.start_token,
                            occ.start_line,
                        ));
                    }
                    matched = true;
                    break;
                }
            }

            // Matched windows skip insertion — future duplicates match the canonical.
            if !matched {
                bucket.push(Occurrence {
                    file_idx: fi,
                    start_token: start,
                    start_line: ft.tokens[start].line,
                });
            }
        }
    }

    raw
}

fn verify_tokens(
    a: &FileTokens,
    a_start: usize,
    b: &FileTokens,
    b_start: usize,
    min_tokens: usize,
) -> bool {
    for i in 0..min_tokens {
        let ta = &a.tokens[a_start + i];
        let tb = &b.tokens[b_start + i];
        if ta.kind_id != tb.kind_id {
            return false;
        }
        if a.text(ta) != b.text(tb) {
            return false;
        }
    }
    true
}

/// Diversity gate. Counts distinct token-text trigrams across the
/// `[first_tok, last_tok]` range of `ft` (inclusive of the trailing
/// `min_tokens`-wide window starting at `last_tok`). Trigrams penalise
/// repeated subsequences — e.g. a registration table with four
/// `(Language::X, Backend::TreeSitter(Box::new(typescript::Check)))`
/// rows yields very few distinct trigrams, while genuine duplicated
/// logic (each statement carrying fresh identifiers) yields many.
/// The clone is rejected when the merged span has fewer than
/// `min_distinct_trigrams` distinct trigrams.
fn has_enough_distinct_texts(
    ft: &FileTokens,
    first_tok: usize,
    last_window_tok: usize,
    min_tokens: usize,
    min_distinct_trigrams: usize,
) -> bool {
    let last_tok = last_window_tok
        .saturating_add(min_tokens)
        .saturating_sub(1)
        .min(ft.tokens.len().saturating_sub(1));
    if last_tok < first_tok + 2 {
        return false;
    }
    let mut seen: FxHashSet<(&[u8], &[u8], &[u8])> = FxHashSet::default();
    for i in first_tok..=last_tok - 2 {
        let a = &ft.tokens[i];
        let b = &ft.tokens[i + 1];
        let c = &ft.tokens[i + 2];
        seen.insert((ft.text(a), ft.text(b), ft.text(c)));
        if seen.len() >= min_distinct_trigrams {
            return true;
        }
    }
    seen.len() >= min_distinct_trigrams
}

fn merge_and_emit(
    raw: &mut Vec<RawClone>,
    file_data: &[Option<FileTokens>],
    files: &[&SourceFile],
    min_tokens: usize,
    min_distinct_trigrams: usize,
) -> Vec<Diagnostic> {
    if raw.is_empty() {
        return vec![];
    }
    raw.sort_unstable();
    raw.dedup();

    struct Span {
        rfi: usize,
        rstart: usize,
        last_rstart: usize,
        rline: usize,
        cfi: usize,
        last_cstart: usize,
        cline: usize,
    }

    // Phase 1 — merge adjacent windows into spans, apply diversity gate.
    let mut spans: Vec<Span> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let (rfi, rstart, rline, cfi, cstart, cline) = raw[i];
        let mut last_rstart = rstart;
        let mut last_cstart = cstart;
        let mut j = i + 1;
        while j < raw.len() {
            let (nrfi, nrstart, _, ncfi, ncstart, _) = raw[j];
            if nrfi == rfi
                && ncfi == cfi
                && nrstart == last_rstart + 1
                && ncstart == last_cstart + 1
            {
                last_rstart = nrstart;
                last_cstart = ncstart;
                j += 1;
                continue;
            }
            break;
        }
        // Identifier-diversity gate — filters low-entropy boilerplate clones.
        let keep = file_data[rfi].as_ref().is_some_and(|ft| {
            has_enough_distinct_texts(ft, rstart, last_rstart, min_tokens, min_distinct_trigrams)
        });
        if keep {
            spans.push(Span {
                rfi,
                rstart,
                last_rstart,
                rline,
                cfi,
                last_cstart,
                cline,
            });
        }
        i = j;
    }

    if spans.is_empty() {
        return vec![];
    }

    // Phase 2 — suppress symmetric sibling pairs.
    // Eleven suppression criteria, any one is sufficient:
    //
    // A) Small-gap: few reporter tokens sit outside every window.
    //    The gap is > 0 and ≤ `sibling_gap_max`.
    //    It marks one load-bearing difference amid identical structure.
    //
    // B) Named complement: the two files live in the same directory and their
    //    stems form a known domain complement pair (deactivate/reactivate,
    //    enable/disable, …).  These implement symmetric operations that
    //    intentionally share query structure — the shared block is not
    //    accidental copy-paste.
    //
    // C) Locale variant: the two files are locale implementations for related
    //    variants of the same base language (e.g. `locale/ar-SA/…` vs
    //    `locale/ar-EG/…`) at the same relative sub-path.  Locale files for an
    //    overlapping language are expected to be structurally near-identical.
    //
    // D) Scaffold template variant: the two files live in the same directory
    //    under a scaffold/`template/` context and both follow the `with-*` /
    //    `without-*` feature-variant naming convention (e.g.
    //    `cli/template/.../with-auth-db.ts` vs `.../with-better-auth.ts`).
    //    Each variant is copied verbatim into a generated project, so their
    //    overlap is load-bearing, not accidental copy-paste.
    //
    // E) Test-spec siblings: both files are executable test specs (`.test.`/
    //    `.spec.`/… filename convention). Sibling specs intentionally duplicate
    //    setup scaffolding (test-runner imports, mock factories, fixture/response
    //    builders, per-route stub shapes) to stay self-contained — extracting a
    //    shared helper trades test locality and per-case type precision for DRY,
    //    which is the wrong trade in tests. Scoped to spec files: duplication in
    //    shared test infrastructure (`test-helpers/`, `fixtures/`, `__mocks__/`)
    //    is still flagged, because there extraction is the correct fix.
    //
    // F) Theme/palette variant: both files live in the same directory whose name
    //    is a theme/palette collection (`themes/`, `palette/`, `colors/`, …) and
    //    both are data files (`.yml`/`.yaml`/`.toml`/`.json`/`.ron`). Such files
    //    are parallel color-theme variants (e.g. catppuccin Mocha vs Macchiato)
    //    that share a key schema but hold distinct palette values — they ARE the
    //    data, not an abstraction over it, so the shared structure is intentional.
    //
    // G) Complete/streaming variant: the two paths are identical except for one
    //    segment that is `complete` on one side and `streaming` on the other
    //    (e.g. `bytes/complete.rs` vs `bytes/streaming.rs`, or
    //    `complete/tag.rs` vs `streaming/tag.rs`). Parser-combinator libraries
    //    (nom, winnow, …) deliberately ship two symmetric module trees that
    //    differ only in end-of-input handling (`complete` errors, `streaming`
    //    returns `Incomplete`); the near-identical bodies ARE the public-API
    //    design, not refactorable copy-paste.
    //
    // H) Architecture sibling: the two paths share an `arch/` ancestor (identical
    //    prefix up to an `arch` directory component) but the path component
    //    immediately following `arch` differs (e.g. `arch/x86_64/sse2/memchr.rs`
    //    vs `arch/wasm32/simd128/memchr.rs`). Rust systems crates (std, core,
    //    compiler-builtins, memchr, …) ship one subtree per CPU instruction set
    //    under `arch/<isa>/`, each using ISA-specific SIMD intrinsic types
    //    (`__m128i`, `uint8x16_t`, `v128`, …) but the same algorithm structure;
    //    unifying them would force runtime-dispatch overhead, so the parallel
    //    bodies are intentional. Keyed on the `arch` directory-convention token
    //    and the differing immediate child — never on ISA names — so two files
    //    under the SAME `arch/<isa>/` child stay flagged.
    //
    // I) Cross-Cargo-crate copy: the two files belong to DIFFERENT Cargo crate
    //    roots — each resolves to a distinct nearest-ancestor `Cargo.toml`. A
    //    standalone/"lite" workspace member deliberately copies code from another
    //    member to stay dependency-free (e.g. `regex-lite` copying
    //    `regex-automata`'s interpolation, or `regex-automata` mirroring
    //    `regex-syntax`'s `Look` types). The only `no-clones` remedy — extracting
    //    a shared module — would force the cross-crate dependency the author
    //    avoided. Files with no enclosing `Cargo.toml` (non-Rust trees, or
    //    sources outside any crate) resolve to `None` and are never suppressed
    //    here, so same-crate duplication and all non-Rust behavior are unchanged.
    //
    // J) Cross-npm-package copy: the two files resolve to DIFFERENT nearest-
    //    ancestor `package.json` roots AND occupy the SAME relative path within
    //    their respective packages (e.g. both `src/useMutationState.ts`). Sibling
    //    npm packages in a monorepo (`@tanstack/react-query` vs
    //    `@tanstack/preact-query`) deliberately copy a framework-adapter layer
    //    from each other to stay dependency-isolated; the only `no-clones` remedy
    //    — extracting a shared package — would force the cross-package dependency
    //    the authors avoided. Both conditions are required: a differing relative
    //    path keeps genuine cross-package duplication flagged, and a shared
    //    package root (same `package.json`) keeps intra-package duplication
    //    flagged. Files with no enclosing `package.json` resolve to `None` and are
    //    never suppressed here.
    //
    // K) Rust inline-test-module clone: BOTH endpoints of the span resolve to an
    //    AST node inside a Rust `#[cfg(test)]` module (or `#[test]` fn). This is
    //    criterion E's structural analogue for Rust's idiomatic inline
    //    `#[cfg(test)] mod tests` layout, which the filename-based `.test.`/
    //    `.spec.` convention cannot see: sibling test modules intentionally carry
    //    their own assertion macros / fixtures (e.g. an `assert_pixels_eq!`
    //    duplicated across two modules' tests) to stay self-contained, so their
    //    shared blocks are not shippable duplication. Decided per span so a clone
    //    with one endpoint in production code — even in the same file pair — still
    //    flags; only spans whose every occurrence is test-only are suppressed.
    let mut suppressed = FxHashSet::<usize>::default();
    {
        let mut by_pair: FxHashMap<(usize, usize), Vec<usize>> = FxHashMap::default();
        for (idx, s) in spans.iter().enumerate() {
            by_pair.entry((s.rfi, s.cfi)).or_default().push(idx);
        }
        let mut crate_root_memo: FxHashMap<usize, Option<std::path::PathBuf>> =
            FxHashMap::default();
        let mut package_root_memo: FxHashMap<usize, Option<std::path::PathBuf>> =
            FxHashMap::default();
        // Criterion A threshold. Half a window, so it scales with `min_tokens`.
        let sibling_gap_max = min_tokens / 2;
        // Criterion K: re-parsed Rust trees for the test-context check, memoized
        // per file index — a file recurs across many pairs, so it is parsed once.
        let mut rust_parser = Parser::new();
        let mut rust_tree_memo: FxHashMap<usize, Option<tree_sitter::Tree>> = FxHashMap::default();
        for ((rfi, cfi), idxs) in &by_pair {
            let total = file_data[*rfi].as_ref().map_or(0, |ft| ft.tokens.len());
            let covered: usize = idxs
                .iter()
                .map(|&i| {
                    spans[i]
                        .last_rstart
                        .saturating_sub(spans[i].rstart)
                        .saturating_add(min_tokens)
                })
                .sum();
            let gap = total.saturating_sub(covered);
            let small_gap = gap > 0 && gap <= sibling_gap_max;
            let name_siblings =
                gap > 0 && are_symmetric_name_pair(&files[*rfi].path, &files[*cfi].path);
            let locale_variants = are_locale_variant_pair(&files[*rfi].path, &files[*cfi].path);
            let scaffold_variants =
                are_scaffold_template_pair(&files[*rfi].path, &files[*cfi].path);
            let test_spec_siblings = are_test_spec_siblings(&files[*rfi].path, &files[*cfi].path);
            let theme_variants = are_theme_palette_pair(&files[*rfi].path, &files[*cfi].path);
            let complete_streaming_variants =
                are_complete_streaming_pair(&files[*rfi].path, &files[*cfi].path);
            let arch_siblings = are_arch_sibling_pair(&files[*rfi].path, &files[*cfi].path);
            let cross_crate = is_cross_cargo_crate_pair(*rfi, *cfi, files, &mut crate_root_memo);
            let cross_npm = is_cross_npm_package_pair(*rfi, *cfi, files, &mut package_root_memo);
            if small_gap
                || name_siblings
                || locale_variants
                || scaffold_variants
                || test_spec_siblings
                || theme_variants
                || complete_streaming_variants
                || arch_siblings
                || cross_crate
                || cross_npm
            {
                suppressed.extend(idxs);
            } else if files[*rfi].language == Language::Rust
                && files[*cfi].language == Language::Rust
            {
                // Criterion K — per-span: suppress only spans whose reporter AND
                // canonical endpoints both sit inside a Rust `#[cfg(test)]`
                // context. Probe the LAST covered token of each side, not the
                // first: a matched window can begin on trailing punctuation of a
                // preceding production item (identical `}`/`;`/`)` tokens leak
                // into the window head), so the span's end is the reliable probe —
                // it sits inside the substantive duplicated body. `last_rstart` /
                // `last_cstart` are the final matched window-starts on each side.
                for &idx in idxs {
                    let s = &spans[idx];
                    let r_last = s.last_rstart.saturating_add(min_tokens).saturating_sub(1);
                    let c_last = s.last_cstart.saturating_add(min_tokens).saturating_sub(1);
                    if endpoint_in_rust_test_context(
                        s.rfi,
                        r_last,
                        file_data,
                        files,
                        &mut rust_parser,
                        &mut rust_tree_memo,
                    ) && endpoint_in_rust_test_context(
                        s.cfi,
                        c_last,
                        file_data,
                        files,
                        &mut rust_parser,
                        &mut rust_tree_memo,
                    ) {
                        suppressed.insert(idx);
                    }
                }
            }
        }
    }

    // Phase 3 — emit diagnostics for non-suppressed spans.
    spans
        .iter()
        .enumerate()
        .filter(|(idx, _)| !suppressed.contains(idx))
        .map(|(_, s)| {
            let lines = clone_line_span(file_data, s.rfi, s.rstart, s.last_rstart, min_tokens);
            Diagnostic {
                path: std::sync::Arc::from(files[s.rfi].path.as_path()),
                line: s.rline,
                column: 1,
                rule_id: RULE_ID.into(),
                message: format!(
                    "Duplicated block ({lines} lines) — also in `{}` at line {}.",
                    files[s.cfi].path.display(),
                    s.cline,
                ),
                severity: Severity::Error,
                span: None,
            }
        })
        .collect()
}

/// True when the clone endpoint starting at token index `tok` in Rust file `fi`
/// resolves to an AST node inside a `#[cfg(test)]` module or `#[test]` function.
///
/// Backs criterion K (Rust inline-test-module clones). The file's tree is
/// re-parsed on first use and memoized in `tree_memo` by file index, so a file
/// shared across many candidate pairs is parsed at most once. Only reached for
/// `.rs` endpoints of already-detected pairs — never in the hot scanning path.
fn endpoint_in_rust_test_context(
    fi: usize,
    tok: usize,
    file_data: &[Option<FileTokens>],
    files: &[&SourceFile],
    parser: &mut Parser,
    tree_memo: &mut FxHashMap<usize, Option<tree_sitter::Tree>>,
) -> bool {
    let Some(ft) = file_data[fi].as_ref() else {
        return false;
    };
    let Some(token) = ft.tokens.get(tok) else {
        return false;
    };
    let offset = token.start_byte;
    let tree = tree_memo.entry(fi).or_insert_with(|| {
        parsing::parse_with_grammar(parser, files[fi].language, ft.source.as_bytes())
    });
    let Some(tree) = tree.as_ref() else {
        return false;
    };
    tree.root_node()
        .descendant_for_byte_range(offset, offset)
        .is_some_and(|node| {
            crate::rules::rust_helpers::is_in_test_context(node, ft.source.as_bytes())
        })
}

fn clone_line_span(
    file_data: &[Option<FileTokens>],
    fi: usize,
    first_tok: usize,
    last_window_tok: usize,
    min_tokens: usize,
) -> usize {
    let Some(ref ft) = file_data[fi] else {
        debug_assert!(false, "clone_line_span called with None file_data[{fi}]");
        return min_tokens;
    };
    let first_line = ft.tokens[first_tok].line;
    let last_tok_idx = last_window_tok.saturating_add(min_tokens).saturating_sub(1);
    let last_line = if last_tok_idx < ft.tokens.len() {
        ft.tokens[last_tok_idx].line
    } else {
        ft.tokens.last().map_or(first_line, |t| t.line)
    };
    last_line.saturating_sub(first_line) + 1
}

// --- Symmetric-sibling detection ---

/// Returns true if `word` appears in `text` surrounded by non-alphanumeric
/// characters (or string boundaries), using byte-level comparison.
fn contains_word(text: &str, word: &str) -> bool {
    let tb = text.as_bytes();
    let wb = word.as_bytes();
    let wlen = wb.len();
    if wlen > tb.len() {
        return false;
    }
    for i in 0..=(tb.len() - wlen) {
        if &tb[i..i + wlen] == wb {
            let before_ok = i == 0 || !tb[i - 1].is_ascii_alphanumeric();
            let after_ok = i + wlen == tb.len() || !tb[i + wlen].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// Returns true when two paths are in the same directory and their stems form
/// a symmetric twin pair whose shared block is intentional API mirroring, not a
/// copy-paste clone. Two shapes qualify: a known complement pair
/// (e.g. `deactivate-product` / `reactivate-product`), or a sync/async twin
/// where one stem is exactly the other with a camelCase `Async`/`Sync` suffix
/// appended (`looseTuple` / `looseTupleAsync`, `parse` / `parseSync`) — the JS/TS
/// convention for the async mirror of a synchronous operation.
fn are_symmetric_name_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a.parent() != b.parent() {
        return false;
    }
    let stem_a = a
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let stem_b = b
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    const PAIRS: &[(&str, &str)] = &[
        ("deactivate", "reactivate"),
        ("enable", "disable"),
        ("publish", "unpublish"),
        ("lock", "unlock"),
        ("start", "stop"),
        ("open", "close"),
        ("add", "remove"),
        ("show", "hide"),
        ("mount", "unmount"),
        ("create", "delete"),
    ];
    for &(x, y) in PAIRS {
        if (contains_word(&stem_a, x) && contains_word(&stem_b, y))
            || (contains_word(&stem_a, y) && contains_word(&stem_b, x))
        {
            return true;
        }
    }
    // Sync/async twins: one stem is exactly the other with a camelCase `Async`
    // or `Sync` suffix appended (`parse` / `parseAsync`). Compared on the already
    // lowercased stems as a strict append, so a non-append near-miss like
    // `asyncHandler` / `handler` (a prefix, not a suffix) never pairs.
    for suffix in ["async", "sync"] {
        if stem_a.strip_suffix(suffix) == Some(stem_b.as_str())
            || stem_b.strip_suffix(suffix) == Some(stem_a.as_str())
        {
            return true;
        }
    }
    false
}

// --- Locale-variant detection ---

/// Path segment names that establish an i18n/localization context. The segment
/// directly following one of these is treated as a candidate locale code.
const LOCALE_CONTEXT_SEGMENTS: &[&str] = &["locale", "locales", "i18n", "translations", "lang"];

/// Extracts the base language subtag from a locale-code path segment, or `None`
/// if the segment is not locale-shaped. A locale code is one or more `-`/`_`
/// separated subtags whose first subtag is a 2–3 letter language code (BCP-47
/// `ar`, `ar-SA`, `zh-Hans-CN`, `be-tarask`); the base language is that first
/// subtag, lowercased.
fn locale_base_language(segment: &str) -> Option<String> {
    let first = segment.split(['-', '_']).next()?;
    let is_language_code =
        (2..=3).contains(&first.len()) && first.bytes().all(|b| b.is_ascii_alphabetic());
    if is_language_code {
        Some(first.to_ascii_lowercase())
    } else {
        None
    }
}

/// Returns true when both paths are locale implementations for variants of the
/// same base language at the same relative sub-path. The locale code may be a
/// directory segment — e.g. `locale/ar-SA/_lib/localize/index.ts` vs
/// `locale/ar-EG/_lib/localize/index.ts` (both base `ar`) — or a filename, e.g.
/// `locale/lang/ar-eg.ts` vs `locale/lang/ar.ts` (both base `ar`). Such files
/// implement the same i18n interface for an overlapping language and are expected
/// to be structurally near-identical, so their shared block must not be flagged
/// as a clone.
///
/// The match requires (a) an i18n context segment shared at the same position,
/// (b) locale-shaped code segments immediately after it that share a base
/// language, and (c) an identical remaining sub-path. When the code segment is
/// the final path component (a filename), its extension is stripped before the
/// base-language check. The base-language requirement keeps genuine duplication
/// between unrelated locales (`ar-SA` vs `fr-FR`) flagged.
fn are_locale_variant_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    let segs_a: Vec<&str> = a
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let segs_b: Vec<&str> = b
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();

    // Locale code lives immediately after the i18n context segment. Anchor on
    // the last such context segment so a `locale` package name earlier in the
    // path doesn't mis-anchor the code.
    let code_pos = |segs: &[&str]| -> Option<usize> {
        segs.iter()
            .rposition(|seg| LOCALE_CONTEXT_SEGMENTS.contains(&seg.to_ascii_lowercase().as_str()))
            .map(|ctx| ctx + 1)
            .filter(|&pos| pos < segs.len())
    };
    let (Some(pos_a), Some(pos_b)) = (code_pos(&segs_a), code_pos(&segs_b)) else {
        return false;
    };

    // Same context: identical prefix up to and including the context segment.
    if segs_a[..pos_a] != segs_b[..pos_b] {
        return false;
    }
    // Same relative sub-path after the locale-code segment.
    if segs_a[pos_a + 1..] != segs_b[pos_b + 1..] {
        return false;
    }
    // When the locale-code segment is the final path component it is a filename
    // (`ar-eg.ts`); strip its extension so the base-language check sees the code.
    let code = |segs: &[&str], pos: usize| -> String {
        let seg = segs[pos];
        if pos + 1 == segs.len() {
            seg.rsplit_once('.')
                .map_or(seg, |(stem, _)| stem)
                .to_string()
        } else {
            seg.to_string()
        }
    };
    // Locale-shaped code segments sharing a base language.
    match (
        locale_base_language(&code(&segs_a, pos_a)),
        locale_base_language(&code(&segs_b, pos_b)),
    ) {
        (Some(base_a), Some(base_b)) => base_a == base_b,
        _ => false,
    }
}

// --- Scaffold-template-variant detection ---

/// Path segment names that establish a scaffolding context, where a directory
/// holds one source file per feature combination to be copied verbatim into a
/// generated project. Matched as exact path segments (between `/` delimiters).
const SCAFFOLD_CONTEXT_SEGMENTS: &[&str] = &["template", "templates", "scaffold"];

/// True when a file stem follows the `with-*` / `without-*` feature-variant
/// naming convention used by scaffold CLIs (e.g. `with-auth-db`,
/// `without-tailwind`). The hyphen is required so a stem like `within` does not
/// match.
fn is_feature_variant_stem(stem: &str) -> bool {
    stem.starts_with("with-") || stem.starts_with("without-")
}

/// True when a path component is a scaffold context segment (`template`,
/// `templates`, `scaffold`), compared case-insensitively.
fn is_scaffold_context_segment(seg: &str) -> bool {
    SCAFFOLD_CONTEXT_SEGMENTS.contains(&seg.to_ascii_lowercase().as_str())
}

/// Returns true when two paths are scaffold template variants whose shared blocks
/// are load-bearing rather than refactorable copy-paste, in either of two shapes:
///
/// 1. **Same-directory feature variants** — both files live in the same directory
///    under a scaffold context segment and both stems follow the `with-*` /
///    `without-*` feature-variant convention (e.g. `with-auth-db.ts` /
///    `with-better-auth.ts`). Each is a standalone template copied verbatim into
///    a generated project for a given feature combination.
/// 2. **Sibling variant-directory subpaths** — the two paths are identical except
///    for exactly one directory segment (the variant directory, e.g. `tsx` vs
///    `sfc`), the remainder including the file name is identical, and a scaffold
///    context segment sits elsewhere on the shared path (e.g.
///    `template/.../tsx/src/locale/index.ts` vs `.../sfc/src/locale/index.ts`). A
///    CLI generator emits one self-contained project per variant directory, so a
///    byte-identical file copied into each cannot be hoisted to a shared module.
fn are_scaffold_template_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    is_same_dir_feature_variant_pair(a, b) || is_sibling_variant_subpath_pair(a, b)
}

/// Case 1 of [`are_scaffold_template_pair`]: both files share a parent directory
/// under a scaffold context segment and both stems follow the `with-*` /
/// `without-*` feature-variant convention.
fn is_same_dir_feature_variant_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a.parent() != b.parent() {
        return false;
    }
    let under_scaffold = a.components().any(|c| match c {
        std::path::Component::Normal(s) => s.to_str().is_some_and(is_scaffold_context_segment),
        _ => false,
    });
    if !under_scaffold {
        return false;
    }
    let variant_stem = |path: &std::path::Path| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .is_some_and(|s| is_feature_variant_stem(&s))
    };
    variant_stem(a) && variant_stem(b)
}

/// Normal path components as string slices, preserving the file extension so the
/// trailing file name is compared exactly (unlike [`path_segments_no_ext`]).
fn path_normal_segments(path: &std::path::Path) -> Vec<&str> {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect()
}

/// Case 2 of [`are_scaffold_template_pair`]: the two paths are identical except
/// for exactly one *directory* segment, and a scaffold context segment sits
/// elsewhere on the shared path. The single differing segment is the variant
/// directory; its name is irrelevant, so no variant names are enumerated.
///
/// The divergence must be a directory, not the trailing file name: a differing
/// file name (`index.ts` vs `main.ts`) is genuine duplication. Requiring every
/// other segment — including the file name — to match keeps duplication between
/// unrelated files, and multi-segment divergences, flagged.
fn is_sibling_variant_subpath_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    let segs_a = path_normal_segments(a);
    let segs_b = path_normal_segments(b);
    if segs_a.len() != segs_b.len() {
        return false;
    }
    let mut diff_pos: Option<usize> = None;
    for (i, (sa, sb)) in segs_a.iter().zip(segs_b.iter()).enumerate() {
        if sa != sb {
            if diff_pos.is_some() {
                return false; // more than one differing segment
            }
            diff_pos = Some(i);
        }
    }
    let Some(pos) = diff_pos else {
        return false; // identical paths are not a variant pair
    };
    // The diverging segment must be a directory, not the trailing file name.
    if pos + 1 == segs_a.len() {
        return false;
    }
    // A scaffold context segment must sit elsewhere on the shared path.
    segs_a
        .iter()
        .enumerate()
        .any(|(i, seg)| i != pos && is_scaffold_context_segment(seg))
}

// --- Test-spec-sibling detection ---

/// Filename infixes that mark a file as an executable test *spec* — a file that
/// contains the test cases themselves (`describe`/`it`/`test` blocks). Matched
/// against the file name, not the directory, so shared test *infrastructure*
/// (`test-helpers/`, `fixtures/`, `__mocks__/`) is deliberately excluded: those
/// hold reusable utilities where duplication is a genuine smell and extraction
/// is the right fix.
const TEST_SPEC_INFIXES: &[&str] = &[
    ".test.", ".spec.", ".unit.", ".e2e.", ".cy.", "_test.", "_spec.",
];

/// True when `path` is an executable test spec, by filename convention: a
/// `.test.`/`.spec.`/… infix, or a file directly inside a `__tests__/` directory.
/// Spec files hold self-contained test cases; shared test utilities are not specs.
/// The `__tests__/` check is intentionally non-recursive — a non-spec-named file
/// nested deeper is more likely a fixture/helper, where duplication stays flagged.
fn is_test_spec_file(path: &std::path::Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if TEST_SPEC_INFIXES.iter().any(|m| name.contains(m)) {
        return true;
    }
    path.parent().is_some_and(|parent| {
        parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|seg| seg.eq_ignore_ascii_case("__tests__"))
    })
}

/// Returns true when both paths are executable test specs. Sibling specs
/// intentionally duplicate setup scaffolding — test-runner imports, mock
/// factories, fixture/response builders, per-route stub shapes — to stay
/// self-contained, so their shared blocks must not be flagged as clones.
/// Scoped to spec files only: duplication in shared test infrastructure
/// (`test-helpers/`, `fixtures/`, `__mocks__/`) is still flagged because there
/// extraction is the correct fix.
///
/// `pub(crate)` because `no-duplicate-function` reuses the exact same
/// exemption: two specs may carry an identical named helper (`uniqueName`,
/// per-spec render setup) without it being a smell.
pub(crate) fn are_test_spec_siblings(a: &std::path::Path, b: &std::path::Path) -> bool {
    is_test_spec_file(a) && is_test_spec_file(b)
}

// --- Theme/palette-variant detection ---

/// Directory names that hold a collection of parallel theme/palette variant files.
const THEME_COLLECTION_DIRS: &[&str] = &[
    "theme",
    "themes",
    "palette",
    "palettes",
    "colorscheme",
    "colorschemes",
    "colors",
];

/// Data/config extensions a color-theme file uses.
const THEME_DATA_EXTS: &[&str] = &["yml", "yaml", "toml", "json", "ron"];

/// Source extensions a per-component theme-config module uses, beyond the data
/// formats in `THEME_DATA_EXTS`. A theming system that registers tokens from code
/// (e.g. Varlet, MUI) ships one such module per variant directory.
const THEME_CODE_EXTS: &[&str] = &["ts", "js", "mjs", "cjs"];

fn is_theme_data_file(p: &std::path::Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| THEME_DATA_EXTS.contains(&e.as_str()))
}

/// True when `p` is a theme-config file the sibling-variant case covers: a data
/// file (`THEME_DATA_EXTS`) or a source module (`THEME_CODE_EXTS`).
fn is_theme_config_file(p: &std::path::Path) -> bool {
    is_theme_data_file(p)
        || p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .is_some_and(|e| THEME_CODE_EXTS.contains(&e.as_str()))
}

/// True when `dir`'s final component is a theme/palette collection directory name.
fn is_theme_collection_dir(dir: &std::path::Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .is_some_and(|n| THEME_COLLECTION_DIRS.contains(&n.as_str()))
}

/// True when `a` and `b` are intentional color-theme / palette VARIANTS whose
/// structural clone is the data itself rather than a missing abstraction, in
/// either of two shapes:
///
/// 1. **Same-directory data variants** — both files are data files
///    (`THEME_DATA_EXTS`) in the SAME directory whose name is a theme/palette
///    collection (`themes/`, `palette/`, `colors/`, …). The files share a key
///    schema but hold distinct palette values — they ARE the data, not an
///    abstraction over it (cf. locale variants).
/// 2. **Sibling variant-subdirectory configs** — both files have the identical
///    file name and a theme-config extension (`THEME_DATA_EXTS` or
///    `THEME_CODE_EXTS`) and sit in different direct-child subdirectories of a
///    common parent whose name is a theme collection (e.g.
///    `themes/dark/alert.ts` vs `themes/md3-light/alert.ts`). A theming system
///    registers the same per-component token keys in every variant, so each
///    variant must ship its own copy — extracting a shared module would break it.
///    The variant directory names are irrelevant and are never inspected.
fn are_theme_palette_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    is_same_dir_theme_data_pair(a, b) || is_sibling_theme_config_pair(a, b)
}

/// Case 1 of [`are_theme_palette_pair`]: both are data files in the SAME
/// theme-collection directory.
fn is_same_dir_theme_data_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    let (Some(da), Some(db)) = (a.parent(), b.parent()) else {
        return false;
    };
    if da != db {
        return false;
    }
    if !is_theme_collection_dir(da) {
        return false;
    }
    is_theme_data_file(a) && is_theme_data_file(b)
}

/// Case 2 of [`are_theme_palette_pair`]: identical file name and a theme-config
/// extension, in different direct-child subdirectories of a shared
/// theme-collection directory (the files' common grandparent). The differing
/// variant-directory name is never inspected; the identical-file-name and
/// theme-collection-grandparent requirements keep genuine duplication between
/// unrelated files flagged.
fn is_sibling_theme_config_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    let (Some(da), Some(db)) = (a.parent(), b.parent()) else {
        return false;
    };
    // Distinct variant directories sharing one theme-collection grandparent.
    if da == db {
        return false;
    }
    let (Some(grandparent_a), Some(grandparent_b)) = (da.parent(), db.parent()) else {
        return false;
    };
    if grandparent_a != grandparent_b || !is_theme_collection_dir(grandparent_a) {
        return false;
    }
    // Same component file name on both sides — the tight structural signal.
    if a.file_name() != b.file_name() {
        return false;
    }
    is_theme_config_file(a) && is_theme_config_file(b)
}

// --- Complete/streaming-variant detection ---

/// Splits a path into normalized component segments, stripping the file
/// extension from the final component so a sibling-file pair (`complete.rs` /
/// `streaming.rs`) and a sibling-directory pair (`complete/tag.rs` /
/// `streaming/tag.rs`) are compared on the same footing.
fn path_segments_no_ext(path: &std::path::Path) -> Vec<&str> {
    let mut segs: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    if let Some(last) = segs.last_mut()
        && let Some((stem, _ext)) = last.rsplit_once('.')
    {
        *last = stem;
    }
    segs
}

/// True when two paths are the `complete`/`streaming` counterparts of a
/// parser-combinator library: identical except for exactly one segment that is
/// `complete` on one side and `streaming` on the other. Covers both the
/// sibling-file shape (`bytes/complete.rs` vs `bytes/streaming.rs`) and the
/// sibling-directory shape (`complete/tag.rs` vs `streaming/tag.rs`). nom,
/// winnow, etc. deliberately ship two symmetric module trees differing only in
/// end-of-input handling, so their near-identical bodies are intentional public
/// API, not refactorable copy-paste. Requiring all other segments to match keeps
/// genuine duplication between unrelated files flagged.
fn are_complete_streaming_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    let segs_a = path_segments_no_ext(a);
    let segs_b = path_segments_no_ext(b);
    if segs_a.len() != segs_b.len() {
        return false;
    }
    let mut diff_pos: Option<usize> = None;
    for (i, (sa, sb)) in segs_a.iter().zip(segs_b.iter()).enumerate() {
        if sa != sb {
            if diff_pos.is_some() {
                return false; // more than one differing segment
            }
            diff_pos = Some(i);
        }
    }
    let Some(pos) = diff_pos else {
        return false; // identical paths are not a complete/streaming pair
    };
    let (x, y) = (segs_a[pos], segs_b[pos]);
    (x.eq_ignore_ascii_case("complete") && y.eq_ignore_ascii_case("streaming"))
        || (x.eq_ignore_ascii_case("streaming") && y.eq_ignore_ascii_case("complete"))
}

// --- Architecture-sibling detection ---

/// True when two paths are ISA-sibling implementations under a shared `arch/`
/// directory: both reach an `arch` directory component by an identical prefix,
/// and the component immediately following it differs (e.g.
/// `src/arch/x86_64/sse2/memchr.rs` vs `src/arch/wasm32/simd128/memchr.rs`).
/// Rust systems crates (std, core, compiler-builtins, memchr, …) ship one
/// subtree per CPU instruction set under `arch/<isa>/`, each using ISA-specific
/// SIMD intrinsic types but sharing the same algorithm structure; unifying them
/// would force runtime-dispatch overhead, so the parallel bodies are
/// intentional rather than refactorable copy-paste.
///
/// Keyed purely on the `arch` directory-convention token and the differing
/// immediate child — no ISA names are enumerated. The shared-prefix requirement
/// keeps unrelated files living in two separate `arch/` trees from being paired,
/// and two files under the SAME `arch/<isa>/` child (equal immediate child) stay
/// flagged as genuine duplication.
fn are_arch_sibling_pair(a: &std::path::Path, b: &std::path::Path) -> bool {
    let segs_a: Vec<&std::ffi::OsStr> = a
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let segs_b: Vec<&std::ffi::OsStr> = b
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let arch = std::ffi::OsStr::new("arch");
    let (Some(pos_a), Some(pos_b)) = (
        segs_a.iter().position(|s| **s == *arch),
        segs_b.iter().position(|s| **s == *arch),
    ) else {
        return false;
    };
    // Same `arch` ancestor: identical prefix up to and including the `arch`
    // component. Equal-length equal prefixes also force `pos_a == pos_b`.
    if segs_a[..=pos_a] != segs_b[..=pos_b] {
        return false;
    }
    // The immediate child under `arch` must exist on both sides and differ —
    // that difference is the ISA-sibling signal.
    match (segs_a.get(pos_a + 1), segs_b.get(pos_b + 1)) {
        (Some(child_a), Some(child_b)) => child_a != child_b,
        _ => false,
    }
}

// --- Cross-Cargo-crate detection ---

/// Nearest ancestor directory of `path` that holds a `Cargo.toml` — the crate
/// root that owns the file — or `None` when no enclosing manifest exists. Reuses
/// the same crate-root walk (`walk_up_finding` over `Cargo.toml`) that
/// `ProjectCtx::nearest_cargo_manifest` derives crate identity from, without
/// parsing the manifest: the gate only needs the crate-root directory to compare.
fn nearest_crate_root(path: &std::path::Path) -> Option<std::path::PathBuf> {
    crate::project::walk_up_finding(path.parent()?, "Cargo.toml")
}

/// True when `rfi` and `cfi` belong to DIFFERENT Cargo crate roots — each
/// resolves to a distinct nearest-ancestor `Cargo.toml` directory. Cross-crate
/// duplication is an intentional Rust workspace pattern: a standalone/"lite"
/// member copies code from another member to avoid depending on it, and the only
/// `no-clones` remedy (extracting a shared module) would force the very
/// cross-crate dependency the author avoided. Crate roots are memoized per file
/// index in `memo` so each file is walked at most once. Returns `false` unless
/// BOTH files resolve to a crate root, so same-crate duplication stays flagged
/// and files outside any crate (non-Rust trees) are untouched.
fn is_cross_cargo_crate_pair(
    rfi: usize,
    cfi: usize,
    files: &[&SourceFile],
    memo: &mut FxHashMap<usize, Option<std::path::PathBuf>>,
) -> bool {
    let mut root = |fi: usize| -> Option<std::path::PathBuf> {
        if let Some(hit) = memo.get(&fi) {
            return hit.clone();
        }
        let resolved = nearest_crate_root(&files[fi].path);
        memo.insert(fi, resolved.clone());
        resolved
    };
    match (root(rfi), root(cfi)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

// --- Cross-npm-package detection ---

/// Nearest ancestor directory of `path` that holds a `package.json` — the npm
/// package root that owns the file — or `None` when no enclosing manifest
/// exists. Reuses the same upward walk (`walk_up_finding`) the Cargo gate uses
/// for `Cargo.toml`, targeting `package.json` instead; the gate only needs the
/// package-root directory to compare relative paths against, so the manifest is
/// never parsed.
fn nearest_package_root(path: &std::path::Path) -> Option<std::path::PathBuf> {
    crate::project::walk_up_finding(path.parent()?, "package.json")
}

/// True when `rfi` and `cfi` are an intentional cross-package adapter copy: they
/// resolve to DIFFERENT nearest-ancestor `package.json` roots AND occupy the
/// SAME relative path within their respective packages (e.g. both
/// `src/useMutationState.ts`). Sibling npm packages in a monorepo
/// (`@tanstack/react-query` vs `@tanstack/preact-query`) deliberately copy a
/// framework-adapter layer from each other to stay dependency-isolated; the only
/// `no-clones` remedy — extracting a shared package — would force the
/// cross-package dependency the authors avoided. Package roots are memoized per
/// file index in `memo` so each file is walked at most once. Both conditions are
/// required: a differing relative path keeps genuine cross-package duplication
/// flagged, and a shared package root (same `package.json`) keeps intra-package
/// duplication flagged. Files with no enclosing `package.json` resolve to `None`
/// and are never suppressed here.
fn is_cross_npm_package_pair(
    rfi: usize,
    cfi: usize,
    files: &[&SourceFile],
    memo: &mut FxHashMap<usize, Option<std::path::PathBuf>>,
) -> bool {
    let mut root = |fi: usize| -> Option<std::path::PathBuf> {
        if let Some(hit) = memo.get(&fi) {
            return hit.clone();
        }
        let resolved = nearest_package_root(&files[fi].path);
        memo.insert(fi, resolved.clone());
        resolved
    };
    let (Some(root_r), Some(root_c)) = (root(rfi), root(cfi)) else {
        return false;
    };
    if root_r == root_c {
        return false;
    }
    match (
        files[rfi].path.strip_prefix(&root_r),
        files[cfi].path.strip_prefix(&root_c),
    ) {
        (Ok(rel_r), Ok(rel_c)) => rel_r == rel_c,
        _ => false,
    }
}

// --- Tokenization ---

/// Package-manager lockfiles. These are machine-generated and record the
/// resolved dependency tree for reproducible installs; identical sections
/// across files in a monorepo are intentional, not copy-pasted logic, so
/// clone detection must never tokenize them.
const LOCKFILE_NAMES: &[&str] = &[
    "pnpm-lock.yaml",
    "yarn.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "bun.lockb",
    "bun.lock",
    "Cargo.lock",
    "composer.lock",
    "poetry.lock",
    "Gemfile.lock",
];

fn is_lockfile(file: &SourceFile) -> bool {
    file.path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| LOCKFILE_NAMES.contains(&n))
}

fn tokenize_file(file: &SourceFile, shared: &mut SharedParse<'_>) -> Option<Vec<LeafToken>> {
    if is_lockfile(file) {
        return None;
    }
    grammar_family(file.language)?;
    // Header markers (`@generated`, blanket `eslint-disable`, …) flag a file as
    // machine-emitted even when its name and directory carry no codegen signal.
    // The path-based filter in `lint_files` cannot see these, so drop them here
    // — clone detection bypasses the engine gate that already honors this.
    if crate::rules::file_ctx::is_generated_content(shared.source()) {
        return None;
    }
    let tree = shared.tree()?;
    let mut tokens = Vec::new();
    let mut cursor = tree.walk();

    loop {
        let node = cursor.node();

        if node.is_error() || node.is_missing() {
            if !advance_to_next_sibling(&mut cursor) {
                break;
            }
            continue;
        }

        if node.child_count() == 0 && !is_comment_kind(node.kind()) {
            let offset =
                |byte: usize| u32::try_from(byte).expect("tree-sitter byte offsets are u32");
            tokens.push(LeafToken {
                kind_id: node.kind_id(),
                start_byte: offset(node.start_byte()),
                len: offset(node.end_byte() - node.start_byte()),
            });
        }

        if cursor.goto_first_child() {
            continue;
        }

        if !advance_to_next_sibling(&mut cursor) {
            break;
        }
    }

    Some(tokens)
}

/// Rebuild full tokens from leaves in document order. tree-sitter counts
/// rows on `\n` alone, so counting `\n` bytes reproduces its lines.
fn expand_tokens(leaves: &[LeafToken], source: &[u8], grammar_tag: u8) -> Vec<Token> {
    let mut line = 1;
    let mut counted_to = 0;
    leaves
        .iter()
        .map(|leaf| {
            let start_byte = leaf.start_byte as usize;
            let end_byte = start_byte + leaf.len as usize;
            line += source[counted_to..start_byte]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            counted_to = start_byte;
            Token {
                kind_id: leaf.kind_id,
                start_byte,
                end_byte,
                line,
                hash: token_hash(grammar_tag, leaf.kind_id, &source[start_byte..end_byte]),
            }
        })
        .collect()
}

fn advance_to_next_sibling(cursor: &mut tree_sitter::TreeCursor) -> bool {
    loop {
        if cursor.goto_next_sibling() {
            return true;
        }
        if !cursor.goto_parent() {
            return false;
        }
    }
}

fn is_comment_kind(kind: &str) -> bool {
    matches!(kind, "comment" | "line_comment" | "block_comment")
}

fn grammar_family(lang: Language) -> Option<u8> {
    match lang {
        Language::TypeScript | Language::JavaScript => Some(0),
        Language::Tsx => Some(1),
        Language::Rust => Some(2),
        Language::Css => Some(3),
        Language::Yaml => Some(4),
        Language::Dockerfile => Some(5),
        Language::Vue
        | Language::Toml
        | Language::Json
        | Language::Sql
        | Language::Markdown
        | Language::Html
        | Language::Nginx => None,
    }
}

// --- Hashing ---

fn token_hash(grammar_tag: u8, kind_id: u16, text: &[u8]) -> u64 {
    let mut h: u64 = 0;
    h = hash_step(h, u64::from(grammar_tag));
    h = hash_step(h, u64::from(kind_id));
    h = hash_step(h, 0xFF);
    for &b in text {
        h = hash_step(h, u64::from(b));
    }
    h
}

fn window_hash(tokens: &[Token]) -> u64 {
    let mut h: u64 = 0;
    for t in tokens {
        h = h.wrapping_mul(WINDOW_HASH_MULT).wrapping_add(t.hash);
    }
    h
}

fn hash_step(h: u64, val: u64) -> u64 {
    (h.rotate_left(5) ^ val).wrapping_mul(0x517c_c1b7_2722_0a95)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Default `min_tokens`, pinned by `default_config_keeps_the_100_token_window`.
    const MIN_TOKENS: usize = 100;

    fn lint_files(files: &[&SourceFile]) -> Vec<Diagnostic> {
        crate::cross_file_cache::lint_files::<Pass>(files, &[], &Config::default(), None)
    }

    /// Lints `files` under a `comply.toml` in `dir` lowering both thresholds.
    fn lint_with_lowered_window(dir: &tempfile::TempDir, files: &[&SourceFile]) -> Vec<Diagnostic> {
        std::fs::write(
            dir.path().join("comply.toml"),
            "[rules.no-clones]\nmin_tokens = 20\nmin_distinct_trigrams = 15\n",
        )
        .unwrap();
        crate::cross_file_cache::lint_files::<Pass>(
            files,
            &[],
            &Config::load_from(dir.path()).unwrap(),
            None,
        )
    }

    #[test]
    fn default_config_keeps_the_100_token_window() {
        let cfg = Config::default();
        assert_eq!(
            cfg.threshold(RULE_ID, "min_tokens", Language::TypeScript),
            MIN_TOKENS
        );
        assert_eq!(
            cfg.threshold(RULE_ID, "min_distinct_trigrams", Language::TypeScript),
            145
        );
    }

    #[test]
    fn lowered_window_reports_short_jsx_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let fragment = "<section className=\"card\"><h2>{title}</h2>\
             <p className=\"muted\">{subtitle}</p><Button onClick={onOpen}>Open</Button></section>";
        let write = |name: &str, tag: &str| {
            let path = dir.path().join(name);
            let body = format!(
                "{}\nexport function {tag}() {{\n  return (\n    {fragment}\n  );\n}}\n",
                large_ts_block(6).replace("value_", &format!("{tag}_"))
            );
            std::fs::write(&path, body).unwrap();
            SourceFile {
                path,
                language: Language::Tsx,
            }
        };
        let header = write("Header.tsx", "header");
        let footer = write("Footer.tsx", "footer");
        assert!(lint_files(&[&header, &footer]).is_empty());
        let diags = lint_with_lowered_window(&dir, &[&header, &footer]);
        assert_eq!(diags.len(), 1, "got {diags:?}");
        assert_eq!(diags[0].rule_id, RULE_ID);
    }

    #[test]
    fn lowered_window_reports_short_rust_block() {
        let dir = tempfile::tempdir().unwrap();
        let shared = "pub fn clamp_rgb(c: Rgb) -> Rgb {\n    \
             Rgb { r: c.r.min(255), g: c.g.min(255), b: c.b.min(255) }\n}\n";
        let write = |name: &str, tag: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("{}\n\n{shared}", distinct_prod_fn(tag, 6))).unwrap();
            SourceFile {
                path,
                language: Language::Rust,
            }
        };
        let parse = write("parse.rs", "parse");
        let render = write("render.rs", "render");
        assert!(lint_files(&[&parse, &render]).is_empty());
        let diags = lint_with_lowered_window(&dir, &[&parse, &render]);
        assert_eq!(diags.len(), 1, "got {diags:?}");
        assert_eq!(diags[0].rule_id, RULE_ID);
    }

    fn make_file(path: &str, lang: Language) -> SourceFile {
        SourceFile {
            path: PathBuf::from(path),
            language: lang,
        }
    }

    fn write_pair(dir: &tempfile::TempDir, ext: &str, content: &str) -> (SourceFile, SourceFile) {
        let pa = dir.path().join(format!("a.{ext}"));
        let pb = dir.path().join(format!("b.{ext}"));
        std::fs::write(&pa, content).unwrap();
        std::fs::write(&pb, content).unwrap();
        let lang = match ext {
            "ts" => Language::TypeScript,
            "rs" => Language::Rust,
            "js" => Language::JavaScript,
            "tsx" => Language::Tsx,
            _ => Language::TypeScript,
        };
        (
            SourceFile {
                path: pa,
                language: lang,
            },
            SourceFile {
                path: pb,
                language: lang,
            },
        )
    }

    fn large_ts_block(n: usize) -> String {
        (1..=n)
            .map(|i| format!("const value_{i} = computeExpensive({i}, \"param_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn large_rust_block(n: usize) -> String {
        (1..=n)
            .map(|i| format!("let value_{i} = compute_expensive({i}, \"param_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A `macro_rules!` whose transcriber body carries `n` distinct statements —
    /// enough tokens and distinct trigrams to be clone-detectable. Mirrors the
    /// `assert_pixels_eq!` helper that issue #7170's two files duplicate.
    fn rust_test_macro(n: usize) -> String {
        String::from("macro_rules! assert_pixels_eq {\n    ($a:expr, $b:expr) => {{\n")
            + &large_rust_block(n)
            + "\n    }};\n}"
    }

    /// A production function whose body is unique to `tag`, so two files carrying
    /// distinct-`tag` copies do NOT clone on it. Sizes the reporter's uncovered
    /// token gap past the symmetric-sibling threshold, isolating criterion K from
    /// the small-gap carve-out (A).
    fn distinct_prod_fn(tag: &str, n: usize) -> String {
        let body = (1..=n)
            .map(|i| format!("    let {tag}_{i} = build_{tag}({i}, \"{tag}_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("pub fn run_{tag}() {{\n{body}\n}}")
    }

    fn write_rust_pair(
        dir: &tempfile::TempDir,
        content_a: &str,
        content_b: &str,
    ) -> (SourceFile, SourceFile) {
        let pa = dir.path().join("colorops.rs");
        let pb = dir.path().join("affine.rs");
        std::fs::write(&pa, content_a).unwrap();
        std::fs::write(&pb, content_b).unwrap();
        (
            SourceFile {
                path: pa,
                language: Language::Rust,
            },
            SourceFile {
                path: pb,
                language: Language::Rust,
            },
        )
    }

    #[test]
    fn no_clones_with_single_file() {
        let f = make_file("/tmp/a.ts", Language::TypeScript);
        assert!(lint_files(&[&f]).is_empty());
    }

    #[test]
    fn detects_clone_between_ts_files() {
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let (fa, fb) = write_pair(&dir, "ts", &block);
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].rule_id, "no-clones");
        assert!(diags[0].message.contains("lines"));
    }

    #[test]
    fn no_false_positive_on_short_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(5);
        let (fa, fb) = write_pair(&dir, "ts", &block);
        assert!(lint_files(&[&fa, &fb]).is_empty());
    }

    #[test]
    fn no_clones_in_relaxed_sample_dirs() {
        // Intentionally-duplicated sample apps (Azure SDK multi-bundler demos,
        // standalone Expo samples) live under `samples/` — duplication there is
        // documentation, not a smell, so no clone is reported (issue #1124).
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let pa = dir.path().join("samples/a/index.ts");
        let pb = dir.path().join("samples/b/index.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pb.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert!(lint_files(&[&fa, &fb]).is_empty());
    }

    #[test]
    fn no_clones_in_content_marked_generated_files_issue1284() {
        // Files carrying a codegen header (`@generated`, blanket `eslint-disable`)
        // are machine-emitted and structurally repetitive by design. They carry
        // no `.gen`/`generated/` path signal, so only the content scan inside
        // `tokenize_file` can drop them — clone detection bypasses the engine
        // gate that already honors this.
        let dir = tempfile::tempdir().unwrap();
        let block = format!(
            "/* eslint-disable */\n// @generated\n{}",
            large_ts_block(20)
        );
        let pa = dir.path().join("src/a.ts");
        let pb = dir.path().join("src/b.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert!(lint_files(&[&fa, &fb]).is_empty());
    }

    #[test]
    fn detects_clone_outside_relaxed_dirs() {
        // Guard for the relaxed-dir suppression: the identical content under
        // production `src/` is still flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let pa = dir.path().join("src/a.ts");
        let pb = dir.path().join("src/b.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert_eq!(lint_files(&[&fa, &fb]).len(), 1);
    }

    #[test]
    fn no_match_on_renamed_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        let block_a: String = (1..=20)
            .map(|i| format!("const alpha_{i} = computeExpensive({i}, \"param_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        let block_b: String = (1..=20)
            .map(|i| format!("const beta_{i} = computeExpensive({i}, \"param_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        let pa = dir.path().join("a.ts");
        let pb = dir.path().join("b.ts");
        std::fs::write(&pa, &block_a).unwrap();
        std::fs::write(&pb, &block_b).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert!(lint_files(&[&fa, &fb]).is_empty());
    }

    #[test]
    fn works_on_rust_files() {
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn main() {{\n{}\n}}", large_rust_block(20));
        let (fa, fb) = write_pair(&dir, "rs", &block);
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn js_and_ts_clones_detected() {
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let pa = dir.path().join("a.js");
        let pb = dir.path().join("b.ts");
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::JavaScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn formatting_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let compact: String = (1..=20)
            .map(|i| format!("const value_{i}=computeExpensive({i},\"param_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        let spaced: String = (1..=20)
            .map(|i| format!("  const  value_{i} = computeExpensive( {i} , \"param_{i}\" ) ;"))
            .collect::<Vec<_>>()
            .join("\n");
        let pa = dir.path().join("a.ts");
        let pb = dir.path().join("b.ts");
        std::fs::write(&pa, &compact).unwrap();
        std::fs::write(&pb, &spaced).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn ignores_comments() {
        let dir = tempfile::tempdir().unwrap();
        let with_comments: String = (1..=20)
            .map(|i| {
                format!("// comment {i}\nconst value_{i} = computeExpensive({i}, \"param_{i}\");")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let without: String = (1..=20)
            .map(|i| format!("const value_{i} = computeExpensive({i}, \"param_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        let pa = dir.path().join("a.ts");
        let pb = dir.path().join("b.ts");
        std::fs::write(&pa, &with_comments).unwrap();
        std::fs::write(&pb, &without).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn hash_collision_with_first_mismatch() {
        // File 0 and 2 share bytes (varied per-token to clear the diversity
        // gate), file 1 differs but tokens have identical kind_id/hash →
        // same window_hash. find_raw_clones must reject file 1 via
        // verify_tokens and match file 2 against file 0.
        //
        // Each token points at a distinct 4-byte slice so the window has
        // 100 distinct texts and clears MIN_DISTINCT_TEXTS.
        let make_source = |prefix: char| -> Arc<str> {
            (0..MIN_TOKENS)
                .map(|i| format!("{prefix}{i:03}"))
                .collect::<String>()
                .into()
        };
        let make_tokens = |n: usize| -> Vec<Token> {
            (0..n)
                .map(|i| Token {
                    kind_id: 1,
                    start_byte: i * 4,
                    end_byte: i * 4 + 4,
                    line: i + 1,
                    hash: 42 + i as u64,
                })
                .collect()
        };

        let file_data: Vec<Option<FileTokens>> = vec![
            Some(FileTokens {
                source: make_source('a'),
                tokens: make_tokens(MIN_TOKENS),
            }),
            Some(FileTokens {
                source: make_source('b'),
                tokens: make_tokens(MIN_TOKENS),
            }),
            Some(FileTokens {
                source: make_source('a'),
                tokens: make_tokens(MIN_TOKENS),
            }),
        ];

        let raw = find_raw_clones(&file_data, MIN_TOKENS, 0);
        // File 2 matches file 0, file 1 matches neither.
        assert_eq!(raw.len(), 1);
        let (rfi, _, _, cfi, _, _) = raw[0];
        assert_eq!(rfi, 2);
        assert_eq!(cfi, 0);
    }

    #[test]
    fn error_subtree_tokens_ignored() {
        let dir = tempfile::tempdir().unwrap();
        // 100+ statements inside a broken syntax context — most tokens
        // land under an ERROR subtree and must be skipped.
        let stmts: String = (1..=25)
            .map(|i| format!("const v_{i} = compute({i}, \"p_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        let broken = format!("function foo( {{\n{stmts}\n}}}}}}");
        let pa = dir.path().join("a.ts");
        std::fs::write(&pa, &broken).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let mut parser = Parser::new();
        let mut shared = SharedParse::new(&mut parser, fa.language, &broken);
        let tokens = tokenize_file(&fa, &mut shared).unwrap();
        assert!(
            tokens.len() < MIN_TOKENS,
            "ERROR subtree tokens should be skipped, got {} tokens",
            tokens.len(),
        );
    }

    #[test]
    fn merge_refuses_non_adjacent_canonical() {
        let files: Vec<SourceFile> = vec![
            make_file("/a.ts", Language::TypeScript),
            make_file("/b.ts", Language::TypeScript),
        ];
        let file_refs: Vec<&SourceFile> = files.iter().collect();

        // Each token points at a distinct 4-byte slice so the merged span
        // has plenty of distinct trigrams and clears the diversity gate.
        let make_ft = |n: usize| -> FileTokens {
            let source: String = (0..n).map(|i| format!("t{i:03}")).collect();
            FileTokens {
                source: Arc::from(source),
                tokens: (0..n)
                    .map(|i| Token {
                        kind_id: 1,
                        start_byte: i * 4,
                        end_byte: i * 4 + 4,
                        line: i + 1,
                        hash: i as u64,
                    })
                    .collect(),
            }
        };
        let file_data: Vec<Option<FileTokens>> = vec![
            Some(make_ft(MIN_TOKENS + 250)),
            Some(make_ft(MIN_TOKENS + 250)),
        ];
        // First run: 50 adjacent raw clones merge into one span covering
        // tokens [0, 49 + MIN_TOKENS - 1]. Long enough to clear the
        // diversity gate's trigram threshold.
        let mut raw: Vec<RawClone> = (0..50)
            .map(|k| (0usize, k, k + 1, 1usize, k, k + 1))
            .collect();
        // Second run: starts after a gap → separate clone, also long enough.
        raw.extend((0..50).map(|k| (0usize, 10 + 50 + k, 20 + 50 + k, 1usize, 50 + k, 80 + k)));
        let diags = merge_and_emit(&mut raw, &file_data, &file_refs, MIN_TOKENS, 145);
        assert_eq!(diags.len(), 2);
    }

    #[test]
    fn vue_files_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let content = "<template><div>hello</div></template><script>const x = 1;</script>";
        let pa = dir.path().join("a.vue");
        let pb = dir.path().join("b.vue");
        std::fs::write(&pa, content).unwrap();
        std::fs::write(&pb, content).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Vue,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Vue,
        };
        assert!(lint_files(&[&fa, &fb]).is_empty());
    }

    #[test]
    fn generated_files_excluded() {
        // Regression test for issue #1343: TanStack Router's `routeTree.gen.ts`
        // and similar codegen output are structurally identical across variant
        // examples by design. The `.gen.ts` suffix marks them generated, so
        // clone detection must skip them.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let pa = dir.path().join("a.gen.ts");
        let pb = dir.path().join("b.gen.ts");
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert!(lint_files(&[&fa, &fb]).is_empty());
    }

    #[test]
    fn handwritten_files_still_reported() {
        // Negative-space guard for issue #1343: ordinary hand-written files with
        // the same duplicated block must still be flagged — the generated-file
        // skip must not weaken clone detection for normal sources.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let (fa, fb) = write_pair(&dir, "ts", &block);
        assert_eq!(lint_files(&[&fa, &fb]).len(), 1);
    }

    #[test]
    fn clone_line_span_exact() {
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let (fa, fb) = write_pair(&dir, "ts", &block);
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(diags.len(), 1);
        // 20 statements, one per line → exactly 20 lines
        assert!(
            diags[0].message.contains("20 lines"),
            "expected '20 lines', got: {}",
            diags[0].message,
        );
    }

    #[test]
    fn normalize_skips_blanks_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        let pa = dir.path().join("a.ts");
        let content = "// header\nconst x = 1;\n\n// comment\nconst y = 2;\n";
        std::fs::write(&pa, content).unwrap();
        let f = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let mut parser = Parser::new();
        let mut shared = SharedParse::new(&mut parser, f.language, content);
        let tokens = tokenize_file(&f, &mut shared).unwrap();
        assert!(tokens.len() >= 10);
        for t in &tokens {
            let start = t.start_byte as usize;
            let text = &content[start..start + t.len as usize];
            assert!(!text.starts_with("//"));
        }
    }

    #[test]
    fn no_false_positive_on_symmetric_suffix_siblings() {
        // Regression test for issue #338.
        let dir = tempfile::tempdir().unwrap();

        let suffix = large_ts_block(20); // identical in both files
        let setup_a: String = (1..=15)
            .map(|i| format!("const setupA_{i} = initDeactivate({i}, \"a_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        let setup_b: String = (1..=15)
            .map(|i| format!("const setupB_{i} = initReactivate({i}, \"b_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");

        let deactivate_content = format!("{setup_a}\n{suffix}");
        let reactivate_content = format!("{setup_b}\n{suffix}");

        let pa = dir.path().join("deactivate-product.ts");
        let pb = dir.path().join("reactivate-product.ts");
        std::fs::write(&pa, &deactivate_content).unwrap();
        std::fs::write(&pb, &reactivate_content).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "symmetric suffix siblings (deactivate/reactivate) must not be flagged as clones"
        );
    }

    #[test]
    fn no_false_positive_on_symmetric_siblings() {
        // Regression test for issue #343.
        // Two symmetric sibling handlers (deactivate / reactivate) — identical
        // structure, one load-bearing difference: the argument passed to .set().
        // The files must NOT be flagged as clones.
        let dir = tempfile::tempdir().unwrap();

        // Shared prefix and suffix (20 unique statements each) give the handler
        // enough tokens to exceed MIN_TOKENS on both sides of the diff.
        let prefix = large_ts_block(20);
        let suffix: String = (1..=20)
            .map(|i| format!("const alpha_{i} = processResult({i}, \"item_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");

        let deactivate = format!(
            "{prefix}\nconst r = db.update(table).set({{ deactivatedAt: sql`coalesce(${{entity.deactivatedAt}}, now())`, updatedAt: sql`now()` }}).returning();\n{suffix}"
        );
        let reactivate = format!(
            "{prefix}\nconst r = db.update(table).set({{ deactivatedAt: null, updatedAt: sql`now()` }}).returning();\n{suffix}"
        );

        let pa = dir.path().join("deactivate.ts");
        let pb = dir.path().join("reactivate.ts");
        std::fs::write(&pa, &deactivate).unwrap();
        std::fs::write(&pb, &reactivate).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "symmetric sibling handlers should not be flagged as clones"
        );
    }

    #[test]
    fn camelcase_async_sync_suffix_twins_are_symmetric_pairs() {
        // Regression test for issue #7047.
        // Same-directory sync/async twin schema files (valibot convention) share
        // the validation block, differing only in `await`/`Promise` insertions.
        // The camelCase `Async`/`Sync` suffix makes one stem a strict append of
        // the other, so they must be recognized as a symmetric twin pair.
        let dir = std::path::Path::new("library/src/schemas/looseTuple");
        assert!(are_symmetric_name_pair(
            &dir.join("looseTuple.ts"),
            &dir.join("looseTupleAsync.ts"),
        ));
        assert!(are_symmetric_name_pair(
            &std::path::Path::new("s/union").join("unionAsync.ts"),
            &std::path::Path::new("s/union").join("union.ts"),
        ));
        assert!(are_symmetric_name_pair(
            &std::path::Path::new("s/intersect").join("intersect.ts"),
            &std::path::Path::new("s/intersect").join("intersectAsync.ts"),
        ));
        // The `Sync` suffix is handled symmetrically with `Async`.
        assert!(are_symmetric_name_pair(
            &std::path::Path::new("s").join("parse.ts"),
            &std::path::Path::new("s").join("parseSync.ts"),
        ));
    }

    #[test]
    fn non_twin_names_are_not_symmetric_pairs() {
        // Unrelated stems sharing a block have no suffix relationship — still a clone.
        assert!(!are_symmetric_name_pair(
            &std::path::Path::new("s").join("foo.ts"),
            &std::path::Path::new("s").join("bar.ts"),
        ));
        // Non-append near-miss: `handler` + `async` != `asyncHandler` (the suffix
        // is a prefix here), so the pair must not be suppressed.
        assert!(!are_symmetric_name_pair(
            &std::path::Path::new("s").join("asyncHandler.ts"),
            &std::path::Path::new("s").join("handler.ts"),
        ));
        // Same-directory gate: a twin split across directories is not paired here.
        assert!(!are_symmetric_name_pair(
            &std::path::Path::new("a").join("foo.ts"),
            &std::path::Path::new("b").join("fooAsync.ts"),
        ));
    }

    #[test]
    fn low_entropy_boilerplate_not_flagged() {
        // Repeated registration-table boilerplate — many matching tokens but
        // very few distinct identifier-like texts. The diversity gate must
        // reject this even though byte-for-byte verify_tokens succeeds.
        let dir = tempfile::tempdir().unwrap();
        let block: String = (1..=40)
            .map(|_| "(L::T, B::TS(Box::new(m::C))),".to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let wrapped = format!("fn r() -> Vec<X> {{ vec![\n{block}\n] }}");
        let pa = dir.path().join("a.rs");
        let pb = dir.path().join("b.rs");
        std::fs::write(&pa, &wrapped).unwrap();
        std::fs::write(&pb, &wrapped).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        let diags = lint_files(&[&fa, &fb]);
        assert!(
            diags.is_empty(),
            "expected no clones for low-entropy boilerplate, got {}: {:?}",
            diags.len(),
            diags.iter().map(|d| &d.message).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn rust_cfg_test_module_clone_not_flagged_issue7170() {
        // Issue #7170: image-rs/image duplicates an `assert_pixels_eq!` macro
        // across `colorops.rs` and `affine.rs`, each occurrence living inside a
        // `#[cfg(test)] mod test { … }`. Both endpoints are test-only, so no
        // clone must be reported — Rust's inline-test-module analogue of the
        // JS/TS test-spec-sibling carve-out. The distinct production functions
        // keep the reporter's uncovered gap large, so the small-gap carve-out
        // (A) does not apply and criterion K is what does the suppression.
        let dir = tempfile::tempdir().unwrap();
        let shared = rust_test_macro(30);
        let content_a = format!(
            "{}\n\n#[cfg(test)]\nmod test {{\n{shared}\n}}\n",
            distinct_prod_fn("colorops", 14)
        );
        let content_b = format!(
            "{}\n\n#[cfg(test)]\nmod test {{\n{shared}\n}}\n",
            distinct_prod_fn("affine", 14)
        );
        let (fa, fb) = write_rust_pair(&dir, &content_a, &content_b);
        let diags = lint_files(&[&fa, &fb]);
        assert!(
            diags.is_empty(),
            "a test-only macro duplicated across two #[cfg(test)] modules must not flag, got {:?}",
            diags.iter().map(|d| &d.message).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn rust_production_clone_still_flagged() {
        // Control: the SAME macro duplicated across two files in PRODUCTION
        // modules (no `#[cfg(test)]`) is genuine shippable duplication and must
        // still flag. Also proves the block is clone-detectable, so the FP
        // test's silence is due to criterion K, not non-detection.
        let dir = tempfile::tempdir().unwrap();
        let shared = rust_test_macro(30);
        let content_a = format!(
            "{}\n\nmod shared_helpers {{\n{shared}\n}}\n",
            distinct_prod_fn("colorops", 14)
        );
        let content_b = format!(
            "{}\n\nmod shared_helpers {{\n{shared}\n}}\n",
            distinct_prod_fn("affine", 14)
        );
        let (fa, fb) = write_rust_pair(&dir, &content_a, &content_b);
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(
            diags.len(),
            1,
            "production duplication must still flag, got {:?}",
            diags.iter().map(|d| &d.message).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn rust_mixed_test_and_production_clone_still_flagged() {
        // Control: one endpoint in a `#[cfg(test)]` module, the other in a
        // production module. Not EVERY occurrence is test-only, so the block is
        // genuine production duplication and must still flag — criterion K
        // requires BOTH endpoints in test context.
        let dir = tempfile::tempdir().unwrap();
        let shared = rust_test_macro(30);
        let content_a = format!(
            "{}\n\n#[cfg(test)]\nmod test {{\n{shared}\n}}\n",
            distinct_prod_fn("colorops", 14)
        );
        let content_b = format!(
            "{}\n\nmod shared_helpers {{\n{shared}\n}}\n",
            distinct_prod_fn("affine", 14)
        );
        let (fa, fb) = write_rust_pair(&dir, &content_a, &content_b);
        let diags = lint_files(&[&fa, &fb]);
        assert_eq!(
            diags.len(),
            1,
            "mixed test/production duplication must still flag, got {:?}",
            diags.iter().map(|d| &d.message).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn lockfiles_not_flagged() {
        // Regression test for issue #2017.
        // Package-manager lockfiles are machine-generated and contain
        // intentionally duplicated sections across a monorepo. Two
        // `pnpm-lock.yaml` files with identical content must NOT be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block: String = (1..=40)
            .map(|i| {
                format!("  package_{i}@1.0.0:\n    resolution: {{integrity: sha512-deadbeef{i}}}")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let content = format!("lockfileVersion: '9.0'\n\npackages:\n{block}\n");
        let dir_a = dir.path().join("app-a");
        let dir_b = dir.path().join("app-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let pa = dir_a.join("pnpm-lock.yaml");
        let pb = dir_b.join("pnpm-lock.yaml");
        std::fs::write(&pa, &content).unwrap();
        std::fs::write(&pb, &content).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Yaml,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Yaml,
        };
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "generated lockfiles must not be flagged as clones"
        );
    }

    #[test]
    fn non_lockfile_yaml_still_flagged() {
        // True-positive guard: the lockfile exemption is name-scoped, so
        // genuine duplicated YAML in non-lockfile files is still detected.
        let dir = tempfile::tempdir().unwrap();
        let block: String = (1..=60)
            .map(|i| format!("step_{i}:\n  run: deploy_service_{i} --region eu-west-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let pa = dir.path().join("a.yaml");
        let pb = dir.path().join("b.yaml");
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Yaml,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Yaml,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "duplicated non-lockfile YAML must still be flagged"
        );
    }

    /// Builds two locale files at `<dir>/locale/<code_a>/<sub>` and
    /// `<dir>/locale/<code_b>/<sub>` with near-identical content (shared
    /// structure, differing only by a locale-specific suffix) and returns the
    /// `SourceFile` pair.
    fn write_locale_pair(
        dir: &tempfile::TempDir,
        code_a: &str,
        code_b: &str,
        sub: &str,
    ) -> (SourceFile, SourceFile) {
        // Shared structure (the localize boilerplate) plus a large block of
        // locale-specific strings (months, weekdays, …) that differ entirely
        // between the two locales. The differing block is wide enough that the
        // uncovered-token gap exceeds sibling_gap_max, so the
        // small-gap criterion does not apply — only the locale-variant rule can
        // suppress this pair.
        let shared = large_ts_block(20);
        let strings = |tag: &str| -> String {
            (1..=20)
                .map(|i| format!("export const word_{i} = \"{tag}_term_{i}\";"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let content_a = format!("{shared}\n{}", strings(code_a));
        let content_b = format!("{shared}\n{}", strings(code_b));
        let pa = dir.path().join(format!("locale/{code_a}/{sub}"));
        let pb = dir.path().join(format!("locale/{code_b}/{sub}"));
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pb.parent().unwrap()).unwrap();
        std::fs::write(&pa, &content_a).unwrap();
        std::fs::write(&pb, &content_b).unwrap();
        (
            SourceFile {
                path: pa,
                language: Language::TypeScript,
            },
            SourceFile {
                path: pb,
                language: Language::TypeScript,
            },
        )
    }

    #[test]
    fn no_false_positive_on_locale_regional_variants() {
        // Regression test for issue #1920.
        // date-fns locale files for related regional variants of the same
        // language (`ar-SA` vs `ar-EG`) intentionally share structure, differing
        // only by a few locale-specific strings. Living in different directories,
        // they escape the same-directory sibling suppression, so a locale-variant
        // exemption is required.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) = write_locale_pair(&dir, "ar-SA", "ar-EG", "_lib/localize/index.ts");
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "regional locale variants (ar-SA/ar-EG) must not be flagged as clones"
        );
    }

    #[test]
    fn no_false_positive_on_locale_orthography_variants() {
        // Issue #1920, second example: `be-tarask` (Belarusian Taraškievica
        // orthography) vs base `be` share the base language `be`.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) = write_locale_pair(&dir, "be-tarask", "be", "_lib/localize/index.ts");
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "orthography locale variants (be-tarask/be) must not be flagged as clones"
        );
    }

    /// Builds two filename-coded locale files at `<dir>/locale/lang/<code_a>.ts`
    /// and `<dir>/locale/lang/<code_b>.ts` with near-identical content (shared
    /// structure plus a locale-specific block), mirroring element-plus's
    /// `packages/locale/lang/ar-eg.ts` vs `ar.ts`, and returns the pair.
    fn write_filename_locale_pair(
        dir: &tempfile::TempDir,
        code_a: &str,
        code_b: &str,
    ) -> (SourceFile, SourceFile) {
        let shared = large_ts_block(20);
        let strings = |tag: &str| -> String {
            (1..=20)
                .map(|i| format!("export const word_{i} = \"{tag}_term_{i}\";"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let content_a = format!("{shared}\n{}", strings(code_a));
        let content_b = format!("{shared}\n{}", strings(code_b));
        let pa = dir.path().join(format!("packages/locale/lang/{code_a}.ts"));
        let pb = dir.path().join(format!("packages/locale/lang/{code_b}.ts"));
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &content_a).unwrap();
        std::fs::write(&pb, &content_b).unwrap();
        (
            SourceFile {
                path: pa,
                language: Language::TypeScript,
            },
            SourceFile {
                path: pb,
                language: Language::TypeScript,
            },
        )
    }

    #[test]
    fn no_false_positive_on_filename_coded_locale_variants() {
        // Regression test for issue #4737.
        // element-plus stores one translation catalog per locale as a filename
        // under `packages/locale/lang/` (`ar-eg.ts`, `ar.ts`). Variants of the
        // same base language (`ar`) share the same key structure and many
        // identical English fallback strings by design, so the shared block must
        // not be flagged as a clone.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) = write_filename_locale_pair(&dir, "ar-eg", "ar");
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "filename-coded locale variants (ar-eg.ts/ar.ts) must not be flagged as clones"
        );
    }

    #[test]
    fn filename_coded_locale_files_of_different_languages_still_flagged() {
        // Negative guard for the filename-coded locale exemption: two catalogs
        // for unrelated base languages (`ar.ts` vs `fr.ts`) that are genuine
        // copy-paste duplicates must still be flagged — the exemption is scoped
        // to a shared base language, not to the `lang/` directory wholesale.
        let dir = tempfile::tempdir().unwrap();
        let dup = large_ts_block(20);
        let pa = dir.path().join("packages/locale/lang/ar.ts");
        let pb = dir.path().join("packages/locale/lang/fr.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &dup).unwrap();
        std::fs::write(&pb, &dup).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "duplicated locale catalogs for unrelated languages must still be flagged"
        );
    }

    #[test]
    fn locale_files_of_different_languages_still_flagged() {
        // Negative guard for the locale-variant exemption: two locale files for
        // unrelated base languages (`ar-SA` vs `fr-FR`) that are genuine
        // copy-paste duplicates must still be flagged — the exemption is scoped
        // to a shared base language, not to the `locale/` directory wholesale.
        let dir = tempfile::tempdir().unwrap();
        let dup = large_ts_block(20);
        let pa = dir.path().join("locale/ar-SA/_lib/localize/index.ts");
        let pb = dir.path().join("locale/fr-FR/_lib/localize/index.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pb.parent().unwrap()).unwrap();
        std::fs::write(&pa, &dup).unwrap();
        std::fs::write(&pb, &dup).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "duplicated locale files for unrelated languages must still be flagged"
        );
    }

    /// Builds two YAML palette files at `<dir>/<sub>/<stem_a>.yml` and
    /// `<dir>/<sub>/<stem_b>.yml` sharing an identical key schema (a wide block of
    /// `group_N.foreground` entries, mirroring a catppuccin theme's `core`
    /// section) while a handful of leading color hex values differ between the two
    /// files. The identical structural run is wide enough to trip the clone
    /// detector; the differing values keep them from being byte-identical.
    fn write_palette_pair(
        dir: &tempfile::TempDir,
        sub: &str,
        stem_a: &str,
        stem_b: &str,
    ) -> (SourceFile, SourceFile) {
        // A few color values that differ between variants (mocha vs macchiato).
        let differing = |hex: &str| -> String {
            (1..=8)
                .map(|i| format!("  swatch_{i}: '{hex}{i:02}'"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // The shared structural skeleton: identical key tokens across both files,
        // forming a long matching run that the detector reports.
        let skeleton: String = (1..=40)
            .map(|i| format!("  group_{i}:\n    foreground: color_role_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let palette =
            |hex: &str| -> String { format!("colors:\n{}\ncore:\n{skeleton}\n", differing(hex)) };
        let pa = dir.path().join(format!("{sub}/{stem_a}.yml"));
        let pb = dir.path().join(format!("{sub}/{stem_b}.yml"));
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, palette("1e1e2e")).unwrap();
        std::fs::write(&pb, palette("24273a")).unwrap();
        (
            SourceFile {
                path: pa,
                language: Language::Yaml,
            },
            SourceFile {
                path: pb,
                language: Language::Yaml,
            },
        )
    }

    #[test]
    fn no_false_positive_on_theme_palette_variants() {
        // Regression test for issue #4417.
        // catppuccin palette variants (Mocha vs Macchiato) share an identical
        // YAML key schema but hold distinct color hex values. Living in the same
        // `themes/` directory, they are intentional parallel variants — the data
        // itself, not an abstraction over it — so the structural clone must not be
        // flagged.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) =
            write_palette_pair(&dir, "themes", "catppuccin-mocha", "catppuccin-macchiato");
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "color-theme palette variants in a themes/ directory must not be flagged"
        );
    }

    #[test]
    fn palette_variants_outside_theme_dir_still_flagged() {
        // Negative guard for the theme/palette exemption: the same two
        // structurally-cloned YAML files in a non-theme directory must still be
        // flagged — the suppression is gated on a theme-collection directory name.
        // This also proves the crafted YAML genuinely trips the detector, so the
        // themes/ suppression test is not vacuous.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) = write_palette_pair(&dir, "config", "a", "b");
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "structurally-cloned data files outside a theme dir must still be flagged"
        );
    }

    #[test]
    fn non_data_files_in_theme_dir_still_flagged() {
        // Negative guard for the extension gate: two cloned non-data files (`.rs`)
        // in a `themes/` directory must still be flagged — the exemption is scoped
        // to data/config files, not to the directory wholesale.
        let dir = tempfile::tempdir().unwrap();
        let dup = format!("fn f() {{\n{}\n}}", large_rust_block(20));
        let pa = dir.path().join("themes/a.rs");
        let pb = dir.path().join("themes/b.rs");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &dup).unwrap();
        std::fs::write(&pb, &dup).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "cloned non-data files in a themes/ directory must still be flagged"
        );
    }

    #[test]
    fn are_theme_palette_pair_recognizes_sibling_variant_subdirs() {
        use std::path::Path;
        // varletjs/varlet FP (#6920): byte-identical per-component theme-config
        // module at the same file name in two sibling variant dirs (`dark` vs
        // `md3-light`) whose common parent is `themes/` → suppressed.
        assert!(are_theme_palette_pair(
            Path::new("packages/varlet-ui/src/themes/dark/alert.ts"),
            Path::new("packages/varlet-ui/src/themes/md3-light/alert.ts"),
        ));
        // The directory-gap fix is extension-agnostic within the allowed set: a
        // sibling-variant `.json` config is suppressed the same way.
        assert!(are_theme_palette_pair(
            Path::new("themes/dark/x.json"),
            Path::new("themes/light/x.json"),
        ));
        // Sibling subdirs but the grandparent is not a theme collection → genuine
        // duplication, not suppressed.
        assert!(!are_theme_palette_pair(
            Path::new("src/widgets/dark/alert.ts"),
            Path::new("src/widgets/light/alert.ts"),
        ));
        // Different file names → genuine duplication, not suppressed.
        assert!(!are_theme_palette_pair(
            Path::new("themes/dark/alert.ts"),
            Path::new("themes/light/button.ts"),
        ));
        // Disallowed extension (`.rs` is not a theme-config extension) → not
        // suppressed even with the sibling-variant shape.
        assert!(!are_theme_palette_pair(
            Path::new("themes/dark/alert.rs"),
            Path::new("themes/light/alert.rs"),
        ));
        // More than one directory level apart (grandparents differ) → not a
        // sibling-variant pair, not suppressed.
        assert!(!are_theme_palette_pair(
            Path::new("themes/dark/sub/alert.ts"),
            Path::new("themes/light/alert.ts"),
        ));
    }

    #[test]
    fn are_theme_palette_pair_preserves_same_dir_data_behavior() {
        use std::path::Path;
        // Case 1 is unchanged: two data files in the same themes/ directory are a
        // pair, …
        assert!(are_theme_palette_pair(
            Path::new("themes/catppuccin-mocha.yml"),
            Path::new("themes/catppuccin-macchiato.yml"),
        ));
        // … but a code file in the same themes/ directory is NOT — the
        // sibling-variant widening never relaxes the same-dir data-only rule.
        assert!(!are_theme_palette_pair(
            Path::new("themes/alert.ts"),
            Path::new("themes/button.ts"),
        ));
    }

    /// Builds two scaffold template variant files at the same directory under a
    /// `cli/template/` context with near-identical content and returns the
    /// `SourceFile` pair.
    fn write_scaffold_pair(
        dir: &tempfile::TempDir,
        sub: &str,
        stem_a: &str,
        stem_b: &str,
        ext: &str,
    ) -> (SourceFile, SourceFile) {
        let block = large_ts_block(20);
        let pa = dir.path().join(format!("{sub}/{stem_a}.{ext}"));
        let pb = dir.path().join(format!("{sub}/{stem_b}.{ext}"));
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let lang = if ext == "tsx" {
            Language::Tsx
        } else {
            Language::TypeScript
        };
        (
            SourceFile {
                path: pa,
                language: lang,
            },
            SourceFile {
                path: pb,
                language: lang,
            },
        )
    }

    #[test]
    fn no_false_positive_on_scaffold_template_variants() {
        // Regression test for issue #1751.
        // create-t3-app ships one file per feature combination under
        // `cli/template/extras/`. The variants intentionally share large blocks
        // because each is copied verbatim into the scaffolded project — the
        // duplication is load-bearing and cannot be refactored away.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) = write_scaffold_pair(
            &dir,
            "cli/template/extras/src/server/api/trpc-app",
            "with-auth-db",
            "with-better-auth",
            "ts",
        );
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "scaffold template variant files (with-*) must not be flagged as clones"
        );

        let dir2 = tempfile::tempdir().unwrap();
        let (fc, fd) = write_scaffold_pair(
            &dir2,
            "cli/template/extras/src/app/page",
            "with-auth-trpc-tw",
            "with-better-auth-trpc-tw",
            "tsx",
        );
        assert!(
            lint_files(&[&fc, &fd]).is_empty(),
            "scaffold template variant .tsx files (with-*) must not be flagged as clones"
        );
    }

    #[test]
    fn scaffold_exemption_requires_both_context_and_naming() {
        // Negative guard: `with-*` files outside a scaffold/template context are
        // ordinary modules whose duplication is still a genuine smell.
        let dir = tempfile::tempdir().unwrap();
        let (fa, fb) = write_scaffold_pair(
            &dir,
            "src/server/api",
            "with-auth-db",
            "with-better-auth",
            "ts",
        );
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "with-* duplicates outside a scaffold/template directory must still be flagged"
        );

        // Negative guard: ordinary file names under `template/` are not scaffold
        // feature variants, so their duplication is still flagged.
        let dir2 = tempfile::tempdir().unwrap();
        let (fc, fd) = write_scaffold_pair(
            &dir2,
            "cli/template/extras/src/server",
            "auth-db",
            "better-auth",
            "ts",
        );
        assert_eq!(
            lint_files(&[&fc, &fd]).len(),
            1,
            "non-variant-named duplicates under template/ must still be flagged"
        );
    }

    /// Shared test-spec scaffolding mirroring the saurenya page specs from issue
    /// #4038: the `vitest` import line, a one-key `MockSearch` object-literal
    /// line (`sort: "name:asc",`), and the router-mock line
    /// (`useNavigate: () => navigateSpy,`), padded with mock-factory and helper
    /// boilerplate so the duplicated run exceeds `MIN_TOKENS`.
    fn shared_test_scaffolding() -> String {
        let helpers: String = (1..=20)
            .map(|i| format!("const fixture_{i} = buildResponse({i}, \"row_{i}\");"))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "import {{ describe, expect, it, vi }} from \"vitest\";\n\
             const mockSearch = {{\n\
               sort: \"name:asc\",\n\
             }};\n\
             vi.mock(\"@tanstack/react-router\", () => ({{\n\
               getRouteApi: () => ({{\n\
                 useSearch: () => mockSearch,\n\
                 useNavigate: () => navigateSpy,\n\
               }}),\n\
               useNavigate: () => navigateSpy,\n\
             }}));\n\
             {helpers}\n"
        )
    }

    #[test]
    fn no_false_positive_on_test_spec_scaffolding() {
        // Regression test for issue #4038.
        // Sibling page specs share a large block of setup scaffolding — the
        // test-runner import, the per-route `MockSearch` stub, and the router
        // mock. The duplication is intentional (each spec is self-contained;
        // extracting a helper loses per-route type precision), so it must not be
        // flagged as a clone.
        let dir = tempfile::tempdir().unwrap();
        let block = shared_test_scaffolding();
        let pa = dir.path().join("categories-page.test.tsx");
        let pb = dir.path().join("laboratories-page.test.tsx");
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Tsx,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Tsx,
        };
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "shared test-spec scaffolding across sibling specs must not be flagged as clones"
        );
    }

    #[test]
    fn test_sibling_exemption_requires_both_files_to_be_specs() {
        // Negative guard: the exemption is scoped to spec ↔ spec pairs. The same
        // duplicated block across a test spec and a production module is still a
        // genuine smell (the production copy should reuse, not duplicate), so it
        // must still be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = shared_test_scaffolding();
        let pa = dir.path().join("categories-page.test.tsx");
        let pb = dir.path().join("categories-page.tsx");
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Tsx,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Tsx,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "duplication between a test spec and a production module must still be flagged"
        );
    }

    #[test]
    fn shared_test_infrastructure_still_flagged() {
        // Negative guard: the exemption is for self-contained *specs*, not shared
        // test infrastructure. Two near-identical files under `test-helpers/` are
        // reusable utilities whose duplication is a genuine smell — extracting a
        // shared module is the right fix — so they must still be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = shared_test_scaffolding();
        let pa = dir.path().join("test-helpers/categories-fixtures.ts");
        let pb = dir.path().join("test-helpers/laboratories-fixtures.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "duplicated shared test infrastructure (test-helpers/) must still be flagged"
        );
    }

    #[test]
    fn are_test_spec_siblings_recognizes_examples() {
        use std::path::Path;
        assert!(are_test_spec_siblings(
            Path::new("src/app/features/categories/components/categories-page.test.tsx"),
            Path::new("src/app/features/laboratories/components/laboratories-page.test.tsx"),
        ));
        // Files directly inside a `__tests__/` directory are specs.
        assert!(are_test_spec_siblings(
            Path::new("src/__tests__/categories.tsx"),
            Path::new("src/__tests__/laboratories.tsx"),
        ));
        // One side is a production module → not a spec-sibling pair.
        assert!(!are_test_spec_siblings(
            Path::new("src/app/features/categories/components/categories-page.test.tsx"),
            Path::new("src/app/features/categories/components/categories-page.tsx"),
        ));
        // Shared test infrastructure (test-helpers/, fixtures/) is not a spec —
        // duplication there is extractable and must stay flagged.
        assert!(!are_test_spec_siblings(
            Path::new("src/test-helpers/categories-fixtures.ts"),
            Path::new("src/test-helpers/laboratories-fixtures.ts"),
        ));
        assert!(!are_test_spec_siblings(
            Path::new("src/fixtures/a.ts"),
            Path::new("src/fixtures/b.ts"),
        ));
        // Neither side is a test → not a spec-sibling pair.
        assert!(!are_test_spec_siblings(
            Path::new("src/a.tsx"),
            Path::new("src/b.tsx"),
        ));
    }

    #[test]
    fn are_scaffold_template_pair_recognizes_examples() {
        use std::path::Path;
        assert!(are_scaffold_template_pair(
            Path::new("cli/template/extras/src/server/api/trpc-app/with-auth-db.ts"),
            Path::new("cli/template/extras/src/server/api/trpc-app/with-better-auth.ts"),
        ));
        // Different directory → not a pair.
        assert!(!are_scaffold_template_pair(
            Path::new("cli/template/extras/src/server/with-auth-db.ts"),
            Path::new("cli/template/extras/src/app/with-better-auth.ts"),
        ));
        // Not under a scaffold context → not a pair.
        assert!(!are_scaffold_template_pair(
            Path::new("src/server/api/with-auth-db.ts"),
            Path::new("src/server/api/with-better-auth.ts"),
        ));
        // Not feature-variant stems → not a pair.
        assert!(!are_scaffold_template_pair(
            Path::new("cli/template/extras/auth-db.ts"),
            Path::new("cli/template/extras/better-auth.ts"),
        ));
        // `within` must not match the `with-` prefix.
        assert!(!are_scaffold_template_pair(
            Path::new("cli/template/extras/within.ts"),
            Path::new("cli/template/extras/within-bounds.ts"),
        ));
    }

    #[test]
    fn are_scaffold_template_pair_recognizes_sibling_variant_subpaths() {
        use std::path::Path;
        // varletjs/varlet FP: identical file at the same relative subpath in two
        // sibling project-variant dirs (`tsx` vs `sfc`) under a `template/`
        // ancestor → suppressed.
        assert!(are_scaffold_template_pair(
            Path::new(
                "packages/varlet-cli/template/generators/config/i18n/tsx/src/locale/index.ts"
            ),
            Path::new(
                "packages/varlet-cli/template/generators/config/i18n/sfc/src/locale/index.ts"
            ),
        ));
        // Same shape but no scaffold ancestor → genuine clone, not suppressed.
        assert!(!are_scaffold_template_pair(
            Path::new("app/tsx/src/locale/index.ts"),
            Path::new("app/sfc/src/locale/index.ts"),
        ));
        // Two diverging segments under a template ancestor → not single-segment
        // divergence, not suppressed.
        assert!(!are_scaffold_template_pair(
            Path::new("template/a/x/index.ts"),
            Path::new("template/b/y/index.ts"),
        ));
        // The divergence is the trailing file name → genuine duplication.
        assert!(!are_scaffold_template_pair(
            Path::new("template/i18n/src/locale/index.ts"),
            Path::new("template/i18n/src/locale/main.ts"),
        ));
        // Different path depth → not a single-segment divergence.
        assert!(!are_scaffold_template_pair(
            Path::new("template/tsx/src/locale/index.ts"),
            Path::new("template/sfc/locale/index.ts"),
        ));
        // The only scaffold token IS the diverging segment → no scaffold context
        // on the shared path, so not suppressed.
        assert!(!are_scaffold_template_pair(
            Path::new("a/template/x.ts"),
            Path::new("a/scaffold/x.ts"),
        ));
    }

    #[test]
    fn is_locale_variant_pair_recognizes_examples() {
        use std::path::Path;
        assert!(are_locale_variant_pair(
            Path::new("pkgs/core/src/locale/ar-SA/_lib/localize/index.ts"),
            Path::new("pkgs/core/src/locale/ar-EG/_lib/localize/index.ts"),
        ));
        assert!(are_locale_variant_pair(
            Path::new("pkgs/core/src/locale/be-tarask/_lib/localize/index.ts"),
            Path::new("pkgs/core/src/locale/be/_lib/localize/index.ts"),
        ));
        // Filename-coded locale variants under `lang/` share base `ar` (#4737).
        assert!(are_locale_variant_pair(
            Path::new("packages/locale/lang/ar-eg.ts"),
            Path::new("packages/locale/lang/ar.ts"),
        ));
        // Filename-coded locales for unrelated base languages → not a pair.
        assert!(!are_locale_variant_pair(
            Path::new("packages/locale/lang/ar.ts"),
            Path::new("packages/locale/lang/fr.ts"),
        ));
        // Different base language → not a variant pair.
        assert!(!are_locale_variant_pair(
            Path::new("pkgs/core/src/locale/ar-SA/_lib/localize/index.ts"),
            Path::new("pkgs/core/src/locale/fr-FR/_lib/localize/index.ts"),
        ));
        // Same base language but different sub-path → not a variant pair.
        assert!(!are_locale_variant_pair(
            Path::new("src/locale/ar-SA/_lib/localize/index.ts"),
            Path::new("src/locale/ar-EG/_lib/match/index.ts"),
        ));
        // Not under a locale context → not a variant pair.
        assert!(!are_locale_variant_pair(
            Path::new("src/handlers/ar-SA/index.ts"),
            Path::new("src/handlers/ar-EG/index.ts"),
        ));
    }

    #[test]
    fn are_complete_streaming_pair_recognizes_examples() {
        use std::path::Path;
        // Sibling-file shape (nom): bytes/complete.rs vs bytes/streaming.rs.
        assert!(are_complete_streaming_pair(
            Path::new("src/bytes/complete.rs"),
            Path::new("src/bytes/streaming.rs"),
        ));
        // Order-independent.
        assert!(are_complete_streaming_pair(
            Path::new("src/character/streaming.rs"),
            Path::new("src/character/complete.rs"),
        ));
        // Sibling-directory shape: complete/<x>.rs vs streaming/<x>.rs.
        assert!(are_complete_streaming_pair(
            Path::new("src/parsers/complete/tag.rs"),
            Path::new("src/parsers/streaming/tag.rs"),
        ));
        // Same stem in the differing position but not complete/streaming.
        assert!(!are_complete_streaming_pair(
            Path::new("src/bytes/complete.rs"),
            Path::new("src/bytes/partial.rs"),
        ));
        // More than one differing segment → not a counterpart pair.
        assert!(!are_complete_streaming_pair(
            Path::new("src/bytes/complete/tag.rs"),
            Path::new("src/character/streaming/tag.rs"),
        ));
        // Identical paths are not a pair.
        assert!(!are_complete_streaming_pair(
            Path::new("src/bytes/complete.rs"),
            Path::new("src/bytes/complete.rs"),
        ));
    }

    #[test]
    fn no_false_positive_on_complete_streaming_siblings() {
        // Regression test for issue #5115.
        // nom (and winnow, …) split their public API into two symmetric module
        // trees, `complete` and `streaming`, whose functions share near-identical
        // bodies — the only difference is end-of-input handling. The duplication
        // is the documented API design, not refactorable copy-paste, so sibling
        // complete.rs/streaming.rs files must not be flagged as clones.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn f() {{\n{}\n}}", large_rust_block(20));
        let pa = dir.path().join("src/bytes/complete.rs");
        let pb = dir.path().join("src/bytes/streaming.rs");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "complete/streaming sibling modules must not be flagged as clones"
        );
    }

    #[test]
    fn complete_streaming_exemption_requires_both_siblings() {
        // Negative guard for issue #5115: the exemption fires only when the two
        // paths differ in exactly one segment that is complete↔streaming. A file
        // merely named `complete.rs` cloned against an ordinarily-named sibling is
        // still a genuine smell and must stay flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn f() {{\n{}\n}}", large_rust_block(20));
        let pa = dir.path().join("src/bytes/complete.rs");
        let pb = dir.path().join("src/bytes/helpers.rs");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "a `complete.rs` cloned against an ordinarily-named sibling must still be flagged"
        );
    }

    #[test]
    fn are_arch_sibling_pair_recognizes_examples() {
        use std::path::Path;
        // ISA siblings under a shared `arch/` ancestor: differing immediate child.
        assert!(are_arch_sibling_pair(
            Path::new("src/arch/x86_64/sse2/memchr.rs"),
            Path::new("src/arch/wasm32/simd128/memchr.rs"),
        ));
        assert!(are_arch_sibling_pair(
            Path::new("src/arch/aarch64/neon/packedpair.rs"),
            Path::new("src/arch/wasm32/simd128/packedpair.rs"),
        ));
        // Same `arch/<isa>/` subtree (equal immediate child) → not a sibling pair.
        assert!(!are_arch_sibling_pair(
            Path::new("src/arch/x86_64/sse2/memchr.rs"),
            Path::new("src/arch/x86_64/sse2/packedpair.rs"),
        ));
        // No `arch` component → not a sibling pair (keys on the `arch` token, not
        // on differing directory names).
        assert!(!are_arch_sibling_pair(
            Path::new("src/x86_64/sse2/memchr.rs"),
            Path::new("src/wasm32/simd128/memchr.rs"),
        ));
        // `arch/` trees under different ancestors → not a sibling pair.
        assert!(!are_arch_sibling_pair(
            Path::new("foo/arch/x86_64/memchr.rs"),
            Path::new("bar/arch/wasm32/memchr.rs"),
        ));
        // One side has no component after `arch` → not a sibling pair.
        assert!(!are_arch_sibling_pair(
            Path::new("src/arch"),
            Path::new("src/arch/x86_64/memchr.rs"),
        ));
    }

    #[test]
    fn no_false_positive_on_arch_isa_siblings() {
        // Regression test for issue #6514.
        // memchr (and std, core, compiler-builtins, …) ship one SIMD
        // implementation of the same algorithm per CPU instruction set under
        // `src/arch/<isa>/`. The bodies are structurally identical modulo
        // ISA-specific intrinsic types and cannot be unified without runtime
        // dispatch, so sibling files whose immediate `arch/` child differs must
        // not be flagged as clones.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn f() {{\n{}\n}}", large_rust_block(20));
        let pa = dir.path().join("src/arch/x86_64/sse2/memchr.rs");
        let pb = dir.path().join("src/arch/wasm32/simd128/memchr.rs");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pb.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "ISA-sibling files across arch/<isa>/ subtrees must not be flagged as clones"
        );
    }

    #[test]
    fn arch_clones_within_same_isa_subtree_still_flagged() {
        // Negative guard for issue #6514: the exemption fires only when the
        // immediate `arch/` child differs. Two duplicated files inside the SAME
        // `arch/x86_64/sse2/` subtree share the same immediate child, so genuine
        // copy-paste there must still be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn f() {{\n{}\n}}", large_rust_block(20));
        let pa = dir.path().join("src/arch/x86_64/sse2/memchr.rs");
        let pb = dir.path().join("src/arch/x86_64/sse2/packedpair.rs");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "duplication within the same arch/<isa>/ subtree must still be flagged"
        );
    }

    #[test]
    fn arch_exemption_requires_the_arch_token() {
        // Negative guard for issue #6514: the suppression hinges on the `arch`
        // directory-convention token, not merely on differing directory names.
        // The same two structurally-cloned files under sibling directories that
        // are NOT below an `arch/` ancestor must still be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn f() {{\n{}\n}}", large_rust_block(20));
        let pa = dir.path().join("src/x86_64/sse2/memchr.rs");
        let pb = dir.path().join("src/wasm32/simd128/memchr.rs");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pb.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::Rust,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::Rust,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "structurally-cloned files not under an arch/ ancestor must still be flagged"
        );
    }

    /// Writes a Rust crate at `<dir>/<crate_name>/` with a minimal `Cargo.toml`
    /// and `src/<file>` carrying `content`, returning the source file.
    fn write_crate_file(
        dir: &tempfile::TempDir,
        crate_name: &str,
        file: &str,
        content: &str,
    ) -> SourceFile {
        let crate_dir = dir.path().join(crate_name);
        let src = crate_dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            crate_dir.join("Cargo.toml"),
            format!("[package]\nname = \"{crate_name}\"\nversion = \"0.0.0\"\n"),
        )
        .unwrap();
        let path = src.join(file);
        std::fs::write(&path, content).unwrap();
        SourceFile {
            path,
            language: Language::Rust,
        }
    }

    #[test]
    fn no_false_positive_on_cross_cargo_crate_duplication() {
        // Regression test for issue #6208.
        // A standalone/"lite" workspace member (regex-lite) deliberately copies
        // code from another member (regex-automata) to stay dependency-free. The
        // files live in separate Cargo crates, each with its own Cargo.toml; the
        // only no-clones remedy — extracting a shared module — would force the
        // cross-crate dependency the lite crate is designed to avoid, so the
        // duplication must not be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn interpolate() {{\n{}\n}}", large_rust_block(20));
        let fa = write_crate_file(&dir, "regex-automata", "interpolate.rs", &block);
        let fb = write_crate_file(&dir, "regex-lite", "interpolate.rs", &block);
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "cross-Cargo-crate duplication (regex-lite copies regex-automata) must not be flagged"
        );
    }

    #[test]
    fn intra_cargo_crate_duplication_still_flagged() {
        // Precision guard for the cross-crate gate (issue #6208): two near-identical
        // files within the SAME Cargo crate are trivially refactorable into a
        // shared module, so intra-crate duplication is still flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = format!("fn interpolate() {{\n{}\n}}", large_rust_block(20));
        let fa = write_crate_file(&dir, "regex", "a.rs", &block);
        let fb = write_crate_file(&dir, "regex", "b.rs", &block);
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "intra-crate duplication must still be flagged"
        );
    }

    /// Writes an npm package at `<dir>/<pkg_name>/` with a minimal `package.json`
    /// and a source file at `<rel>` (relative to the package root, e.g.
    /// `src/useMutationState.ts`) carrying `content`, returning the source file.
    fn write_npm_package_file(
        dir: &tempfile::TempDir,
        pkg_name: &str,
        rel: &str,
        content: &str,
    ) -> SourceFile {
        let pkg_dir = dir.path().join(pkg_name);
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            format!("{{\n  \"name\": \"@tanstack/{pkg_name}\"\n}}\n"),
        )
        .unwrap();
        let path = pkg_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        SourceFile {
            path,
            language: Language::TypeScript,
        }
    }

    #[test]
    fn no_false_positive_on_cross_npm_package_adapter_copy() {
        // Regression test for issue #6941.
        // `@tanstack/react-query` and `@tanstack/preact-query` are separate npm
        // packages in the TanStack Query monorepo that deliberately copy the
        // framework-adapter layer from each other (same hook algorithm, different
        // framework primitives) to stay dependency-isolated. The two files live in
        // different packages (different `package.json` roots) at the same relative
        // path `src/useMutationState.ts`; the only no-clones remedy — extracting a
        // shared package — would force the cross-package dependency the authors
        // avoided, so the duplication must not be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let fa = write_npm_package_file(&dir, "react-query", "src/useMutationState.ts", &block);
        let fb = write_npm_package_file(&dir, "preact-query", "src/useMutationState.ts", &block);
        assert!(
            lint_files(&[&fa, &fb]).is_empty(),
            "cross-npm-package adapter copies at the same relative path must not be flagged"
        );
    }

    #[test]
    fn intra_npm_package_duplication_still_flagged() {
        // Precision guard for the cross-npm gate (issue #6941): two near-identical
        // files within the SAME npm package (one `package.json` root) are trivially
        // refactorable into a shared module, so intra-package duplication is still
        // flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let fa = write_npm_package_file(&dir, "react-query", "src/useMutationState.ts", &block);
        let fb = write_npm_package_file(&dir, "react-query", "src/useQueries.ts", &block);
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "intra-package duplication must still be flagged"
        );
    }

    #[test]
    fn cross_npm_package_different_relative_path_still_flagged() {
        // Precision guard for the cross-npm gate (issue #6941): the relative-path
        // identity is required. Two files in different packages but at DIFFERENT
        // relative paths are ordinary cross-package duplication, not a parallel-
        // layout adapter copy, so they must still be flagged.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let fa = write_npm_package_file(&dir, "react-query", "src/useMutationState.ts", &block);
        let fb = write_npm_package_file(&dir, "preact-query", "src/useQueries.ts", &block);
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "cross-package duplication at differing relative paths must still be flagged"
        );
    }

    #[test]
    fn cross_npm_exemption_requires_package_manifests() {
        // Non-vacuity + no-manifest guard for issue #6941: the same two files at an
        // identical relative path but with NO enclosing `package.json` resolve to
        // `None` and are not suppressed — proving the crafted block trips the
        // detector and the exemption hinges on the package-root walk, not on the
        // path shape alone.
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let pa = dir.path().join("react-query/src/useMutationState.ts");
        let pb = dir.path().join("preact-query/src/useMutationState.ts");
        std::fs::create_dir_all(pa.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pb.parent().unwrap()).unwrap();
        std::fs::write(&pa, &block).unwrap();
        std::fs::write(&pb, &block).unwrap();
        let fa = SourceFile {
            path: pa,
            language: Language::TypeScript,
        };
        let fb = SourceFile {
            path: pb,
            language: Language::TypeScript,
        };
        assert_eq!(
            lint_files(&[&fa, &fb]).len(),
            1,
            "identical relative paths without package.json roots must still be flagged"
        );
    }

    /// Full tokens straight from the tree, as tree-sitter reports them.
    fn tokens_from_tree(file: &SourceFile, source: &str) -> Vec<Token> {
        fn walk(node: tree_sitter::Node<'_>, tag: u8, source: &[u8], out: &mut Vec<Token>) {
            if node.is_error() || node.is_missing() {
                return;
            }
            if node.child_count() == 0 {
                if !is_comment_kind(node.kind()) {
                    out.push(Token {
                        kind_id: node.kind_id(),
                        start_byte: node.start_byte(),
                        end_byte: node.end_byte(),
                        line: node.start_position().row + 1,
                        hash: token_hash(tag, node.kind_id(), &source[node.byte_range()]),
                    });
                }
                return;
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                walk(child, tag, source, out);
            }
        }
        let mut parser = Parser::new();
        let tree = parsing::parse_with_grammar(&mut parser, file.language, source.as_bytes())
            .expect("fixture parses");
        let mut out = Vec::new();
        let tag = grammar_family(file.language).expect("fixture has a clone grammar");
        walk(tree.root_node(), tag, source.as_bytes(), &mut out);
        out
    }

    #[test]
    fn compact_tokens_expand_to_the_tree_tokens() {
        let rust = "fn a() {\r\n    let s = r#\"one\r\ntwo\nthree\"#;\r\n    /* block\n comment */ let n = 1;\n}\n\nfn b() -> u8 { 2 }\n";
        let ts = "const a = `x\ny`;\n// line\r\nfunction f(n: number) {\n  return n + 1;\n}\n";
        for (path, language, source) in [
            ("/a.rs", Language::Rust, rust),
            ("/a.ts", Language::TypeScript, ts),
        ] {
            let file = make_file(path, language);
            let mut parser = Parser::new();
            let mut shared = SharedParse::new(&mut parser, language, source);
            let leaves = tokenize_file(&file, &mut shared).expect("tokenizable fixture");
            let tag = grammar_family(language).expect("fixture has a clone grammar");
            let expanded = expand_tokens(&leaves, source.as_bytes(), tag);
            assert_eq!(expanded, tokens_from_tree(&file, source), "{path}");
        }
    }

    #[test]
    fn reference_files_are_matched_but_never_report() {
        let dir = tempfile::tempdir().unwrap();
        let block = large_ts_block(20);
        let write = |rel: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &block).unwrap();
            make_file(path.to_str().unwrap(), Language::TypeScript)
        };
        // A relaxed reference is filtered out before the reporter split.
        let relaxed = write("examples/r0.ts");
        let r1 = write("src/r1.ts");
        let r2 = write("src/r2.ts");
        let scanned = write("src/s.ts");
        let key = |d: &Diagnostic| (d.path.to_path_buf(), d.line, d.message.clone());

        let restricted: Vec<_> = crate::cross_file_cache::lint_files::<Pass>(
            &[&scanned],
            &[&relaxed, &r1, &r2],
            &Config::default(),
            None,
        )
        .iter()
        .map(key)
        .collect();
        let filtered: Vec<_> = lint_files(&[&relaxed, &r1, &r2, &scanned])
            .iter()
            .filter(|d| *d.path == *scanned.path)
            .map(key)
            .collect();

        assert_eq!(restricted.len(), 1, "got {restricted:?}");
        assert_eq!(restricted, filtered);
        assert!(
            restricted[0].2.contains("r1.ts"),
            "canonical is the first reference"
        );
    }
}
