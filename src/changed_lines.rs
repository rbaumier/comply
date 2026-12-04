//! Diff-scoped diagnostic filtering.
//!
//! Parses `git diff --unified=0` (or `git show -U0`) for the selected
//! scan mode and returns, for each file, the set of line numbers that
//! were added or modified on the `+` side. Used by `--diff-only` to
//! drop diagnostics on pre-existing lines so CI only complains about
//! what the current change introduced.
//!
//! Rules still run on the full file so context-dependent checks work;
//! only the reporting step is filtered.
//!
//! Each rule declares which lines can make its finding.
//! A finding may sit on a line the change keeps.
//! It stays when the change touches what its scope names.

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::cli::ScanMode;
use crate::diagnostic::Diagnostic;
use crate::files::Language;
use crate::project::k8s_index::{PlacedObject, placed_objects};
use crate::rules::backend::{ANY_KIND, FindingScope};

/// What the selected scan mode changed, per repo-relative file.
/// Lines are 1-based, on the new side.
/// `BTreeSet` keeps lookups O(log n) on large diffs.
#[derive(Debug, Default)]
pub struct ChangedLines {
    /// Lines the change adds or modifies.
    added: FxHashMap<PathBuf, BTreeSet<usize>>,
    /// Lines right before a removal; 0 is the top.
    removed: FxHashMap<PathBuf, BTreeSet<usize>>,
    /// Both sides of each hunk, in order.
    hunks: FxHashMap<PathBuf, Vec<Sides>>,
    /// Lines opening a YAML document.
    markers: FxHashMap<PathBuf, BTreeSet<usize>>,
    /// Kinds of the documents the change touches.
    kinds: TouchedKinds,
    /// Manifest files the change deletes, from the root.
    deleted: Vec<PathBuf>,
}

/// Kinds of the manifests a change touches.
/// The index reads YAML and JSON files.
#[derive(Debug, Default)]
struct TouchedKinds {
    /// Kinds named by a deleted file.
    named: BTreeSet<String>,
    /// Whether a touched document's kind is unknown.
    is_unknown: bool,
}

impl TouchedKinds {
    /// Reads `body`, a line the change adds or removes.
    /// `path` holds it; `None` for a deleted file.
    fn read(&mut self, path: Option<&Path>, body: &[u8]) {
        if let Some(path) = path {
            // The patch hides the kind of a document it edits.
            let language = Language::from_path(path);
            self.is_unknown |=
                language.is_some_and(crate::project::k8s_index::is_manifest_language);
            return;
        }
        let Some(value) = body.strip_prefix(b"kind:") else {
            // A kind written otherwise hides its value.
            self.is_unknown |= memchr::memmem::find(body, b"kind").is_some();
            return;
        };
        match kind_value(value) {
            Some(kind) => {
                self.named.insert(kind);
            }
            None => self.is_unknown = true,
        }
    }

    /// Whether a touched document may be of one of `kinds`.
    fn may_hold(&self, kinds: &[&str]) -> bool {
        let is_named = |kind: &&str| {
            let is_any = *kind == ANY_KIND && !self.named.is_empty();
            is_any || self.named.contains(*kind)
        };
        self.is_unknown || kinds.iter().any(is_named)
    }
}

/// The kind a top-level `kind:` line names.
/// `None` when it names none plainly.
fn kind_value(value: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(value).ok()?;
    let plain = text.split(" #").next()?.trim();
    let unquoted = plain
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| plain.strip_prefix('\'')?.strip_suffix('\''))
        .unwrap_or(plain);
    let is_plain =
        !unquoted.is_empty() && unquoted.bytes().all(|byte| byte.is_ascii_alphanumeric());
    is_plain.then(|| unquoted.to_owned())
}

impl ChangedLines {
    /// Whether the change touches the document holding `line`.
    /// Touching means adding or removing one of its lines.
    /// A file without document markers is one document.
    fn touches_document(&self, path: &Path, line: usize) -> bool {
        let markers = self.markers.get(path);
        let opening = markers.and_then(|set| set.range(..=line).next_back());
        let start = opening.copied().unwrap_or(0);
        let closing = markers.and_then(|set| set.range(line.saturating_add(1)..).next());
        let end = closing.copied().unwrap_or(usize::MAX);
        let is_added = self
            .added
            .get(path)
            .is_some_and(|set| set.range(start..end).next().is_some());
        // A removal right before the marker may touch either document.
        let gaps = start.saturating_sub(1)..end;
        let is_removed = self
            .removed
            .get(path)
            .is_some_and(|set| set.range(gaps).next().is_some());
        is_added || is_removed
    }

    /// Manifest files the change deletes, from the root.
    #[must_use]
    pub fn deleted(&self) -> &[PathBuf] {
        &self.deleted
    }

    /// Whether the change touches lines `first` to `last` of `path`.
    /// A removal between two of them touches them.
    #[must_use]
    pub fn touches_lines(&self, path: &Path, first: usize, last: usize) -> bool {
        self.hunks_of(path)
            .iter()
            .any(|sides| sides.meets(first, last))
    }

    /// Base lines of lines `first` to `last` of `path`.
    /// Kept lines give theirs; a hunk pairs no line.
    /// Lines all changed give the lines their hunks replaced.
    #[must_use]
    pub fn base_lines(&self, path: &Path, first: usize, last: usize) -> BTreeSet<usize> {
        let hunks = self.hunks_of(path);
        let added = self.added.get(path);
        let kept: BTreeSet<usize> = (first..=last)
            .filter(|line| added.is_none_or(|lines| !lines.contains(line)))
            .map(|line| base_line(hunks, line))
            .collect();
        if !kept.is_empty() {
            return kept;
        }
        hunks
            .iter()
            .filter(|sides| sides.meets(first, last))
            .flat_map(|sides| sides.old_lines())
            .collect()
    }

    /// The hunks of `path`, in order.
    fn hunks_of(&self, path: &Path) -> &[Sides] {
        self.hunks.get(path).map_or(&[], Vec::as_slice)
    }

    /// Linked rules whose kinds the change may touch.
    /// Their findings may sit in files the change keeps.
    #[must_use]
    pub fn linked_rules(&self) -> Vec<String> {
        let rules = crate::rules::all_rule_defs_static().iter();
        rules
            .filter(|rule| match finding_scope(rule.meta.id) {
                FindingScope::Linked(kinds) => self.kinds.may_hold(kinds),
                FindingScope::Line | FindingScope::Document => false,
            })
            .map(|rule| rule.meta.id.to_owned())
            .collect()
    }
}

/// Scope of the findings of rule `id`.
/// `Line` for a rule that declares none.
fn finding_scope(id: &str) -> FindingScope {
    static SCOPES: OnceLock<FxHashMap<&'static str, FindingScope>> = OnceLock::new();
    let scopes = SCOPES.get_or_init(|| {
        let rules = crate::rules::all_rule_defs_static().iter();
        rules
            .filter_map(|rule| {
                let mut scopes = rule
                    .backends
                    .iter()
                    .filter_map(|(_, backend)| backend.finding_scope());
                let wide = scopes.find(|scope| *scope != FindingScope::Line)?;
                Some((rule.meta.id, wide))
            })
            .collect()
    });
    scopes.get(id).copied().unwrap_or(FindingScope::Line)
}

/// Compute the set of changed lines per file for the given scan mode.
/// `ScanMode::All` has no associated diff — returns an empty map and
/// the caller should have already rejected `--diff-only` at the CLI
/// layer. Kept infallible here so callers don't need a separate branch.
pub fn changed_lines(mode: &ScanMode) -> Result<ChangedLines> {
    if let ScanMode::Commit(sha) = mode {
        refuse_merge(sha)?;
    }
    let Some(mut cmd) = git_diff(mode, PATCH_FLAGS) else {
        return Ok(ChangedLines::default());
    };
    let mut changed = parse_unified_diff(&run_git_diff(&mut cmd)?);
    changed.markers = document_markers(mode, &changed)?;
    changed.deleted = deleted_manifests(mode)?;
    Ok(changed)
}

/// Refuses `sha` when it is a merge commit.
/// git shows a merge as a combined patch.
/// Its `@@@` hunks name no line this reader can place.
fn refuse_merge(sha: &str) -> Result<()> {
    let mut cmd = crate::index_view::git_in(Path::new("."));
    cmd.args(["rev-list", "--no-walk", "--min-parents=2", sha]);
    let merge = run_git_diff(&mut cmd)?;
    if merge.is_empty() {
        return Ok(());
    }
    let what = format!(
        "{sha} is a merge commit, and --diff-only cannot tell which lines it adds. \
         Judge it without --diff-only, or with --range <parent> {sha}"
    );
    Err(crate::toolchain::ToolchainError::Unusable { what }.into())
}

/// Flags of the patch `--diff-only` reads.
/// They undo the config that reshapes hunks or their paths.
/// A moved file shows each line it holds as added.
const PATCH_FLAGS: &[&str] = &[
    NO_RENAMES,
    "--unified=0",
    "--inter-hunk-context=0",
    "--no-color",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// Shows a moved file as removed, then added.
const NO_RENAMES: &str = "--no-renames";

/// Flags that pair each renamed file with its source.
const RENAMES: [&str; 2] = ["--find-renames", "--diff-filter=R"];

/// Git, set to diff the scope of `mode` with `flags`.
/// No external diff, text conversion, attribute or replacement hides content.
/// `None` for a scan with no diff.
fn git_diff(mode: &ScanMode, flags: &[&str]) -> Option<Command> {
    let (head, revs): (&[&str], Vec<&str>) = match mode {
        ScanMode::All(_) => return None,
        ScanMode::WorkingTree => (&["diff"], Vec::new()),
        ScanMode::Staged => (&["diff", "--cached"], Vec::new()),
        ScanMode::LastCommit => (&["diff"], vec!["HEAD~1", "HEAD"]),
        ScanMode::Commit(sha) => (&["show", "--pretty=format:"], vec![sha.as_str()]),
        ScanMode::Range(from, to) => (&["diff"], vec![from.as_str(), to.as_str()]),
    };
    let mut cmd = crate::index_view::git_in(Path::new("."));
    cmd.args(head)
        .args(["--no-ext-diff", "--no-textconv", "--text", "--no-relative"])
        .args(flags)
        .args(revs);
    // This variable overrides `--unified`.
    cmd.env_remove("GIT_DIFF_OPTS")
        .env_remove("GIT_EXTERNAL_DIFF");
    Some(cmd)
}

/// Refuses each `scope` file the patch showed no lines of.
/// A file passes when git counts no line it adds.
/// Paths are relative to the repository root.
pub fn refuse_unread(mode: &ScanMode, scope: &[PathBuf], changed: &ChangedLines) -> Result<()> {
    let unread: Vec<&PathBuf> = scope
        .iter()
        .filter(|path| !changed.added.contains_key(*path))
        .collect();
    if unread.is_empty() {
        return Ok(());
    }
    let Some(mut cmd) = git_diff(mode, &["--numstat", "-z", "--no-renames"]) else {
        return Ok(());
    };
    let added = parse_numstat(&run_git_diff(&mut cmd)?);
    let why = "git showed none of their changed lines to --diff-only, \
               so comply cannot tell which findings are new";
    let gaps: Vec<(PathBuf, String)> = hidden(unread, &added)
        .map(|path| (path.clone(), why.to_owned()))
        .collect();
    crate::toolchain::refuse_unanalyzed(&gaps)
}

/// The manifest files the change deletes, from the repository root.
fn deleted_manifests(mode: &ScanMode) -> Result<Vec<PathBuf>> {
    let flags = ["--name-only", "-z", "--no-renames", "--diff-filter=D"];
    let Some(mut cmd) = git_diff(mode, &flags) else {
        return Ok(Vec::new());
    };
    let listing = run_git_diff(&mut cmd)?;
    Ok(listing
        .split(|&byte| byte == 0)
        .filter_map(crate::index_view::path_of)
        .filter(|path| {
            let language = Language::from_path(path);
            language.is_some_and(crate::project::k8s_index::is_manifest_language)
        })
        .collect())
}

/// The files `keep` accepts on the side `mode` diffs from.
/// A side with no commit holds none.
pub fn base_files(
    mode: &ScanMode,
    top: &Path,
    keep: impl Fn(&Path) -> bool,
) -> Result<crate::index_view::RevisionFiles> {
    use crate::index_view::{Base, revision_files};
    match mode {
        ScanMode::All(_) => Ok(Vec::new()),
        ScanMode::WorkingTree => crate::index_view::index_files(top, keep),
        ScanMode::Staged => match crate::index_view::base_of(top)? {
            Base::Head(sha) => revision_files(top, &sha, keep),
            Base::Orphan(_) | Base::Empty => Ok(Vec::new()),
        },
        ScanMode::LastCommit => revision_files(top, "HEAD~1", keep),
        ScanMode::Commit(sha) => {
            let parent = format!("{sha}^");
            if !is_commit(top, &parent)? {
                return Ok(Vec::new());
            }
            revision_files(top, &parent, keep)
        }
        ScanMode::Range(from, _) => revision_files(top, from, keep),
    }
}

/// Whether `rev` names a commit. A root commit has no parent.
fn is_commit(top: &Path, rev: &str) -> Result<bool> {
    let mut cmd = crate::index_view::git_in(top);
    let target = format!("{rev}^{{commit}}");
    cmd.args(["rev-parse", "--verify", "--quiet"]).arg(target);
    let out = crate::files::run_git(&mut cmd, "git rev-parse for --diff-only")?;
    Ok(out.status.success())
}

/// The `unread` files whose added lines the patch hid.
/// A file git counts no added line for passes.
fn hidden<'p>(
    unread: Vec<&'p PathBuf>,
    added: &FxHashMap<PathBuf, Option<usize>>,
) -> impl Iterator<Item = &'p PathBuf> {
    unread
        .into_iter()
        .filter(|path| added.get(*path) != Some(&Some(0)))
}

/// Lines each file adds, from `git diff --numstat -z`.
/// `None` for a file git counts as binary.
fn parse_numstat(listing: &[u8]) -> FxHashMap<PathBuf, Option<usize>> {
    let mut out = FxHashMap::default();
    let mut fields = listing.split(|&byte| byte == 0);
    while let Some(entry) = fields.next() {
        let mut columns = entry.splitn(3, |&byte| byte == b'\t');
        let added = columns.next().unwrap_or_default();
        // A rename names its source, then its destination.
        let path = match columns.nth(1) {
            Some([]) => fields.nth(1).unwrap_or_default(),
            path => path.unwrap_or_default(),
        };
        if let Ok(path) = std::str::from_utf8(path)
            && !path.is_empty()
        {
            let count = std::str::from_utf8(added).ok().and_then(|n| n.parse().ok());
            out.insert(PathBuf::from(path), count);
        }
    }
    out
}

/// Whether the change makes `diag`, per its scope.
/// An added line makes any finding.
/// A touched document makes its findings.
/// A touched kind makes linked findings naming it.
#[must_use]
pub fn diag_in_diff(diag: &Diagnostic, changed: &ChangedLines) -> bool {
    let path = diag.path.as_ref() as &Path;
    let is_added = changed
        .added
        .get(path)
        .is_some_and(|lines| lines.contains(&diag.line));
    let is_touched = || is_added || changed.touches_document(path, diag.line);
    match finding_scope(&diag.rule_id) {
        FindingScope::Line => is_added,
        FindingScope::Document => is_touched(),
        FindingScope::Linked(kinds) => is_touched() || changed.kinds.may_hold(kinds),
    }
}

/// Return the absolute path to the git repository root (`git rev-parse
/// --show-toplevel`). `None` if we're not in a git repo or git isn't
/// available — callers treat that as "no prefix stripping needed".
#[must_use]
pub fn git_repo_root() -> Option<PathBuf> {
    let mut cmd = crate::files::git_command();
    cmd.args(["rev-parse", "--show-toplevel"]);
    let out = crate::files::run_git(&mut cmd, "git rev-parse --show-toplevel").ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8(out.stdout).ok()?;
    Some(PathBuf::from(path.trim()))
}

/// Run git and hand back its stdout as raw bytes.
///
/// A diff embeds the content of every changed file, so its bytes are only
/// as decodable as the files themselves — a latin-1 CSV fixture in the
/// range puts non-UTF-8 bytes in the output. Decoding happens later, per
/// header line, so a file comply does not even lint cannot fail the run.
fn run_git_diff(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = crate::files::run_git(cmd, "git for --diff-only")?;
    if !out.status.success() {
        let args: Vec<_> = cmd.get_args().collect();
        return Err(crate::files::git_failure(&format!("git {args:?}"), &out).into());
    }
    Ok(out.stdout)
}

/// Parse unified-diff output into `(path → changed line numbers)`.
/// Recognises the two file-delimiter forms git emits:
///   `diff --git a/FOO b/FOO`  → used for in-place edits
///   `+++ b/FOO`               → the canonical "destination" path line
/// We key off `+++` because `diff --git` headers can lie for renames
/// (they show the OLD path). The destination path is always accurate.
///
/// A `+++ /dev/null` line means the file was deleted — we drop it.
///
/// A hunk header reads `@@ -X,Y +A,B @@`.
/// `A` is its first new line, counted from 1.
/// `B` is its line count, 1 when omitted.
/// Only the lines git prints with `+` count as changed.
/// A line printed with `-` marks where it was removed.
///
/// Every `+++` file gets an entry, even one that adds nothing.
/// `refuse_unread` tells a file git showed from one it hid.
///
/// Works on bytes: everything between the header lines is file content
/// git copied verbatim, and a file whose language comply does not lint
/// (a latin-1 CSV fixture, say) must not be able to break the scan.
/// Only the two header forms above are decoded as text.
fn parse_unified_diff(diff: &[u8]) -> ChangedLines {
    let mut out = ChangedLines::default();
    let mut current: Option<PathBuf> = None;
    // Content can read like a header.
    // So a hunk is read by count.
    let mut hunk = Hunk::default();

    for line in diff.split(|&byte| byte == b'\n') {
        let (lines, n) = match hunk.read(line) {
            Step::Added(n) => (&mut out.added, n),
            Step::Removed(after) => (&mut out.removed, after),
            Step::Kept => continue,
            Step::Left => {
                hunk = read_header(line, &mut current, &mut out);
                continue;
            }
        };
        let body = line.get(1..).unwrap_or_default();
        out.kinds.read(current.as_deref(), body);
        if let Some(path) = current.as_ref() {
            lines.entry(path.clone()).or_default().insert(n);
        }
    }
    out
}

/// Reads a `line` met outside any hunk.
/// It may name a path or open a hunk.
/// Returns the opened hunk, or a closed one.
fn read_header(line: &[u8], current: &mut Option<PathBuf>, out: &mut ChangedLines) -> Hunk {
    if let Some(rest) = line.strip_prefix(b"+++ ") {
        *current = parse_destination_path(rest);
        if let Some(path) = current.as_ref() {
            out.added.entry(path.clone()).or_default();
        }
        return Hunk::default();
    }
    let Some(header) = line.strip_prefix(b"@@ ") else {
        return Hunk::default();
    };
    let Some(hunk) = parse_hunk_header(header) else {
        // A hunk comply cannot read leaves its file unread.
        if let Some(path) = current.take() {
            out.added.remove(&path);
            out.removed.remove(&path);
            out.hunks.remove(&path);
        }
        return Hunk::default();
    };
    if let Some(path) = current.as_ref() {
        out.hunks.entry(path.clone()).or_default().push(hunk.sides);
    }
    hunk
}

/// What is left to read of a hunk.
#[derive(Debug, Default, PartialEq, Eq)]
struct Hunk {
    /// Lines still due on the old side.
    old: usize,
    /// Lines still due on the new side.
    new: usize,
    /// Number of the next new-side line.
    next: usize,
    /// The ranges its header names.
    sides: Sides,
}

/// Both sides of a hunk, each as `(start, count)`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Sides {
    /// The base side.
    old: (usize, usize),
    /// The new side.
    new: (usize, usize),
}

impl Sides {
    /// Whether the hunk changes new lines `first` to `last`.
    /// A removal counts when a line of them follows it.
    fn meets(self, first: usize, last: usize) -> bool {
        let (start, count) = self.new;
        if count == 0 {
            return (first..last).contains(&start);
        }
        start <= last && first <= side_end(self.new)
    }

    /// The base lines the hunk replaces.
    fn old_lines(self) -> std::ops::Range<usize> {
        let (start, count) = self.old;
        start..start.saturating_add(count)
    }
}

/// The last line of side `(start, count)`.
/// An empty side gives the line before its gap.
fn side_end((start, count): (usize, usize)) -> usize {
    match count {
        0 => start,
        _ => start.saturating_add(count).saturating_sub(1),
    }
}

/// The base line of new `line`, which no hunk changed.
/// The last hunk before it gives the shift.
fn base_line(hunks: &[Sides], line: usize) -> usize {
    match hunks.iter().rfind(|sides| side_end(sides.new) < line) {
        Some(sides) => line
            .saturating_sub(side_end(sides.new))
            .saturating_add(side_end(sides.old)),
        None => line,
    }
}

/// What one hunk line was.
enum Step {
    /// A line git adds, by its new-side number.
    Added(usize),
    /// A line git removes, by the new-side line before it.
    Removed(usize),
    /// A context line, or a no-newline note.
    Kept,
    /// Not a line of this hunk.
    Left,
}

impl Hunk {
    /// Reads `line` as the next line of the hunk.
    /// A line that cannot belong to it closes the hunk.
    fn read(&mut self, line: &[u8]) -> Step {
        match line.first() {
            Some(b'\\') => Step::Kept,
            Some(b'+') if self.new > 0 => {
                let added = self.next;
                self.next = added.saturating_add(1);
                self.new = self.new.saturating_sub(1);
                Step::Added(added)
            }
            Some(b'-') if self.old > 0 => {
                self.old = self.old.saturating_sub(1);
                Step::Removed(self.next.saturating_sub(1))
            }
            // Config can print an empty context line bare.
            Some(b' ') | None if self.old > 0 && self.new > 0 => {
                self.next = self.next.saturating_add(1);
                self.old = self.old.saturating_sub(1);
                self.new = self.new.saturating_sub(1);
                Step::Kept
            }
            _ => {
                *self = Self::default();
                Step::Left
            }
        }
    }
}

/// Decode the destination path from a `+++ ` line — the bytes after the
/// prefix, e.g. `b/src/app.ts\t2024-01-01`.
///
/// The path is the one part of a diff comply needs as text. A path git
/// could not encode as UTF-8 names a file our own discovery pass already
/// refuses (`files::parse_git_output`), so skipping its hunks costs no
/// coverage — and skipping beats aborting the run that gates the commit.
fn parse_destination_path(rest: &[u8]) -> Option<PathBuf> {
    // Git quotes a name holding odd bytes, C-style.
    let is_quoted = rest.starts_with(b"\"");
    let bytes = if is_quoted {
        unquote(rest)
    } else {
        Some(rest.to_vec())
    };
    let Some(text) = bytes.and_then(|bytes| String::from_utf8(bytes).ok()) else {
        let shown = String::from_utf8_lossy(rest);
        eprintln!(
            "comply: --diff-only skipped a file whose diff path is not valid UTF-8: {}",
            crate::output::path_line(Path::new(shown.trim()))
        );
        return None;
    };
    // Git appends a tab to a name holding a space.
    let raw = if is_quoted {
        text.as_str()
    } else {
        text.split('\t').next()?
    };
    if raw == "/dev/null" {
        return None;
    }
    Some(PathBuf::from(raw.strip_prefix("b/").unwrap_or(raw)))
}

/// Unquotes a name git quoted C-style.
/// `quoted` starts on the opening quote.
/// `None` when the quote never closes.
fn unquote(quoted: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = quoted.iter().copied().skip(1);
    let mut out = Vec::with_capacity(quoted.len());
    let octal = |digit: u8| matches!(digit, b'0'..=b'7').then_some(digit & 7);
    while let Some(byte) = bytes.next() {
        let decoded = match byte {
            b'"' => return Some(out),
            b'\\' => match bytes.next()? {
                b'a' => 0x07,
                b'b' => 0x08,
                b't' => b'\t',
                b'n' => b'\n',
                b'v' => 0x0b,
                b'f' => 0x0c,
                b'r' => b'\r',
                high @ b'0'..=b'3' => {
                    let mid = octal(bytes.next()?)?;
                    let low = octal(bytes.next()?)?;
                    ((high & 3) << 6) | (mid << 3) | low
                }
                other => other,
            },
            other => other,
        };
        out.push(decoded);
    }
    None
}

/// The hunk a unified-diff header opens.
/// Input follows `@@ `, as in `-12,3 +14,2 @@`.
/// Only the ranges are decoded, not the snippet after.
fn parse_hunk_header(body: &[u8]) -> Option<Hunk> {
    let close = body.windows(3).position(|window| window == b" @@")?;
    let ranges = std::str::from_utf8(body.get(..close)?).ok()?;
    let mut ranges = ranges.split_whitespace();
    let old = hunk_range(ranges.next()?.strip_prefix('-')?)?;
    let new = hunk_range(ranges.next()?.strip_prefix('+')?)?;
    let (start, count) = new;
    // An empty side names the line before its gap.
    let next = if count == 0 {
        start.saturating_add(1)
    } else {
        start
    };
    let hunk = Hunk {
        old: old.1,
        new: count,
        next,
        sides: Sides { old, new },
    };
    ranges.next().is_none().then_some(hunk)
}

/// `(start, count)` of one side of a hunk, such as `14,2`.
/// A missing count is one.
fn hunk_range(range: &str) -> Option<(usize, usize)> {
    match range.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((range.parse().ok()?, 1)),
    }
}

/// Pattern of a line opening or closing a YAML document.
const MARKER_PATTERN: &str = r"^(---|\.\.\.)([[:space:]]|$)";

/// The most paths one `git grep` names.
/// It keeps the command line under every system's limit.
const GREP_PATHS: usize = 100;

/// Document-opening lines per YAML file, on the side `mode` judges.
/// A document runs to the next marker.
/// Only the YAML files the change touches are read.
fn document_markers(
    mode: &ScanMode,
    changed: &ChangedLines,
) -> Result<FxHashMap<PathBuf, BTreeSet<usize>>> {
    let (scope, rev): (&[&str], Option<&str>) = match mode {
        ScanMode::All(_) => return Ok(FxHashMap::default()),
        ScanMode::WorkingTree => (&[], None),
        ScanMode::Staged => (&["--cached"], None),
        ScanMode::LastCommit => (&[], Some("HEAD")),
        ScanMode::Commit(sha) => (&[], Some(sha.as_str())),
        ScanMode::Range(_, to) => (&[], Some(to.as_str())),
    };
    let mut specs: Vec<String> = changed
        .added
        .keys()
        .filter(|path| Language::from_path(path) == Some(Language::Yaml))
        .filter_map(|path| path.to_str())
        .map(|path| format!(":(top,literal){path}"))
        .collect();
    specs.sort_unstable();
    let prefix = rev.map(|rev| format!("{rev}:")).unwrap_or_default();
    let mut markers = FxHashMap::default();
    for batch in specs.chunks(GREP_PATHS) {
        let mut cmd = crate::index_view::git_in(Path::new("."));
        // Config could add a column field to each record.
        cmd.args([
            "-c",
            "grep.column=false",
            "grep",
            "--no-color",
            "--no-textconv",
        ])
        .args([
            "--full-name",
            "-I",
            "-z",
            "-n",
            "-o",
            "-E",
            "-e",
            MARKER_PATTERN,
        ])
        .args(scope)
        .args(rev)
        .arg("--")
        .args(batch);
        let out = crate::files::run_git(&mut cmd, "git grep for --diff-only")?;
        // Git exits 1 when no line matches.
        let is_unmatched = out.status.code() == Some(1) && out.stdout.is_empty();
        if !out.status.success() && !is_unmatched {
            return Err(crate::files::git_failure("git grep for --diff-only", &out).into());
        }
        markers.extend(parse_markers(&out.stdout, &prefix));
    }
    Ok(markers)
}

/// Marker lines per file, read from `git grep` output.
/// Each record: path, line, match, then a newline.
/// `prefix` is the revision naming each path.
fn parse_markers(listing: &[u8], prefix: &str) -> FxHashMap<PathBuf, BTreeSet<usize>> {
    let mut out: FxHashMap<PathBuf, BTreeSet<usize>> = FxHashMap::default();
    let mut fields = listing.split(|&byte| byte == 0);
    let mut path = fields.next().unwrap_or_default();
    while let (Some(number), Some(tail)) = (fields.next(), fields.next()) {
        let name = std::str::from_utf8(path)
            .ok()
            .map(|name| name.strip_prefix(prefix).unwrap_or(name));
        let line = std::str::from_utf8(number)
            .ok()
            .and_then(|number| number.parse().ok());
        if let (Some(name), Some(line)) = (name, line) {
            out.entry(PathBuf::from(name)).or_default().insert(line);
        }
        // A match holds no newline; the next path follows it.
        path = tail
            .splitn(2, |&byte| byte == b'\n')
            .nth(1)
            .unwrap_or_default();
    }
    out
}

/// Keeps the findings [`diag_in_diff`] places in the change.
/// An empty change keeps none.
pub fn retain_in_diff(diagnostics: &mut Vec<Diagnostic>, changed: &ChangedLines) {
    diagnostics.retain(|d| diag_in_diff(d, changed));
}

/// Rule whose findings measure a comment block.
const BLOCK_RULE: &str = crate::rules::comment_max_block_words::META.id;
/// Rule whose findings measure a whole file.
const FILE_RULE: &str = crate::rules::file_size_limit::META.id;

/// Takes out the findings [`judge_measured`] decides.
pub fn take_measured(diagnostics: &mut Vec<Diagnostic>) -> Vec<Diagnostic> {
    let is_measured = |diag: &Diagnostic| {
        [BLOCK_RULE, FILE_RULE].contains(&diag.rule_id.as_ref()) || is_document(diag)
    };
    let (measured, kept) = std::mem::take(diagnostics)
        .into_iter()
        .partition(is_measured);
    *diagnostics = kept;
    measured
}

/// Whether `diag` comes from a rule of document scope.
fn is_document(diag: &Diagnostic) -> bool {
    finding_scope(&diag.rule_id) == FindingScope::Document
}

/// The `measured` findings the change makes.
/// A file finding needs a grown file.
/// A block must outgrow its linked blocks.
/// A document finding needs fewer in its base object.
pub fn judge_measured(
    mode: &ScanMode,
    top: &Path,
    changed: &ChangedLines,
    measured: Vec<Diagnostic>,
    config: &crate::config::Config,
) -> Result<Vec<Diagnostic>> {
    if measured.is_empty() {
        return Ok(measured);
    }
    let paths: BTreeSet<PathBuf> = measured
        .iter()
        .map(|diag| diag.path.to_path_buf())
        .collect();
    let mut documented: FxHashMap<&Path, Vec<&Diagnostic>> = FxHashMap::default();
    for diag in measured.iter().filter(|diag| is_document(diag)) {
        documented.entry(diag.path.as_ref()).or_default().push(diag);
    }
    let renames = if documented.is_empty() {
        Renames::default()
    } else {
        Renames::read(mode)?
    };
    let sources: BTreeSet<&Path> = paths.iter().map(|path| renames.source_of(path)).collect();
    let base: FxHashMap<PathBuf, Vec<u8>> = base_files(mode, top, |path| sources.contains(path))?
        .into_iter()
        .collect();
    let ids: FxHashSet<&str> = measured.iter().map(|diag| diag.rule_id.as_ref()).collect();
    let rules: Vec<crate::rules::RuleDef> = crate::rules::all_rule_defs()
        .into_iter()
        .filter(|rule| rule.meta.id != FILE_RULE && ids.contains(rule.meta.id))
        .collect();
    let mut sides: FxHashMap<PathBuf, Measured> = FxHashMap::default();
    for path in &paths {
        let source = renames.source_of(path);
        let file = top.join(path);
        let before = base
            .get(source)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
        let now = crate::index_view::read_to_string(&file).ok();
        let lint = |at: &Path, text: Option<&str>| {
            text.map_or_else(Vec::new, |text| lint_side(at, text, &rules, config))
        };
        let now_found = lint(&file, now.as_deref());
        let before_found = lint(&top.join(source), before.as_deref());
        let objects = documented.get(path.as_path()).and_then(|found| {
            let judged = Version {
                path,
                text: now.as_deref()?,
                found: found.clone(),
            };
            let base = Version {
                path: source,
                text: before.as_deref()?,
                found: before_found
                    .iter()
                    .filter(|diag| is_document(diag))
                    .collect(),
            };
            Some(Objects::new(&judged, &base, renames.diff_of(path, changed)))
        });
        let measured = Measured {
            now_blocks: blocks_in(&now_found, now.as_deref()),
            before_blocks: blocks_in(&before_found, before.as_deref()),
            objects,
            now,
            before,
        };
        sides.insert(path.clone(), measured);
    }
    Ok(measured
        .into_iter()
        .filter(|diag| {
            let side = sides.get(diag.path.as_ref() as &Path);
            side.is_none_or(|side| side.makes(diag, changed))
        })
        .collect())
}

/// One file as [`judge_measured`] reads it.
struct Measured {
    /// The judged text; `None` when unread.
    now: Option<String>,
    /// The base text; `None` when the base lacks the file.
    before: Option<String>,
    /// Over-budget blocks of the judged text.
    now_blocks: Vec<Block>,
    /// Over-budget blocks of the base.
    before_blocks: Vec<Block>,
    /// Its manifest objects; `None` without document findings.
    objects: Option<Objects>,
}

/// A block over budget.
struct Block {
    /// Its first line.
    first: usize,
    /// Its last line.
    last: usize,
    /// Its word count; `None` when unread.
    words: Option<usize>,
}

impl Measured {
    /// Whether the change makes `diag`.
    fn makes(&self, diag: &Diagnostic, changed: &ChangedLines) -> bool {
        if is_document(diag) {
            let is_known = self
                .objects
                .as_ref()
                .is_some_and(|objects| objects.knows(diag));
            return diag_in_diff(diag, changed) && !is_known;
        }
        let (Some(now), Some(before)) = (&self.now, &self.before) else {
            // A new or unread file keeps its findings.
            return true;
        };
        if diag.rule_id == FILE_RULE {
            let lines_of = crate::rules::file_size_limit::line_count;
            return lines_of(now) > lines_of(before);
        }
        let path = diag.path.as_ref() as &Path;
        let (first, last) = block_lines(diag, now);
        if !changed.touches_lines(path, first, last) {
            return false;
        }
        let start = self
            .now_blocks
            .iter()
            .position(|block| block.first == first);
        start.is_none_or(|start| self.outgrows(path, start, changed))
    }

    /// Whether the blocks linked to new block `start` outgrew theirs.
    /// A block new to the budget links none. It grows.
    fn outgrows(&self, path: &Path, start: usize, changed: &ChangedLines) -> bool {
        let links: Vec<BTreeSet<usize>> = self
            .now_blocks
            .iter()
            .map(|block| {
                let old = changed.base_lines(path, block.first, block.last);
                let before = self.before_blocks.iter().enumerate();
                before
                    .filter(|(_, base)| old.range(base.first..=base.last).next().is_some())
                    .map(|(index, _)| index)
                    .collect()
            })
            .collect();
        let (news, bases) = linked_blocks(&links, start);
        let now = words_of(&self.now_blocks, &news);
        match (now, words_of(&self.before_blocks, &bases)) {
            (Some(now), Some(before)) => now > before,
            // An unread count keeps the finding.
            _ => true,
        }
    }
}

/// One side of a file, as [`Objects`] reads it.
struct Version<'a> {
    /// The file, from the root; it names the language.
    path: &'a Path,
    /// Its text.
    text: &'a str,
    /// The document findings on it.
    found: Vec<&'a Diagnostic>,
}

/// A judged file's manifest objects, paired with its base.
struct Objects {
    /// Objects of the judged text, in order.
    now: Vec<PlacedObject>,
    /// The base object each judged object continues.
    counterparts: Vec<Option<usize>>,
    /// Judged findings by object, rule and message.
    now_counts: FxHashMap<FindingKey, usize>,
    /// Base findings by object, rule and message.
    before_counts: FxHashMap<FindingKey, usize>,
}

/// An object's index, a rule and a message.
type FindingKey = (usize, String, String);

impl Objects {
    /// Pairs the objects of `judged` with those of `base`.
    /// `diff` places the judged lines on the base.
    fn new(judged: &Version, base: &Version, diff: &ChangedLines) -> Self {
        let now = placed_objects(judged.path, judged.text);
        let before = placed_objects(base.path, base.text);
        let reach = |object: &PlacedObject| diff.base_lines(judged.path, object.first, object.last);
        Self {
            counterparts: counterparts(&now, &before, reach),
            now_counts: counts(&judged.found, &now),
            before_counts: counts(&base.found, &before),
            now,
        }
    }

    /// Whether the base object of `diag` held as many.
    /// Like findings share its rule and message.
    fn knows(&self, diag: &Diagnostic) -> bool {
        let Some(object) = object_at(&self.now, diag.line) else {
            return false;
        };
        let Some(Some(base)) = self.counterparts.get(object) else {
            return false;
        };
        let count = |counts: &FxHashMap<FindingKey, usize>, index: usize| {
            let key = (index, diag.rule_id.to_string(), diag.message.clone());
            counts.get(&key).copied().unwrap_or(0)
        };
        count(&self.now_counts, object) <= count(&self.before_counts, *base)
    }
}

/// The base object each of `now` continues, by index.
/// Equal kind and name pair first.
/// Else the lone same-kind base object its lines `reach`.
fn counterparts(
    now: &[PlacedObject],
    before: &[PlacedObject],
    reach: impl Fn(&PlacedObject) -> BTreeSet<usize>,
) -> Vec<Option<usize>> {
    let mut taken: FxHashSet<usize> = FxHashSet::default();
    let mut paired: Vec<Option<usize>> = now
        .iter()
        .map(|object| {
            let mut bases = before.iter().enumerate();
            let (index, _) = bases
                .find(|(index, base)| !taken.contains(index) && is_same_object(object, base))?;
            taken.insert(index);
            Some(index)
        })
        .collect();
    let reached: Vec<Option<usize>> = now
        .iter()
        .zip(&paired)
        .map(|(object, pair)| {
            let lines = pair.is_none().then(|| reach(object))?;
            let is_linked = |base: &PlacedObject| {
                base.kind == object.kind && lines.range(base.first..=base.last).next().is_some()
            };
            let bases = before.iter().enumerate();
            let mut linked =
                bases.filter(|(index, base)| !taken.contains(index) && is_linked(base));
            let (first, _) = linked.next()?;
            linked.next().is_none().then_some(first)
        })
        .collect();
    for (pair, base) in paired.iter_mut().zip(&reached) {
        let is_alone = reached.iter().filter(|other| *other == base).count() == 1;
        if base.is_some() && is_alone {
            *pair = *base;
        }
    }
    paired
}

/// Whether `object` and `base` name one object.
/// An object without a name names none.
fn is_same_object(object: &PlacedObject, base: &PlacedObject) -> bool {
    let is_named = object.id.is_some();
    is_named && (&object.kind, &object.id) == (&base.kind, &base.id)
}

/// Findings by object of `objects`, rule and message.
/// A finding outside every object counts nowhere.
fn counts(found: &[&Diagnostic], objects: &[PlacedObject]) -> FxHashMap<FindingKey, usize> {
    let mut counts: FxHashMap<FindingKey, usize> = FxHashMap::default();
    for diag in found {
        let Some(object) = object_at(objects, diag.line) else {
            continue;
        };
        let key = (object, diag.rule_id.to_string(), diag.message.clone());
        let count = counts.entry(key).or_default();
        *count = count.saturating_add(1);
    }
    counts
}

/// The index of the object whose document holds `line`.
fn object_at(objects: &[PlacedObject], line: usize) -> Option<usize> {
    objects
        .iter()
        .position(|object| (object.first..=object.last).contains(&line))
}

/// The files a change renames, with their sources.
#[derive(Default)]
struct Renames {
    /// The base path of each renamed file.
    sources: FxHashMap<PathBuf, PathBuf>,
    /// The hunks of each renamed file against its source.
    changed: ChangedLines,
}

impl Renames {
    /// The files `mode` renames, as git pairs them.
    fn read(mode: &ScanMode) -> Result<Self> {
        let listing = [&["--name-status", "-z"][..], &RENAMES].concat();
        let Some(mut cmd) = git_diff(mode, &listing) else {
            return Ok(Self::default());
        };
        let sources = parse_renames(&run_git_diff(&mut cmd)?);
        let patch: Vec<&str> = PATCH_FLAGS
            .iter()
            .copied()
            .filter(|flag| *flag != NO_RENAMES)
            .chain(RENAMES)
            .collect();
        let changed = match git_diff(mode, &patch) {
            Some(mut cmd) if !sources.is_empty() => parse_unified_diff(&run_git_diff(&mut cmd)?),
            Some(_) | None => ChangedLines::default(),
        };
        Ok(Self { sources, changed })
    }

    /// The base path of `path`: its source, or itself.
    fn source_of<'p>(&'p self, path: &'p Path) -> &'p Path {
        self.sources.get(path).map_or(path, PathBuf::as_path)
    }

    /// The diff placing the lines of `path` on its base.
    fn diff_of<'c>(&'c self, path: &Path, changed: &'c ChangedLines) -> &'c ChangedLines {
        if self.sources.contains_key(path) {
            &self.changed
        } else {
            changed
        }
    }
}

/// The source of each file a `-z` name-status `listing` renames.
fn parse_renames(listing: &[u8]) -> FxHashMap<PathBuf, PathBuf> {
    let fields: Vec<&[u8]> = listing
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    let (records, _) = fields.as_chunks::<3>();
    records
        .iter()
        .filter_map(|[_, from, to]| {
            let from = crate::index_view::path_of(from)?;
            Some((crate::index_view::path_of(to)?, from))
        })
        .collect()
}

/// The new and base blocks linked to new block `start`.
/// `links` holds the base blocks each new block pairs.
fn linked_blocks(links: &[BTreeSet<usize>], start: usize) -> (BTreeSet<usize>, BTreeSet<usize>) {
    let bases_of = |news: &BTreeSet<usize>| -> BTreeSet<usize> {
        let linked = news.iter().filter_map(|&index| links.get(index));
        linked.flatten().copied().collect()
    };
    let mut news = BTreeSet::from([start]);
    // Each round adds a block, so `links.len()` rounds end it.
    for _ in 0..links.len() {
        let bases = bases_of(&news);
        let reached: BTreeSet<usize> = links
            .iter()
            .enumerate()
            .filter(|(index, linked)| news.contains(index) || !linked.is_disjoint(&bases))
            .map(|(index, _)| index)
            .collect();
        if reached.len() == news.len() {
            break;
        }
        news = reached;
    }
    let bases = bases_of(&news);
    (news, bases)
}

/// The summed words of blocks `picked`.
/// `None` when one is unread.
fn words_of(blocks: &[Block], picked: &BTreeSet<usize>) -> Option<usize> {
    picked.iter().try_fold(0_usize, |sum, &index| {
        let words = blocks.get(index)?.words?;
        Some(sum.saturating_add(words))
    })
}

/// The first and last lines of block finding `diag`.
/// Its span covers the block's lines in `text`.
fn block_lines(diag: &Diagnostic, text: &str) -> (usize, usize) {
    let block = diag
        .span
        .and_then(|(start, len)| text.get(start..start.saturating_add(len)));
    let breaks = block.map_or(0, |lines| {
        lines.trim_end_matches('\n').matches('\n').count()
    });
    (diag.line, diag.line.saturating_add(breaks))
}

/// The findings `rules` make on `text`, a side of `file`.
/// No suppression applies, and no project is read.
fn lint_side(
    file: &Path,
    text: &str,
    rules: &[crate::rules::RuleDef],
    config: &crate::config::Config,
) -> Vec<Diagnostic> {
    let Some(language) = Language::from_path(file) else {
        return Vec::new();
    };
    let project = crate::project::ProjectCtx::empty();
    let dispatch = crate::engine::LangDispatch::build(rules, language, &project, config);
    crate::engine::lint_in_memory_with_dispatch(
        file,
        language,
        text,
        config,
        &dispatch,
        Some(&project),
    )
}

/// The over-budget blocks among `found`, the findings on `text`.
fn blocks_in(found: &[Diagnostic], text: Option<&str>) -> Vec<Block> {
    let Some(text) = text else {
        return Vec::new();
    };
    found
        .iter()
        .filter(|diag| diag.rule_id == BLOCK_RULE)
        .map(|diag| {
            let (first, last) = block_lines(diag, text);
            let words = crate::rules::comment_max_block_words::words_in(&diag.message);
            Block { first, last, words }
        })
        .collect()
}

/// The repo-relative form of a diagnostic's path.
/// [`ChangedLines`] keys its lines by that form.
/// A relative path counts from `base`, where git listed.
/// A path outside `repo_root` comes back unchanged.
#[must_use]
pub fn normalise_path(path: &Path, repo_root: &Path, base: &Path) -> PathBuf {
    crate::files::absolute(base, path)
        .strip_prefix(repo_root)
        .map_or_else(|_| path.to_path_buf(), Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_hunk() {
        let diff = "\
diff --git a/foo.rs b/foo.rs
--- a/foo.rs
+++ b/foo.rs
@@ -1,0 +2,3 @@
+added line 2
+added line 3
+added line 4
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        let lines = got.get(&PathBuf::from("foo.rs")).expect("file present");
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![2, 3, 4]);
    }

    #[test]
    fn parses_multiple_hunks_same_file() {
        let diff = "\
+++ b/bar.rs
@@ -1,0 +1,1 @@
+added top
@@ -10,0 +20,2 @@
+added 20
+added 21
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        let lines = got.get(&PathBuf::from("bar.rs")).expect("file present");
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![1, 20, 21]);
    }

    #[test]
    fn single_line_hunk_without_count_defaults_to_one() {
        // Unified diff omits the count when it equals 1 — `+42 @@` means
        // one line added starting at line 42. The parser must treat the
        // missing count as 1, not 0, or we'd silently drop single-line
        // additions.
        let diff = "\
+++ b/baz.rs
@@ -1,0 +42 @@
+single
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        let lines = got.get(&PathBuf::from("baz.rs")).expect("file present");
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![42]);
    }

    #[test]
    fn pure_deletion_hunk_emits_no_lines() {
        let diff = "\
+++ b/del.rs
@@ -5,3 +4,0 @@
-removed
-removed
-removed
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        assert_eq!(got.get(&PathBuf::from("del.rs")), Some(&BTreeSet::new()));
    }

    // Config or the environment can add context lines.
    // Only `+` lines count, and the next file keeps its header.
    #[test]
    fn context_lines_are_neither_changed_nor_headers() {
        let diff = b"+++ b/a.ts\n@@ -1,6 +1,6 @@\n x\n y\n-z\n+Z\n \n w\n v\n\
                     +++ b/b.ts\n@@ -0,0 +4 @@\n+q\n";
        let got = parse_unified_diff(diff).added;
        let lines = |path: &str| {
            got[&PathBuf::from(path)]
                .iter()
                .copied()
                .collect::<Vec<_>>()
        };
        assert_eq!(lines("a.ts"), [3], "{got:?}");
        assert_eq!(lines("b.ts"), [4], "{got:?}");
    }

    // A hunk comply cannot read leaves its file unread.
    #[test]
    fn an_unreadable_hunk_header_drops_its_file() {
        let diff =
            b"+++ b/a.ts\n@@ -1 +1 @@\n-x\n+y\n@@ -2 +x @@\n+z\n+++ b/b.ts\n@@ -0,0 +1 @@\n+q\n";
        let got = parse_unified_diff(diff).added;
        assert!(!got.contains_key(&PathBuf::from("a.ts")), "{got:?}");
        assert!(got.contains_key(&PathBuf::from("b.ts")), "{got:?}");
    }

    // A rename names its destination after an empty path.
    #[test]
    fn numstat_reads_counts_renames_and_binaries() {
        let listing = b"3\t1\ta.ts\x000\t0\t\x00old.ts\x00new.ts\x00-\t-\tlogo.ts\x00";
        let got = parse_numstat(listing);
        assert_eq!(got.get(&PathBuf::from("a.ts")), Some(&Some(3)));
        assert_eq!(got.get(&PathBuf::from("new.ts")), Some(&Some(0)));
        assert_eq!(got.get(&PathBuf::from("logo.ts")), Some(&None));
        assert_eq!(got.len(), 3, "{got:?}");
    }

    // An unread file passes when git counts no added line.
    #[test]
    fn a_file_the_patch_hid_is_named() {
        let paths: Vec<PathBuf> = ["added.ts", "chmod.ts", "binary.ts", "unlisted.ts"]
            .map(PathBuf::from)
            .into();
        let added = FxHashMap::from_iter([
            (paths[0].clone(), Some(3)),
            (paths[1].clone(), Some(0)),
            (paths[2].clone(), None),
        ]);
        let named: Vec<&PathBuf> = hidden(paths.iter().collect(), &added).collect();
        assert_eq!(named, [&paths[0], &paths[2], &paths[3]]);
    }

    #[test]
    fn skips_dev_null_destination() {
        let diff = "\
+++ /dev/null
@@ -1,5 +0,0 @@
-whole
-file
-deleted
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        assert!(got.is_empty());
    }

    #[test]
    fn handles_multiple_files() {
        let diff = "\
+++ b/a.rs
@@ -1,0 +1,1 @@
+a
+++ b/b.rs
@@ -1,0 +5,2 @@
+b1
+b2
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        let a = got.get(&PathBuf::from("a.rs")).expect("a.rs present");
        let b = got.get(&PathBuf::from("b.rs")).expect("b.rs present");
        assert_eq!(a.iter().copied().collect::<Vec<_>>(), vec![1]);
        assert_eq!(b.iter().copied().collect::<Vec<_>>(), vec![5, 6]);
    }

    #[test]
    fn ignores_lines_outside_hunk_headers() {
        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -1,0 +1,1 @@
+ real
 context (unified=0 should not emit this, but tolerate it)
";
        let got = parse_unified_diff(diff.as_bytes()).added;
        let lines = got.get(&PathBuf::from("x.rs")).expect("x.rs present");
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn non_utf8_diff_body_does_not_drop_the_run_issue_8490() {
        // A CP1252 CSV fixture (0xE9 = `é`) committed on purpose so a reader's
        // latin-1 fallback stays covered. Its bytes land in the diff body of
        // every `--range … --diff-only` run touching it; the sibling `.ts`
        // change must still be attributed.
        let mut diff = Vec::new();
        diff.extend_from_slice(
            b"diff --git a/a.ts b/a.ts\n\
              --- a/a.ts\n\
              +++ b/a.ts\n\
              @@ -1 +1 @@\n\
              -export const x = 1;\n\
              +export const x = 2;\n\
              diff --git a/fixture.csv b/fixture.csv\n\
              new file mode 100644\n\
              --- /dev/null\n\
              +++ b/fixture.csv\n\
              @@ -0,0 +1,2 @@\n",
        );
        diff.extend_from_slice(b"+Nom;D\xe9signation\r\n");
        diff.extend_from_slice(b"+A;B\r\n");

        let got = parse_unified_diff(&diff).added;
        let ts = got.get(&PathBuf::from("a.ts")).expect("a.ts present");
        assert_eq!(ts.iter().copied().collect::<Vec<_>>(), vec![1]);
        let csv = got.get(&PathBuf::from("fixture.csv")).expect("csv present");
        assert_eq!(csv.iter().copied().collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn non_utf8_diff_body_keeps_the_staged_gate_issue_8502() {
        // Byte-for-byte the `git diff --cached --unified=0` of the issue's
        // reproducer: a latin-1 CSV appended to alongside a staged `.ts` line.
        // The gate must report the `.ts` line, which is its entire job.
        //
        // The trailing hunk-header context is where git puts the line before
        // the hunk; git strips the unprintable byte out of it (`Caf`, not
        // `Caf<0xE9>`). The third file below drops that assumption: a raw
        // 0xE9 in the context tail must not cost the file its hunk either.
        let mut diff = Vec::new();
        diff.extend_from_slice(
            b"diff --git a/a.ts b/a.ts\n\
              --- a/a.ts\n\
              +++ b/a.ts\n\
              @@ -1,0 +2 @@ export const one = 1;\n\
              +export const two = a ? b ? 1 : 2 : 3;\n\
              diff --git a/sample.csv b/sample.csv\n\
              --- a/sample.csv\n\
              +++ b/sample.csv\n\
              @@ -2,0 +3 @@ Caf\n",
        );
        diff.extend_from_slice(b"+Th\xe9\n");
        diff.extend_from_slice(b"+++ b/raw.csv\n@@ -2,0 +9 @@ Caf\xe9\n+Th\xe9\n");

        let got = parse_unified_diff(&diff).added;
        let ts = got.get(&PathBuf::from("a.ts")).expect("a.ts present");
        assert_eq!(ts.iter().copied().collect::<Vec<_>>(), vec![2]);
        let csv = got.get(&PathBuf::from("sample.csv")).expect("csv present");
        assert_eq!(csv.iter().copied().collect::<Vec<_>>(), vec![3]);
        let raw = got.get(&PathBuf::from("raw.csv")).expect("raw.csv present");
        assert_eq!(raw.iter().copied().collect::<Vec<_>>(), vec![9]);
    }

    #[test]
    fn non_utf8_path_skips_only_that_file() {
        // Undecodable *path*: that file alone loses its hunks (comply's file
        // discovery refuses such paths anyway), while its neighbours keep theirs.
        let mut diff = Vec::new();
        diff.extend_from_slice(b"+++ b/caf\xe9.csv\n@@ -0,0 +1 @@\n+x\n");
        diff.extend_from_slice(b"+++ b/ok.ts\n@@ -0,0 +7 @@\n+y\n");

        let got = parse_unified_diff(&diff).added;
        assert_eq!(got.len(), 1, "only the decodable path survives: {got:?}");
        let ok = got.get(&PathBuf::from("ok.ts")).expect("ok.ts present");
        assert_eq!(ok.iter().copied().collect::<Vec<_>>(), vec![7]);
    }

    // Git quotes these names in a diff header.
    #[test]
    fn a_quoted_destination_is_unquoted() {
        let diff = b"+++ \"b/caf\\303\\251.ts\"\n@@ -0,0 +1 @@\n+x\n\
                     +++ \"b/a\\tb\\\"c\\\\d.ts\"\n@@ -0,0 +2 @@\n+y\n";
        let got = parse_unified_diff(diff).added;
        let lines = |path: &str| got.get(&PathBuf::from(path)).map(|set| set.len());
        assert_eq!(lines("café.ts"), Some(1), "{got:?}");
        assert_eq!(lines("a\tb\"c\\d.ts"), Some(1), "{got:?}");
    }

    // Only the tab git adds is dropped, never a space.
    #[test]
    fn an_unquoted_name_keeps_its_spaces() {
        let diff = b"+++ b/a b.ts\t\n@@ -0,0 +1 @@\n+x\n+++ b/c.ts \t\n@@ -0,0 +2 @@\n+y\n";
        let got = parse_unified_diff(diff).added;
        assert!(got.contains_key(&PathBuf::from("a b.ts")), "{got:?}");
        assert!(got.contains_key(&PathBuf::from("c.ts ")), "{got:?}");
    }

    #[test]
    fn an_unclosed_quote_names_no_file() {
        assert_eq!(parse_destination_path(b"\"b/a.ts"), None);
        assert_eq!(
            parse_destination_path(b"\"b/a\\9.ts\""),
            Some("a9.ts".into())
        );
    }

    // An added line that reads like a header stays content.
    #[test]
    fn an_added_line_like_a_header_keeps_the_file() {
        let diff = b"+++ b/a.ts\n@@ -0,0 +1,2 @@\n+++ x\n+y\n@@ -4,0 +7 @@\n+z\n\
                     \\ No newline at end of file\n";
        let got = parse_unified_diff(diff).added;
        let a: Vec<usize> = got[&PathBuf::from("a.ts")].iter().copied().collect();
        assert_eq!(a, [1, 2, 7], "{got:?}");
        assert!(!got.contains_key(&PathBuf::from("x")), "{got:?}");
    }

    #[test]
    fn diag_in_diff_matches_changed_line() {
        use crate::diagnostic::Severity;
        let diff = "+++ b/m.rs\n@@ -0,0 +3,2 @@\n+a\n+b\n";
        let changed = parse_unified_diff(diff.as_bytes());
        let on_hit = Diagnostic {
            path: std::sync::Arc::from(std::path::Path::new("m.rs")),
            line: 4,
            column: 1,
            rule_id: "r".into(),
            message: String::new(),
            severity: Severity::Error,
            span: None,
        };
        let on_miss = Diagnostic {
            path: std::sync::Arc::from(std::path::Path::new("m.rs")),
            line: 10,
            column: 1,
            rule_id: "r".into(),
            message: String::new(),
            severity: Severity::Error,
            span: None,
        };
        assert!(diag_in_diff(&on_hit, &changed));
        assert!(!diag_in_diff(&on_miss, &changed));
    }

    #[test]
    fn diag_in_diff_drops_file_not_in_diff() {
        use crate::diagnostic::Severity;
        let changed = ChangedLines::default();
        let diag = Diagnostic {
            path: std::sync::Arc::from(std::path::Path::new("nope.rs")),
            line: 1,
            column: 1,
            rule_id: "r".into(),
            message: String::new(),
            severity: Severity::Error,
            span: None,
        };
        assert!(!diag_in_diff(&diag, &changed));
    }

    #[test]
    fn retain_in_diff_drops_stale_diagnostics() {
        use crate::diagnostic::Severity;
        let diff = "+++ b/k.rs\n@@ -0,0 +5,1 @@\n+new\n";
        let changed = parse_unified_diff(diff.as_bytes());
        let mut diags = vec![
            Diagnostic {
                path: std::sync::Arc::from(std::path::Path::new("k.rs")),
                line: 5,
                column: 1,
                rule_id: "keep".into(),
                message: String::new(),
                severity: Severity::Error,
                span: None,
            },
            Diagnostic {
                path: std::sync::Arc::from(std::path::Path::new("k.rs")),
                line: 99,
                column: 1,
                rule_id: "drop".into(),
                message: String::new(),
                severity: Severity::Error,
                span: None,
            },
        ];
        retain_in_diff(&mut diags, &changed);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].rule_id, "keep");
    }

    /// A finding of `rule` on `line` of `path`.
    fn finding(path: &str, line: usize, rule: &'static str) -> Diagnostic {
        Diagnostic {
            path: std::sync::Arc::from(Path::new(path)),
            line,
            column: 1,
            rule_id: rule.into(),
            message: String::new(),
            severity: crate::diagnostic::Severity::Error,
            span: None,
        }
    }

    /// Rules of the findings `changed` keeps among `diags`.
    fn kept(mut diags: Vec<Diagnostic>, changed: &ChangedLines) -> Vec<String> {
        retain_in_diff(&mut diags, changed);
        diags
            .into_iter()
            .map(|diag| diag.rule_id.to_string())
            .collect()
    }

    // Only the namespace line goes.
    #[test]
    fn keeps_an_absence_finding_of_a_manifest_that_lost_a_line() {
        let diff = "+++ b/cm.yaml\n@@ -4 +3,0 @@\n-  namespace: prod\n";
        let changed = parse_unified_diff(diff.as_bytes());
        let diags = vec![
            finding("cm.yaml", 2, "k8s-require-explicit-namespace"),
            finding("cm.yaml", 2, "no-console"),
        ];
        assert_eq!(kept(diags, &changed), ["k8s-require-explicit-namespace"]);
    }

    #[test]
    fn a_removal_marks_the_new_side_line_before_its_gap() {
        let diff =
            "+++ b/m.yaml\n@@ -1 +0,0 @@\n-e\n@@ -4 +2,0 @@\n-a\n@@ -9,2 +6 @@\n-b\n-c\n+d\n";
        let got = parse_unified_diff(diff.as_bytes());
        let path = PathBuf::from("m.yaml");
        let gaps: Vec<usize> = got.removed[&path].iter().copied().collect();
        let added: Vec<usize> = got.added[&path].iter().copied().collect();
        assert_eq!((gaps, added), (vec![0, 2, 5], vec![6]));
    }

    /// Findings on an untouched Deployment of `deploy.yaml`.
    /// Each rule reads its own kinds elsewhere.
    fn deployment_findings() -> Vec<Diagnostic> {
        vec![
            finding("deploy.yaml", 15, "k8s-non-existent-service-account"),
            finding("deploy.yaml", 20, "k8s-env-value-from-resolves"),
            finding("deploy.yaml", 1, "k8s-require-network-policy"),
            finding("deploy.yaml", 1, "k8s-require-standard-labels"),
        ]
    }

    // The Deployment's file is untouched; another loses its account.
    #[test]
    fn keeps_a_linked_finding_when_a_deleted_file_held_its_kind() {
        let diff = "--- a/sa.yaml\n+++ /dev/null\n@@ -1,4 +0,0 @@\n\
                    -apiVersion: v1\n-kind: ServiceAccount # The pod's.\n-metadata:\n-  name: sa\n";
        let changed = parse_unified_diff(diff.as_bytes());
        assert_eq!(
            kept(deployment_findings(), &changed),
            ["k8s-non-existent-service-account"]
        );
    }

    // The Deployment's document is untouched; its file loses its policy.
    #[test]
    fn keeps_linked_findings_when_a_yaml_file_changes() {
        let diff = "+++ b/deploy.yaml\n@@ -40,6 +39,0 @@\n\
                    ----\n-apiVersion: networking.k8s.io/v1\n-kind: NetworkPolicy\n\
                    -metadata:\n-  name: web\n-spec: {}\n";
        let mut changed = parse_unified_diff(diff.as_bytes());
        changed.markers = parse_markers(b"deploy.yaml\x0030\x00---\n", "");
        assert_eq!(
            kept(deployment_findings(), &changed),
            [
                "k8s-non-existent-service-account",
                "k8s-env-value-from-resolves",
                "k8s-require-network-policy"
            ]
        );
    }

    // A script changes; no manifest can.
    #[test]
    fn drops_linked_findings_when_no_manifest_changes() {
        let diff = "+++ b/app.ts\n@@ -1 +1 @@\n-const kind = 1;\n+const kind = 2;\n";
        let changed = parse_unified_diff(diff.as_bytes());
        assert_eq!(kept(deployment_findings(), &changed), Vec::<String>::new());
    }

    // An account is deleted.
    // Rules reading any kind or accounts rejudge.
    #[test]
    fn names_the_linked_rules_of_a_deleted_kind() {
        let diff = "--- a/sa.yaml\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-apiVersion: v1\n-kind: ServiceAccount\n";
        let mut rules = parse_unified_diff(diff.as_bytes()).linked_rules();
        rules.sort();
        assert_eq!(
            rules,
            ["k8s-dangling-hpa", "k8s-non-existent-service-account"]
        );
    }

    // A YAML or JSON file changes; its kinds are unknown.
    #[test]
    fn names_every_linked_rule_when_a_manifest_file_changes() {
        for name in ["deploy.yaml", "deploy.json"] {
            let diff = format!("+++ b/{name}\n@@ -1 +1 @@\n-a: 1\n+a: 2\n");
            let rules = parse_unified_diff(diff.as_bytes()).linked_rules();
            for id in ["k8s-dangling-service", "k8s-dangling-network-policy"] {
                assert!(rules.iter().any(|rule| rule == id), "{name}: {rules:?}");
            }
        }
    }

    #[test]
    fn names_no_linked_rule_when_no_manifest_changes() {
        let diff = "+++ b/app.ts\n@@ -1 +1 @@\n-const kind = 1;\n+const kind = 2;\n";
        let rules = parse_unified_diff(diff.as_bytes()).linked_rules();
        assert!(rules.is_empty(), "{rules:?}");
    }

    // Two manifests; the change touches the second only.
    #[test]
    fn keeps_absence_findings_of_the_touched_document_only() {
        let diff = "+++ b/all.yaml\n@@ -12 +11,0 @@\n-  namespace: prod\n";
        let mut changed = parse_unified_diff(diff.as_bytes());
        let listing = b"all.yaml\x007\x00---\n";
        changed.markers = parse_markers(listing, "");
        let diags = vec![
            finding("all.yaml", 2, "k8s-require-explicit-namespace"),
            finding("all.yaml", 9, "k8s-require-standard-labels"),
        ];
        assert_eq!(kept(diags, &changed), ["k8s-require-standard-labels"]);
    }

    #[test]
    fn parses_the_document_markers_git_grep_lists() {
        let listing =
            b"HEAD:sub/m.YAML\x002\x00---\nHEAD:sub/m.YAML\x004\x00... \nHEAD:b.yml\x001\x00---\n";
        let got = parse_markers(listing, "HEAD:");
        let lines = |path: &str| {
            got.get(Path::new(path))
                .map(|set| set.iter().copied().collect::<Vec<_>>())
        };
        assert_eq!(
            (lines("sub/m.YAML"), lines("b.yml")),
            (Some(vec![2, 4]), Some(vec![1]))
        );
    }

    #[test]
    fn normalise_path_strips_repo_root() {
        let got = normalise_path(
            Path::new("/repo/src/f.rs"),
            Path::new("/repo"),
            Path::new("/repo"),
        );
        assert_eq!(got, PathBuf::from("src/f.rs"));
    }

    #[test]
    fn normalise_path_leaves_unrelated_paths() {
        let got = normalise_path(
            Path::new("src/f.rs"),
            Path::new("/repo"),
            Path::new("/else"),
        );
        assert_eq!(got, PathBuf::from("src/f.rs"));
    }

    // A path out of a subdirectory climbs by name.
    #[test]
    fn normalise_path_resolves_a_path_out_of_a_subdirectory() {
        let got = normalise_path(
            Path::new("../lib/f.rs"),
            Path::new("/repo"),
            Path::new("/repo/src"),
        );
        assert_eq!(got, PathBuf::from("lib/f.rs"));
    }

    #[test]
    fn normalise_path_resolves_a_path_relative_to_a_subdirectory() {
        let got = normalise_path(
            Path::new("f.rs"),
            Path::new("/repo"),
            Path::new("/repo/src"),
        );
        assert_eq!(got, PathBuf::from("src/f.rs"));
    }

    // Six base lines. A line is added, one replaced, one removed.
    const MOVES: &str = "+++ b/a.ts\n@@ -1,0 +2 @@\n+n\n@@ -4 +5 @@\n-o\n+n\n@@ -6 +6,0 @@\n-o\n";

    #[test]
    fn a_kept_line_maps_to_its_base_line() {
        let changed = parse_unified_diff(MOVES.as_bytes());
        let path = Path::new("a.ts");
        let base = |first, last| {
            changed
                .base_lines(path, first, last)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(base(1, 1), [1]);
        assert_eq!(base(3, 4), [2, 3]);
        // A replaced line gives the base line it replaced.
        assert_eq!(base(5, 5), [4]);
        // Beside kept lines, a hunk pairs none of its lines.
        assert_eq!(base(4, 6), [3, 5]);
        // An added line alone has no base.
        assert!(base(2, 2).is_empty());
    }

    #[test]
    fn a_hunk_touches_the_lines_it_changes_or_splits() {
        let changed = parse_unified_diff(MOVES.as_bytes());
        let touches = |first, last| changed.touches_lines(Path::new("a.ts"), first, last);
        assert!(touches(2, 2));
        assert!(touches(4, 5));
        assert!(!touches(3, 4));
        // The removal after line 6 sits inside lines 6-7.
        assert!(touches(6, 7));
        assert!(!touches(6, 6));
        assert!(!touches(1, 1));
    }

    // Each rename record names its source.
    #[test]
    fn rename_records_name_each_source() {
        let listing = b"\0R090\0rbac/a.yaml\0rbac/b.yaml\0R100\0x.yaml\0y/x.yaml\0";
        let sources = parse_renames(listing);
        let source = |path: &str| sources.get(Path::new(path)).cloned();
        assert_eq!(source("rbac/b.yaml"), Some(PathBuf::from("rbac/a.yaml")));
        assert_eq!(source("y/x.yaml"), Some(PathBuf::from("x.yaml")));
        assert_eq!(sources.len(), 2);
    }

    /// An object of `kind` named `name`, spanning `first` to `last`.
    fn placed(kind: &str, name: &str, first: usize, last: usize) -> PlacedObject {
        let id = Some(("default".to_owned(), name.to_owned()));
        let kind = kind.to_owned();
        PlacedObject {
            kind,
            id,
            first,
            last,
        }
    }

    // Names pair first; then lines pair one object to one.
    #[test]
    fn objects_pair_by_name_then_by_the_lines_they_keep() {
        let before = [
            placed("Secret", "t", 1, 5),
            placed("Secret", "u", 6, 10),
            placed("ServiceAccount", "a", 11, 15),
        ];
        let now = [
            placed("ServiceAccount", "a", 1, 5),
            placed("Secret", "t2", 6, 10),
            placed("Secret", "v", 11, 15),
            placed("ConfigMap", "c", 16, 20),
        ];
        // `t2` keeps lines of `t`. `v` keeps lines of `t` and `u`.
        let reach = |object: &PlacedObject| match object.first {
            6 => BTreeSet::from([2]),
            11 => BTreeSet::from([3, 7]),
            16 => BTreeSet::from([8]),
            _ => BTreeSet::new(),
        };
        let paired = counterparts(&now, &before, reach);
        assert_eq!(paired, [Some(2), Some(0), None, None]);
        // Two objects keeping lines of one base object pair none.
        let shared = |object: &PlacedObject| BTreeSet::from([object.first.min(4)]);
        let paired = counterparts(&now[1..3], &before, shared);
        assert_eq!(paired, [None, None]);
    }

    // Each finding of the base object excuses one finding.
    #[test]
    fn a_finding_its_base_object_held_is_known() {
        let base = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: kilian\n\
                    ---\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\n";
        let judged = base.replace("kilian", "killian");
        let patch = "+++ b/r.yaml\n@@ -4,1 +4,1 @@\n-  name: kilian\n+  name: killian\n";
        let changed = parse_unified_diff(patch.as_bytes());
        let found = |line: usize, message: &str| Diagnostic {
            message: message.to_owned(),
            ..finding("r.yaml", line, "k8s-require-standard-labels")
        };
        let now_found = [found(2, "labels"), found(7, "labels"), found(8, "labels")];
        let base_found = [found(2, "labels"), found(7, "labels")];
        fn side<'a>(text: &'a str, found: &'a [Diagnostic]) -> Version<'a> {
            let path = Path::new("r.yaml");
            let found = found.iter().collect();
            Version { path, text, found }
        }
        let objects = Objects::new(
            &side(&judged, &now_found),
            &side(base, &base_found),
            &changed,
        );
        let known: Vec<bool> = now_found.iter().map(|diag| objects.knows(diag)).collect();
        assert_eq!(known, [true, false, false]);
    }
}
