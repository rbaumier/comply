//! File discovery — finds lintable files via directory walk or git diff.
//!
//! - `ScanMode::All` → directory walk via `ignore` crate (standard_filters
//!   excludes .git/, node_modules/, target/). Also honors `.gitignore`,
//!   `.ignore`, and a comply-specific `.complyignore` (same gitignore
//!   syntax — useful to skip files in comply without affecting git). A
//!   tsconfig still loads a skipped file for type-aware rules. Hidden
//!   dot-directories are skipped. Well-known config dirs (`.storybook/`,
//!   `.vscode/`) are kept. Their real ES imports must reach the
//!   cross-file import index.
//! - Git modes → shell out to `git diff` / `git show` and validate exit
//!   status (silent empty output used to mask real failures). The paths git
//!   lists go through the same `.complyignore` files as the walk.
//! - Each file is classified by extension into a Language; unknown
//!   extensions are silently skipped.

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustc_hash::{FxHashMap, FxHashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::cli::ScanMode;
use crate::config_files::{self, Role};
use crate::index_view::Entries;
use crate::rules::path_utils::normalize_lexical;

const TS_EXTENSIONS: &[&str] = &["ts", "mts", "cts"];
const TSX_EXTENSIONS: &[&str] = &["tsx", "jsx"];
const JS_EXTENSIONS: &[&str] = &["js", "mjs", "cjs"];
const RUST_EXTENSIONS: &[&str] = &["rs"];
const VUE_EXTENSIONS: &[&str] = &["vue"];
const TOML_EXTENSIONS: &[&str] = &["toml"];
const JSON_EXTENSIONS: &[&str] = &["json"];
const CSS_EXTENSIONS: &[&str] = &["css"];
const YAML_EXTENSIONS: &[&str] = &["yml", "yaml"];
const DOCKERFILE_EXTENSIONS: &[&str] = &["dockerfile"];
const SQL_EXTENSIONS: &[&str] = &["sql"];
const MARKDOWN_EXTENSIONS: &[&str] = &["md", "mdx"];
const HTML_EXTENSIONS: &[&str] = &["html", "htm"];

/// A discovered file tagged with its detected language.
#[derive(Debug)]
pub struct SourceFile {
    pub path: PathBuf,
    pub language: Language,
}

/// The detected source language. TS and Tsx are kept distinct so the engine
/// can pick the correct tree-sitter grammar — TSX requires `LANGUAGE_TSX`,
/// otherwise JSX syntax produces ERROR nodes and bogus diagnostics.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    /// Plain `.ts` / `.mts` / `.cts`.
    TypeScript,
    /// `.tsx` / `.jsx` — needs the JSX-aware grammar.
    Tsx,
    /// Plain JavaScript `.js` / `.mjs` / `.cjs`.
    /// The TypeScript grammar handles it, being a strict superset.
    JavaScript,
    /// Rust source `.rs`.
    Rust,
    /// Vue Single-File Component `.vue` — parsed with the bundled
    /// `tree-sitter-vue-updated` grammar, which exposes the template's
    /// elements and directives. The `<script>` body is one opaque token,
    /// so rules reading script code extract and re-parse the block.
    Vue,
    /// TOML configuration file `.toml` — text-based rules only, parsed
    /// on demand by individual rules via the `toml` crate.
    Toml,
    /// JSON data file `.json` — text-based rules only, parsed on demand
    /// by individual rules via the `serde_json` crate. Used for i18n
    /// translation files, config files, etc.
    Json,
    /// CSS stylesheet `.css` — text-based rules only.
    Css,
    /// YAML file `.yml` / `.yaml` — text-based rules only. Used for
    /// Kubernetes manifests, docker-compose, GitHub Actions workflows.
    Yaml,
    /// Dockerfile — text-based rules only. Matched by extension
    /// `.dockerfile` or by filename starting with `Dockerfile`.
    Dockerfile,
    /// SQL file `.sql` — text-based rules only.
    Sql,
    /// Markdown / MDX documentation `.md` / `.mdx`. Indexed only for the ESM
    /// `import` statements at the top of the file (an MDX toolchain processes
    /// these at build time), so a component consumed exclusively from a
    /// docs page is recorded as a real cross-file usage. No tree-sitter grammar
    /// is bundled; no lint rule targets it.
    Markdown,
    /// HTML document `.html` / `.htm`. Indexed only for the local
    /// `<script src="…">` bundler entries it declares (Parcel/Vite/plain-ESM load
    /// the app from an HTML file), so the entry module a `<script>` points at —
    /// and everything it transitively imports — is recorded as reachable. No
    /// tree-sitter grammar is bundled; no lint rule targets it.
    Html,
    /// nginx config: `nginx.conf`, `*.nginx`, `*.conf[.template]` under `nginx/`.
    /// Detected by the scan only; text-based rules only.
    Nginx,
}

impl Language {
    /// Short suffix used as the language qualifier in per-language config
    /// keys, e.g. `[rules."id-length.ts"]`. Matches the canonical file
    /// extension for the language.
    pub fn config_suffix(self) -> &'static str {
        match self {
            Language::TypeScript => "ts",
            Language::Tsx => "tsx",
            Language::JavaScript => "js",
            Language::Rust => "rs",
            Language::Vue => "vue",
            Language::Toml => "toml",
            Language::Json => "json",
            Language::Css => "css",
            Language::Yaml => "yaml",
            Language::Dockerfile => "dockerfile",
            Language::Sql => "sql",
            Language::Markdown => "md",
            Language::Html => "html",
            Language::Nginx => "nginx",
        }
    }

    /// True for a language indexed only for the cross-file imports it declares
    /// and dispatched to no lint engine (Markdown / HTML). A file in such
    /// a language is never visited by a rule, so it must never be chosen as a
    /// once-per-project anchor: a cross-file rule keyed to that anchor would find
    /// no dispatched file matching it and silently emit nothing.
    pub fn is_import_index_only(self) -> bool {
        matches!(self, Language::Markdown | Language::Html)
    }

    /// True when a cross-file analysis judges files of this language.
    /// Such a verdict reads the rest of the file's package.
    /// A language added later counts until shown otherwise.
    pub fn is_judged_across_files(self) -> bool {
        !matches!(
            self,
            Language::Toml
                | Language::Json
                | Language::Sql
                | Language::Markdown
                | Language::Html
                | Language::Nginx
        )
    }

    /// True if the language is a TypeScript/JavaScript variant — used by the
    /// orchestrator to dispatch to oxlint.
    pub fn is_typescript_family(self) -> bool {
        matches!(
            self,
            Language::TypeScript | Language::Tsx | Language::JavaScript
        )
    }

    /// Detect the language from a file path's extension. Returns `None`
    /// for extensions comply doesn't recognize. Used by the LSP server,
    /// which receives URIs from the editor and needs to decide whether
    /// the buffer is in scope before running the lint pass.
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        if config_files::is_declaration(path) {
            return None;
        }
        // Files with no extension (e.g. `Dockerfile`, `Dockerfile.prod`) must be
        // checked by name BEFORE the extension-based early-return below.
        if name == "Dockerfile" || name.starts_with("Dockerfile.") {
            return Some(Language::Dockerfile);
        }
        // An extension counts whatever its case.
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        let ext = ext.as_str();
        if TS_EXTENSIONS.contains(&ext) {
            Some(Language::TypeScript)
        } else if TSX_EXTENSIONS.contains(&ext) {
            Some(Language::Tsx)
        } else if JS_EXTENSIONS.contains(&ext) {
            Some(Language::JavaScript)
        } else if RUST_EXTENSIONS.contains(&ext) {
            Some(Language::Rust)
        } else if VUE_EXTENSIONS.contains(&ext) {
            Some(Language::Vue)
        } else if TOML_EXTENSIONS.contains(&ext) {
            Some(Language::Toml)
        } else if JSON_EXTENSIONS.contains(&ext) {
            Some(Language::Json)
        } else if CSS_EXTENSIONS.contains(&ext) {
            Some(Language::Css)
        } else if YAML_EXTENSIONS.contains(&ext) {
            Some(Language::Yaml)
        } else if SQL_EXTENSIONS.contains(&ext) {
            Some(Language::Sql)
        } else if MARKDOWN_EXTENSIONS.contains(&ext) {
            Some(Language::Markdown)
        } else if HTML_EXTENSIONS.contains(&ext) {
            Some(Language::Html)
        } else if DOCKERFILE_EXTENSIONS.contains(&ext)
            || path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "Dockerfile" || n.starts_with("Dockerfile."))
        {
            Some(Language::Dockerfile)
        } else {
            None
        }
    }
}

/// True when `path` holds JavaScript source rather than TypeScript. Rules use
/// it when a construct means different things in the two languages, since
/// [`Language`] alone cannot tell `.jsx` from `.tsx`.
pub fn is_javascript_source(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    let ext = ext.as_str();
    // `.jsx` is JavaScript too; `TSX_EXTENSIONS` claims it only so the parser
    // picks the JSX-aware grammar.
    JS_EXTENSIONS.contains(&ext) || ext == "jsx"
}

/// The directory the run's path scan judges.
/// The first scan of the run sets it.
static SCAN_ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// `start` and its ancestors, up to its repository's root.
/// A config above that root is not the repo's.
/// Outside any repository, up to the current directory.
/// A scan above it climbs up to the scanned directory.
pub(crate) fn ancestors_in_repo(start: &Path) -> impl Iterator<Item = &Path> {
    ancestors_up_to(start, |ancestors| {
        repo_root_among(ancestors).or_else(|| {
            let cwd = current_dir_among(ancestors)?;
            Some(cwd).max(scan_root_among(ancestors))
        })
    })
}

/// `start` and its ancestors, up to its superproject's root.
/// Outside any repository, up to the scanned directory.
/// A start outside it stops at the current directory.
pub(crate) fn ancestors_in_scan(start: &Path) -> impl Iterator<Item = &Path> {
    ancestors_up_to(start, |ancestors| {
        superproject_root_among(ancestors)
            .or_else(|| scan_root_among(ancestors))
            .or_else(|| current_dir_among(ancestors))
    })
}

/// `start` and its ancestors, up to the one `root_among` picks.
/// Without one, every ancestor.
fn ancestors_up_to(
    start: &Path,
    root_among: impl Fn(&[&Path]) -> Option<usize>,
) -> impl Iterator<Item = &Path> {
    let ancestors: Vec<&Path> = start.ancestors().collect();
    let kept = root_among(&ancestors).map_or(ancestors.len(), |at| at.saturating_add(1));
    ancestors.into_iter().take(kept)
}

/// Where `ancestors` reach their repository's root, if they do.
fn repo_root_among(ancestors: &[&Path]) -> Option<usize> {
    ancestors.iter().position(|dir| cuts_search(dir))
}

/// Whether a config search stops at `dir`, a repository root.
fn cuts_search(dir: &Path) -> bool {
    dir.join(".git").exists() && is_repo_root(dir)
}

/// Makes `dir` a git repository, for tests.
#[cfg(test)]
pub(crate) fn git_init(dir: &Path) {
    std::fs::create_dir_all(dir).expect("a test directory");
    let status = test_git().args(["init", "-q"]).arg(dir).status();
    assert!(status.is_ok_and(|status| status.success()), "git init");
}

/// Git for tests, without the `GIT_*` variables a hook sets.
/// Under a hook, a test stays in its own repository.
#[cfg(test)]
pub(crate) fn test_git() -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// The git comply runs.
/// It reads the index a hook names.
#[cfg(not(test))]
pub(crate) fn git_command() -> Command {
    Command::new("git")
}

/// The git comply runs, under a unit test.
/// It keeps to the test's own repository.
#[cfg(test)]
pub(crate) fn git_command() -> Command {
    test_git()
}

/// The first git failure a root check met.
/// The run then refuses: its searches may stop elsewhere.
static ROOT_CHECK_FAILURE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Refuses a run whose root check could not run git.
pub(crate) fn refuse_root_check_failure() -> Result<()> {
    let Some(why) = ROOT_CHECK_FAILURE.get() else {
        return Ok(());
    };
    let what = format!(
        "comply could not ask git where a repository starts: {}",
        crate::output::one_line(why)
    );
    Err(crate::toolchain::ToolchainError::Unusable { what }.into())
}

/// Whether git opens `dir` as a working tree root.
/// An empty or forged `.git` then cuts no search.
fn is_repo_root(dir: &Path) -> bool {
    static ROOTS: std::sync::Mutex<Option<FxHashMap<PathBuf, bool>>> = std::sync::Mutex::new(None);
    let Ok(canonical) = dir.canonicalize() else {
        return false;
    };
    let roots = || {
        ROOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let known = roots()
        .as_ref()
        .and_then(|known| known.get(&canonical).copied());
    if let Some(is_root) = known {
        return is_root;
    }
    let mut cmd = crate::index_view::git_in(&canonical);
    cmd.args(["rev-parse", "--show-toplevel"]);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(name);
    }
    let top = match run_git(&mut cmd, "git rev-parse --show-toplevel") {
        Ok(output) => output
            .status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end())),
        Err(error) => {
            ROOT_CHECK_FAILURE.get_or_init(|| format!("{error:#}"));
            None
        }
    };
    let is_root = top.and_then(|top| top.canonicalize().ok()) == Some(canonical.clone());
    let mut known = roots();
    known
        .get_or_insert_with(FxHashMap::default)
        .insert(canonical, is_root);
    is_root
}

/// Where `ancestors` reach their superproject's root, if they do.
/// A submodule's root gives way to its superproject's.
/// Any other repository is its own superproject.
fn superproject_root_among(ancestors: &[&Path]) -> Option<usize> {
    let at = repo_root_among(ancestors)?;
    let superproject = ancestors.get(at).and_then(|root| superproject_of(root));
    let found = superproject.and_then(|superproject| {
        ancestors
            .iter()
            .position(|dir| dir.canonicalize().is_ok_and(|dir| dir == superproject))
    });
    Some(found.unwrap_or(at))
}

/// Read cap for a `.git` link file, one line long.
const GIT_LINK_CAP: u64 = 4096;

/// The superproject whose `.git/modules` hold `root`'s repository.
/// A linked worktree's link names `.git/worktrees` instead.
fn superproject_of(root: &Path) -> Option<PathBuf> {
    let mut link = String::new();
    std::fs::File::open(root.join(".git"))
        .ok()?
        .take(GIT_LINK_CAP)
        .read_to_string(&mut link)
        .ok()?;
    let gitdir = root.join(link.strip_prefix("gitdir:")?.trim());
    let gitdir = gitdir.canonicalize().ok()?;
    let modules = gitdir
        .ancestors()
        .find(|dir| dir.ends_with(".git/modules"))?;
    modules.parent()?.parent().map(Path::to_path_buf)
}

/// Where `ancestors` reach the scanned directory, if they do.
fn scan_root_among(ancestors: &[&Path]) -> Option<usize> {
    let root = SCAN_ROOT.get()?.as_deref()?;
    ancestors
        .iter()
        .position(|dir| dir.canonicalize().is_ok_and(|dir| dir == root))
}

/// The directory a path scan of `path` judges.
fn scanned_dir(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    let dir = if path.is_dir() {
        path.as_path()
    } else {
        path.parent()?
    };
    dir.canonicalize().ok()
}

/// Where `ancestors` reach the current directory, if they do.
/// A start elsewhere keeps every ancestor.
fn current_dir_among(ancestors: &[&Path]) -> Option<usize> {
    let cwd = std::env::current_dir().ok()?;
    ancestors
        .iter()
        .position(|dir| dir.canonicalize().is_ok_and(|dir| dir == cwd))
}

/// `mode` with each revision it names resolved to its commit.
/// Every git call then reads that one commit.
pub(crate) fn resolve_revisions(mode: ScanMode) -> Result<ScanMode> {
    Ok(match mode {
        ScanMode::Commit(rev) => ScanMode::Commit(commit_of(&rev)?),
        ScanMode::Range(from, to) => ScanMode::Range(commit_of(&from)?, commit_of(&to)?),
        unnamed => unnamed,
    })
}

/// The full sha of the commit `rev` names.
/// A leading dash is refused: git would read an option.
/// A tree, a blob or an unknown name is refused.
fn commit_of(rev: &str) -> Result<String> {
    if rev.starts_with('-') {
        let what = format!(
            "{} starts with a dash, as no branch or tag name does, so comply judged nothing. \
             Name the commit by its sha",
            crate::output::one_line(rev)
        );
        return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
    }
    let mut cmd = crate::index_view::git_in(Path::new("."));
    cmd.args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{rev}^{{commit}}"));
    let output = run_git(&mut cmd, "git rev-parse --verify")?;
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || sha.is_empty() {
        let what = format!(
            "{} names no commit in this repository, so comply judged nothing",
            crate::output::one_line(rev)
        );
        return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
    }
    Ok(sha)
}

/// Discover files to lint based on the resolved scan mode.
/// A git scope also returns what differs from its revision.
#[must_use = "discovered files must be linted or the scan was wasted"]
pub fn discover(mode: &ScanMode) -> Result<(Vec<SourceFile>, Option<Divergence>)> {
    if let ScanMode::All(path) = mode {
        SCAN_ROOT.get_or_init(|| scanned_dir(path));
        return Ok((walk(path, None)?, None));
    }
    let files = parse_git_output(&changed_output(mode)?)?;
    let top = git_toplevel(Path::new("."))?;
    let base = working_directory()?;
    // git lists paths from the repository root.
    // comply names them from the working directory.
    let files = from_working_directory(files, &top, &base)?;
    // comply reads the configs of an ignored file too.
    let listed: Vec<PathBuf> = files
        .iter()
        .map(|file| absolute(&base, &file.path))
        .collect();
    let mut divergence = Divergence::of(mode, &top, &listed)?;
    // From here on, a staged run reads the index.
    if let Some(divergence) = divergence.as_mut()
        && matches!(mode, ScanMode::Staged)
    {
        let policy = divergence.read_index(&listed)?;
        policy.refuse(&listed)?;
    }
    let files = drop_complyignored(files, &base, &top);
    let files = drop_eslint_ignored(files, &base);
    if let Some(divergence) = &divergence {
        divergence.refuse_nested()?;
        divergence.refuse_stale(&base, &files)?;
        divergence.refuse_decisive(&listed)?;
    }
    Ok((files, divergence))
}

/// `files`, listed from `top`, named from the directory `cwd`.
fn from_working_directory(
    files: Vec<SourceFile>,
    top: &Path,
    cwd: &Path,
) -> Result<Vec<SourceFile>> {
    let real_top = top
        .canonicalize()
        .with_context(|| format!("comply cannot resolve {}", top.display()))?;
    let real_cwd = cwd
        .canonicalize()
        .context("comply cannot resolve its working directory")?;
    let prefix = real_cwd.strip_prefix(&real_top).unwrap_or(Path::new(""));
    Ok(files
        .into_iter()
        .map(|file| SourceFile {
            path: relative_to(&file.path, prefix),
            language: file.language,
        })
        .collect())
}

/// `path`, from the repository root, named from the directory `prefix`.
fn relative_to(path: &Path, prefix: &Path) -> PathBuf {
    let shared = path
        .components()
        .zip(prefix.components())
        .take_while(|(part, lead)| part == lead)
        .count();
    // Past the shared lead, each prefix part climbs out once.
    let ups = prefix
        .components()
        .skip(shared)
        .map(|_| Component::ParentDir);
    ups.chain(path.components().skip(shared)).collect()
}

/// The files a path scan of `path` finds.
/// No file it reads may diverge, configs included.
pub fn walk(path: &Path, divergence: Option<&Divergence>) -> Result<Vec<SourceFile>> {
    let (files, entered) = walk_directory(path)?;
    // The walk reads each `.complyignore` at and below `path`.
    // A subdirectory scan also obeys those above.
    // They stop at the repository root.
    // Outside a repository, none apply.
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let Ok(top) = git_toplevel(dir) else {
        return Ok(files);
    };
    let files = drop_complyignored(files, &working_directory()?, &top);
    // A git-scoped run walks here to index files.
    // What it reads must match the judged revision.
    // A staged run reads comply's own files from the index.
    let is_staged = divergence.is_some_and(|divergence| divergence.is_staged);
    let read = files
        .iter()
        .filter(|file| !is_staged || is_read_by_tool(file.language))
        .map(|file| file.path.as_path());
    refuse_divergent(divergence, read, "reads them for its cross-file rules")?;
    refuse_divergent_configs(divergence, &entered)?;
    Ok(files)
}

/// What differs on disk from the revision comply judges.
/// The linters comply runs read the disk.
/// So no file they read may differ.
pub struct Divergence {
    /// The repository root, as git names it.
    top: PathBuf,
    /// The repository root, by its real path.
    real_top: PathBuf,
    /// Whether comply judges the index.
    is_staged: bool,
    /// The judged files, as absolute paths.
    listed: Vec<PathBuf>,
    /// The differing files, untracked ones included, as absolute paths.
    paths: FxHashSet<PathBuf>,
    /// The untracked files among them.
    untracked: FxHashSet<PathBuf>,
    /// The untracked files only local excludes hide.
    excluded: FxHashSet<PathBuf>,
    /// Files whose changes git hides from its diff.
    /// Paths are absolute.
    hidden: FxHashSet<PathBuf>,
    /// The entries of the judged revision.
    judged: Entries,
    /// The policy files tools read on disk.
    closure: crate::staged_policy::DiskClosure,
    /// The policy files the closure reached, as absolute paths.
    /// So does a missing cargo include the revision holds.
    members: FxHashSet<PathBuf>,
    /// Untracked files tools read, from the repository root.
    /// The config says which ones a tool generates.
    unindexed: Vec<PathBuf>,
    /// The tracked files hashed at the start, as absolute paths.
    checked: Vec<PathBuf>,
    /// The index files of a staged run, with their digests.
    index_digests: Vec<(PathBuf, Option<[u8; 32]>)>,
    /// The judged revision: the index, or a commit.
    against: String,
    /// How to make the disk match it.
    remedy: String,
}

/// The most differing files comply sorts through.
const DIVERGENT_PATHS: usize = 100_000;

/// The policy files `closure` reached, as absolute paths under `top`.
/// So does a missing cargo include `judged` holds.
fn reached_members(
    top: &Path,
    closure: &crate::staged_policy::DiskClosure,
    judged: &Entries,
) -> FxHashSet<PathBuf> {
    let inside = closure.inside_paths().into_iter();
    let missing = closure.missing().filter(|path| judged.contains_key(*path));
    let all = inside.chain(missing.cloned());
    all.map(|path| top.join(path)).collect()
}

impl Divergence {
    /// What differs on disk from the revision `mode` judges.
    /// `listed` holds the judged files, as absolute paths.
    /// `None` when comply judges the disk itself.
    fn of(mode: &ScanMode, top: &Path, listed: &[PathBuf]) -> Result<Option<Self>> {
        let rev = match mode {
            ScanMode::All(_) | ScanMode::WorkingTree => return Ok(None),
            ScanMode::Staged => None,
            ScanMode::LastCommit => Some("HEAD"),
            ScanMode::Commit(sha) => Some(sha.as_str()),
            ScanMode::Range(_, to) => Some(to.as_str()),
        };
        let (against, remedy) = match rev {
            None => (
                "the index".to_owned(),
                "Stage them whole, or set the rest aside with \
                 `git stash push --keep-index --include-untracked`"
                    .to_owned(),
            ),
            Some(rev) => (
                rev.to_owned(),
                format!(
                    "Check out {rev} first, or set the changes aside with \
                     `git stash push --include-untracked`"
                ),
            ),
        };
        let mut changed = crate::index_view::git_in(top);
        changed.args([
            "diff",
            "-z",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=all",
            "--no-relative",
        ]);
        changed.args(rev);
        let mut others = crate::index_view::git_in(top);
        others.args(["ls-files", "-z", "--others", "--exclude-standard"]);
        let untracked: FxHashSet<PathBuf> =
            git_paths(top, &git_stdout(others, "git ls-files --others")?).collect();
        let mut paths: FxHashSet<PathBuf> =
            git_paths(top, &git_stdout(changed, "git diff")?).collect();
        paths.extend(untracked.iter().cloned());
        let entries = crate::index_view::entries(top)?;
        let filtered = crate::index_view::filtered(top, &entries)?;
        let masked = entries
            .iter()
            .filter(|(_, entry)| entry.is_masked())
            .map(|(path, _)| path.clone());
        let hidden: FxHashSet<PathBuf> =
            masked.chain(filtered).map(|path| top.join(path)).collect();
        paths.extend(hidden.iter().cloned());
        let dirs = dirs_above(listed);
        let judged = match rev {
            None => entries,
            Some(rev) => crate::index_view::tree(top, rev)?,
        };
        let index_digests = match rev {
            None => index_digests(top)?,
            Some(_) => Vec::new(),
        };
        let closure = crate::staged_policy::on_disk(top, &dirs)?;
        let members = reached_members(top, &closure, &judged);
        let mut divergence = Self {
            top: top.to_path_buf(),
            real_top: top.canonicalize().unwrap_or_else(|_| top.to_path_buf()),
            is_staged: rev.is_none(),
            listed: listed.to_vec(),
            paths,
            untracked,
            excluded: FxHashSet::default(),
            hidden,
            judged,
            closure,
            members,
            unindexed: Vec::new(),
            checked: Vec::new(),
            index_digests,
            against,
            remedy,
        };
        divergence.check_disk(listed, &dirs)?;
        if divergence.paths.len() > DIVERGENT_PATHS {
            let what = format!(
                "more than {DIVERGENT_PATHS} files differ from {}, so comply cannot \
                 tell which of them it reads. {}",
                divergence.against, divergence.remedy
            );
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        }
        Ok(Some(divergence))
    }

    /// The path of `path` from the repository root.
    /// A real path counts too.
    fn inside<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.top)
            .or_else(|_| path.strip_prefix(&self.real_top))
            .ok()
    }

    /// Checks the files the run reads against the judged revision.
    /// git hashes each tracked one as it would stage it.
    /// Untracked ones a tool reads wait for the config.
    fn check_disk(&mut self, listed: &[PathBuf], dirs: &FxHashSet<PathBuf>) -> Result<()> {
        let locale_dirs = locale_dirs(listed);
        let tracked = self.judged.keys().map(|path| self.top.join(path));
        let on_disk = dirs
            .iter()
            .filter(|dir| dir.starts_with(&self.top))
            .flat_map(|dir| read_dir_paths(dir).chain(read_dir_paths(&dir.join(".cargo"))))
            .filter(|path| path.symlink_metadata().is_ok_and(|meta| !meta.is_dir()));
        let decisive: Vec<PathBuf> = tracked
            .chain(on_disk)
            .filter(|path| is_config_in(path, dirs) || is_beside_listed(&locale_dirs, path))
            .collect();
        let members = &self.members;
        let mut read: Vec<PathBuf> = listed
            .iter()
            .cloned()
            .chain(decisive)
            .chain(members.iter().cloned())
            .collect();
        read.sort_unstable();
        read.dedup();
        let (tracked, untracked): (Vec<PathBuf>, Vec<PathBuf>) =
            read.into_iter().partition(|path| {
                self.inside(path)
                    .is_some_and(|inside| self.judged.contains_key(inside))
            });
        let mut unlisted = Vec::new();
        for path in &untracked {
            if members.contains(path) {
                self.paths.remove(path);
                // git lists each untracked file no exclude hides.
                if !self.untracked.remove(path) {
                    unlisted.push(path.clone());
                }
                self.unindexed
                    .extend(self.inside(path).map(Path::to_path_buf));
            }
        }
        self.excluded.extend(self.unignored(&unlisted)?);
        let loose: Vec<PathBuf> = untracked
            .into_iter()
            .filter(|path| !members.contains(path) && !self.paths.contains(path))
            .collect();
        // git listed none of them, so an exclude hides each.
        for path in self.unignored(&loose)? {
            self.paths.insert(path.clone());
            self.untracked.insert(path.clone());
            self.excluded.insert(path);
        }
        let fresh: Vec<PathBuf> = tracked
            .iter()
            .filter(|path| !self.paths.contains(*path))
            .cloned()
            .collect();
        let differing = self.differing(&fresh)?;
        self.paths.extend(differing.iter().cloned());
        self.hidden.extend(differing);
        self.checked = fresh;
        Ok(())
    }

    /// The untracked files of `paths` no tracked `.gitignore` ignores.
    /// Local and global excludes never count: no commit holds them.
    fn unignored(&self, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let mut dirs: FxHashSet<PathBuf> = FxHashSet::default();
        for path in paths {
            let inside = self.inside(path).unwrap_or(path);
            dirs.extend(inside.ancestors().skip(1).map(Path::to_path_buf));
        }
        let files: FxHashMap<PathBuf, String> = dirs
            .into_iter()
            .filter_map(|dir| {
                let entry = self.judged.get(&dir.join(".gitignore"))?;
                entry.is_regular().then(|| (dir, entry.oid().to_owned()))
            })
            .collect();
        let oids: FxHashSet<String> = files.values().cloned().collect();
        let blobs = crate::index_view::Loader::new(&self.top).load(&oids)?;
        let matchers: FxHashMap<PathBuf, Gitignore> = files
            .into_iter()
            .filter_map(|(dir, oid)| {
                let mut builder = GitignoreBuilder::new(self.top.join(&dir));
                let bytes = blobs.get(&oid)?;
                crate::index_view::add_ignore_text(&mut builder, None, bytes).ok()?;
                Some((dir, builder.build().ok()?))
            })
            .collect();
        let is_ignored = |path: &Path| {
            let inside = self.inside(path).unwrap_or(path);
            let full = self.top.join(inside);
            inside.ancestors().skip(1).find_map(|dir| {
                let decision = matchers.get(dir)?.matched_path_or_any_parents(&full, false);
                (!decision.is_none()).then(|| decision.is_ignore())
            })
        };
        Ok(paths
            .iter()
            .filter(|path| !is_ignored(path).unwrap_or(false))
            .cloned()
            .collect())
    }

    /// The tracked files of `read` whose disk copy differs.
    /// A file the judged revision lacks counts as differing.
    fn differing(&self, read: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let mut differing = Vec::new();
        let mut hashed: Vec<(&PathBuf, &str)> = Vec::new();
        let mut linked: Vec<(&PathBuf, &str)> = Vec::new();
        for path in read {
            let Some(entry) = self.inside(path).and_then(|inside| self.judged.get(inside)) else {
                differing.push(path.clone());
                continue;
            };
            let meta = path.symlink_metadata();
            let is_file = meta.as_ref().is_ok_and(std::fs::Metadata::is_file);
            let is_link = meta.as_ref().is_ok_and(std::fs::Metadata::is_symlink);
            if entry.is_regular() && is_file {
                hashed.push((path, entry.oid()));
            } else if entry.is_link() && is_link {
                linked.push((path, entry.oid()));
            } else if !entry.is_gitlink() {
                differing.push(path.clone());
            }
        }
        differing.extend(self.differing_files(&hashed)?);
        differing.extend(self.differing_links(&linked)?);
        Ok(differing)
    }

    /// The regular files of `hashed` whose disk copy hashes otherwise.
    fn differing_files(&self, hashed: &[(&PathBuf, &str)]) -> Result<Vec<PathBuf>> {
        let mut input = Vec::new();
        let mut asked = Vec::new();
        for (path, oid) in hashed {
            let inside = self.inside(path).unwrap_or(path);
            // `--stdin-paths` reads one path per line, quoted as C.
            input.extend(c_quoted(inside.as_os_str().as_encoded_bytes()));
            input.push(b'\n');
            asked.push((*path, *oid));
        }
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let label = "git hash-object --stdin-paths";
        let mut cmd = crate::index_view::git_in(&self.top);
        cmd.args(["hash-object", "--stdin-paths"]);
        let timeout = crate::runner_helpers::GIT_TIMEOUT;
        let cap = crate::runner_helpers::OUTPUT_BYTES;
        let ran = crate::runner_helpers::run_capped(&mut cmd, Some(input), timeout, label, cap)?;
        let Some(output) = ran else {
            let what = format!("{label} ran past {}s", timeout.as_secs());
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        };
        if !output.status.success() {
            return Err(git_failure(label, &output).into());
        }
        let oids: Vec<&[u8]> = output
            .stdout
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .collect();
        if oids.len() != asked.len() {
            let what = format!(
                "{label} hashed {} of {} files, so comply cannot tell what differs",
                oids.len(),
                asked.len()
            );
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        }
        let changed = asked
            .iter()
            .zip(oids)
            .filter(|((_, oid), hashed)| oid.as_bytes() != *hashed)
            .map(|((path, _), _)| (*path).clone());
        Ok(changed.collect())
    }

    /// The links of `linked` whose target differs on disk.
    fn differing_links(&self, linked: &[(&PathBuf, &str)]) -> Result<Vec<PathBuf>> {
        let oids: FxHashSet<String> = linked.iter().map(|(_, oid)| (*oid).to_owned()).collect();
        let blobs = crate::index_view::Loader::new(&self.top).load(&oids)?;
        let differing = linked.iter().filter(|(path, oid)| {
            let target = std::fs::read_link(path).ok();
            let bytes = target.map(|target| target.into_os_string().into_encoded_bytes());
            bytes.as_deref() != blobs.get(*oid).map(Vec::as_slice)
        });
        Ok(differing.map(|(path, _)| (*path).clone()).collect())
    }

    /// Makes the staged index what comply reads.
    /// Returns the policy the commit changes.
    fn read_index(&mut self, listed: &[PathBuf]) -> Result<crate::staged_policy::StagedPolicy> {
        let entries = self.judged.clone();
        let (snapshot, policy) =
            crate::index_view::Snapshot::load(&self.top, entries, listed, &self.closure)?;
        crate::index_view::install(snapshot)?;
        Ok(policy)
    }

    /// Refuses judged files under a nested repository, no submodule.
    /// git commits them, but comply's searches would stop there.
    /// Only the index's submodules bound a staged run.
    fn refuse_nested(&self) -> Result<()> {
        if !self.is_staged {
            return Ok(());
        }
        let gaps: Vec<(PathBuf, String)> = self
            .listed
            .iter()
            .filter_map(|path| {
                let inside = self.inside(path)?;
                let nested = inside
                    .ancestors()
                    .skip(1)
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .find(|dir| cuts_search(&self.top.join(dir)))?;
                let is_submodule = self
                    .judged
                    .get(nested)
                    .is_some_and(crate::index_view::Entry::is_gitlink);
                let why = format!(
                    "it sits under {}, a repository the index holds as no submodule. \
                     Remove that `.git`, or add the repository as a submodule",
                    nested.join(".git").display()
                );
                (!is_submodule).then(|| (inside.to_path_buf(), why))
            })
            .collect();
        crate::toolchain::refuse_unanalyzed(&gaps)
    }

    /// Refuses each of `files` whose disk copy differs.
    /// A link counts by its target too.
    fn refuse_stale(&self, base: &Path, files: &[SourceFile]) -> Result<()> {
        let by_tool = format!(
            "their working-tree copy differs from {}, and the linters comply runs read \
             the working tree. {}",
            self.against, self.remedy
        );
        let by_comply = format!(
            "their working-tree copy differs from {}, so what you see is not what comply \
             judges. {}",
            self.against, self.remedy
        );
        let gaps: Vec<(PathBuf, String)> = files
            .iter()
            .filter_map(|file| {
                let path = absolute(base, &file.path);
                let target = path.canonicalize().ok();
                let is_hidden = self.hidden.contains(&path)
                    || target
                        .as_ref()
                        .is_some_and(|target| self.hidden.contains(target));
                if is_hidden {
                    let why =
                        format!("git hides how its working-tree copy differs: it is {HIDDEN_HOW}");
                    return Some((file.path.clone(), why));
                }
                let is_stale = self.paths.contains(&path)
                    || target
                        .as_ref()
                        .is_some_and(|target| self.paths.contains(target));
                let why = if is_read_by_tool(file.language) {
                    &by_tool
                } else {
                    &by_comply
                };
                is_stale.then(|| (file.path.clone(), why.clone()))
            })
            .collect();
        crate::toolchain::refuse_unanalyzed(&gaps)
    }

    /// Refuses differing files read to decide on `listed`.
    fn refuse_decisive(&self, listed: &[PathBuf]) -> Result<()> {
        let leaving = self.closure.leaving();
        if !leaving.is_empty() {
            let shown: Vec<&Path> = leaving.iter().map(Path::new).collect();
            let what = format!(
                "policy files a tool reads name files outside the repository, which comply \
                 cannot check:{}\nMove those files into the repository",
                crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES)
            );
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        }
        let named = self.closure.named_dirs();
        if !named.is_empty() {
            let shown: Vec<&Path> = named.iter().map(PathBuf::as_path).collect();
            let what = format!(
                "these directories bear the name of a file comply or a tool reads, so the \
                 file looks present but cannot be read:{}\nRename or remove them",
                crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES)
            );
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        }
        let dirs = dirs_above(listed);
        let locale_dirs = locale_dirs(listed);
        let members = &self.members;
        let is_read = |path: &Path| {
            let is_comply_read = is_config_in(path, &dirs) || is_beside_listed(&locale_dirs, path);
            is_comply_read || members.contains(path)
        };
        let read: Vec<&Path> = self
            .paths
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| is_read(path))
            .collect();
        let left = self.left_staged(&read)?;
        let (mut untracked, mut found): (Vec<&Path>, Vec<&Path>) = read
            .into_iter()
            .filter(|path| !left.contains(*path))
            .partition(|path| self.untracked.contains(*path));
        untracked.sort_unstable();
        if !untracked.is_empty() {
            let shown: Vec<&Path> = untracked
                .iter()
                .map(|path| self.inside(path).unwrap_or(path))
                .collect();
            let is_excluded = untracked.iter().any(|path| self.excluded.contains(*path));
            let note = if is_excluded { LOCAL_EXCLUDES } else { "" };
            let what = format!(
                "these file(s) differ from {}: git does not track them, and comply \
                 {TO_DECIDE}:{}\n{note}Commit them, delete them, or ignore them in a \
                 tracked .gitignore",
                self.against,
                crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES)
            );
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        }
        found.sort_unstable();
        self.refuse(&found, TO_DECIDE)
    }

    /// Refuses the untracked files tools read, outside `generated` directories.
    /// A generated file may extend the policy, never loosen it.
    fn refuse_unindexed(&self, generated: &[PathBuf]) -> Result<()> {
        let unindexed: FxHashSet<PathBuf> = self.unindexed.iter().cloned().collect();
        let generated: Vec<PathBuf> = generated
            .iter()
            .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.clone()))
            .collect();
        let gaps: Vec<(PathBuf, String)> = self
            .unindexed
            .iter()
            .filter_map(|inside| {
                let real = self.real_top.join(inside);
                let is_generated = generated.iter().any(|dir| real.starts_with(dir));
                if !is_generated {
                    let is_excluded = self.excluded.contains(&self.top.join(inside));
                    let note = if is_excluded { LOCAL_EXCLUDES } else { "" };
                    return Some((
                        inside.clone(),
                        untracked_remedy(&self.closure, inside, note),
                    ));
                }
                let why = self.closure.loosening(inside, &unindexed, &self.listed)?;
                Some((
                    inside.clone(),
                    format!("a tool reads it from a generated directory, but {why}"),
                ))
            })
            .collect();
        crate::toolchain::refuse_unanalyzed(&gaps)
    }

    /// Refuses the differing configs of `dirs`.
    fn refuse_configs_in(&self, dirs: &FxHashSet<PathBuf>) -> Result<()> {
        let mut found: Vec<&Path> = self
            .paths
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| is_config_in(path, dirs))
            .collect();
        let left = self.left_staged(&found)?;
        found.retain(|path| !left.contains(*path));
        found.sort_unstable();
        self.refuse(&found, TO_DECIDE)
    }

    /// The configs of `found` only comply reads, left staged apart.
    /// `git commit --only` judges HEAD plus the named paths.
    /// The repository's index keeps the rest, like the disk.
    fn left_staged(&self, found: &[&Path]) -> Result<FxHashSet<PathBuf>> {
        let is_temporary = self.index_digests.len() > 1;
        let members = &self.members;
        let own: Vec<PathBuf> = found
            .iter()
            .filter(|path| is_read_by_comply_only(path) && !members.contains(**path))
            .map(|path| path.to_path_buf())
            .collect();
        if !is_temporary || own.is_empty() {
            return Ok(FxHashSet::default());
        }
        let entries = crate::index_view::own_entries(&self.top)?;
        let hashed: Vec<(&PathBuf, &str)> = own
            .iter()
            .filter_map(|path| {
                let entry = self.inside(path).and_then(|inside| entries.get(inside))?;
                let is_file = path.symlink_metadata().is_ok_and(|meta| meta.is_file());
                (entry.is_regular() && is_file).then_some((path, entry.oid()))
            })
            .collect();
        let differing: FxHashSet<PathBuf> = self.differing_files(&hashed)?.into_iter().collect();
        // Safe: the judged tree carries HEAD's committed config.
        Ok(hashed
            .into_iter()
            .map(|(path, _)| path.clone())
            .filter(|path| !differing.contains(path))
            .collect())
    }

    /// Refuses `read`, differing files comply read as `how` says.
    fn refuse(&self, read: &[&Path], how: &str) -> Result<()> {
        if read.is_empty() {
            return Ok(());
        }
        let shown: Vec<&Path> = read
            .iter()
            .map(|path| self.inside(path).unwrap_or(path))
            .collect();
        let is_hidden = read.iter().any(|path| self.hidden.contains(*path));
        let hides = if is_hidden {
            format!(" git hides how some of them differ: they are {HIDDEN_HOW}")
        } else {
            String::new()
        };
        let what = format!(
            "these file(s) differ from {}, and comply {how}:{}\n{}{hides}",
            self.against,
            crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES),
            self.remedy
        );
        Err(crate::toolchain::ToolchainError::Unusable { what }.into())
    }
}

/// Why the untracked `inside` is refused, and its remedy.
/// `note` comes first. Only a tsconfig may be generated.
fn untracked_remedy(
    closure: &crate::staged_policy::DiskClosure,
    inside: &Path,
    note: &str,
) -> String {
    if closure.is_tsconfig(inside) {
        format!(
            "{UNTRACKED_TOOL_READ}. {note}Commit it alone, delete it, or list its directory \
             under `generated` in comply.toml if a tool writes it"
        )
    } else {
        format!("{UNTRACKED_TOOL_READ}. {note}Commit it alone, or delete it")
    }
}

/// Why an untracked file a tool reads is refused.
const UNTRACKED_TOOL_READ: &str = "a tool reads it, but git does not track it";

/// How git hides a change, and the remedy.
const HIDDEN_HOW: &str = "marked assume-unchanged or skip-worktree, rewritten by a filter, \
     a working-tree-encoding or ident attribute, or staged from other bytes than the disk \
     holds. Clear the mark with `git update-index --no-assume-unchanged --no-skip-worktree`, \
     drop the attribute, then stage the file again";

/// Whether an external linter reads files of `language`.
fn is_read_by_tool(language: Language) -> bool {
    language == Language::Rust || language.is_typescript_family()
}

/// The entry paths of `dir`; none if it is unreadable.
pub(crate) fn read_dir_paths(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|child| child.path())
}

/// The index files a staged commit reads, with their digests.
/// The inherited `GIT_INDEX_FILE` comes first, then the repository's own.
fn index_digests(top: &Path) -> Result<Vec<(PathBuf, Option<[u8; 32]>)>> {
    let mut found: Vec<(PathBuf, Option<[u8; 32]>)> = Vec::new();
    for is_inherited in [true, false] {
        let mut cmd = crate::index_view::git_in(top);
        cmd.args(["rev-parse", "--git-path", "index"]);
        if !is_inherited {
            cmd.env_remove("GIT_INDEX_FILE");
        }
        let label = "git rev-parse --git-path index";
        let stdout = crate::index_view::stdout_of(cmd, label)?;
        let printed = stdout.strip_suffix(b"\n").unwrap_or(&stdout);
        let Some(printed) = crate::index_view::path_of(printed) else {
            let what = format!("{label} printed a path comply cannot read");
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        };
        let path = top.join(printed);
        if found.iter().all(|(known, _)| *known != path) {
            let digest = digest_of(&path)?;
            found.push((path, digest));
        }
    }
    Ok(found)
}

/// The sha256 of the file at `path`, read in chunks.
/// `None` when no file is there.
fn digest_of(path: &Path) -> Result<Option<[u8; 32]>> {
    use sha2::Digest;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("comply cannot read {}", path.display()));
        }
    };
    let mut hasher = sha2::Sha256::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut chunk)
            .with_context(|| format!("comply cannot read {}", path.display()))?;
        let Some(bytes) = chunk.get(..read).filter(|bytes| !bytes.is_empty()) else {
            break;
        };
        hasher.update(bytes);
    }
    Ok(Some(hasher.finalize().into()))
}

/// Refuses what `Divergence::refuse_unindexed` refuses.
/// `generated` holds absolute directories, from comply.toml.
/// `None`, for a run judging the disk, refuses nothing.
pub fn refuse_unindexed(divergence: Option<&Divergence>, generated: &[PathBuf]) -> Result<()> {
    match divergence {
        Some(divergence) => divergence.refuse_unindexed(generated),
        None => Ok(()),
    }
}

/// Refuses compiled sources that differ from the judged revision.
/// Then refuses a run that changed what it judged.
/// A build script may write the disk or the index.
pub fn recheck<'a>(
    divergence: Option<&Divergence>,
    compiled: impl IntoIterator<Item = &'a Path>,
) -> Result<()> {
    let Some(divergence) = divergence else {
        return Ok(());
    };
    let mut sources: Vec<PathBuf> = compiled
        .into_iter()
        .filter(|path| divergence.inside(path).is_some())
        .map(Path::to_path_buf)
        .collect();
    sources.sort_unstable();
    sources.dedup();
    let (tracked, untracked): (Vec<PathBuf>, Vec<PathBuf>) =
        sources.into_iter().partition(|path| {
            divergence
                .inside(path)
                .is_some_and(|inside| divergence.judged.contains_key(inside))
        });
    let mut stale = divergence.differing(&tracked)?;
    stale.extend(divergence.unignored(&untracked)?);
    stale.sort_unstable();
    let stale: Vec<&Path> = stale.iter().map(PathBuf::as_path).collect();
    divergence.refuse(&stale, "had cargo compile them")?;
    let mut changed = divergence.differing(&divergence.checked)?;
    for (path, digest) in &divergence.index_digests {
        if digest_of(path)? != *digest {
            changed.push(path.clone());
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    changed.sort_unstable();
    let shown: Vec<&Path> = changed
        .iter()
        .map(|path| divergence.inside(path).unwrap_or(path))
        .collect();
    let what = format!(
        "these file(s) changed while comply ran, after it read them:{}\nCode the run \
         executed, such as a build script, may have written them. Check what wrote them, \
         then run comply again",
        crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES)
    );
    Err(crate::toolchain::ToolchainError::Unusable { what }.into())
}

/// The absolute paths of `-z` git output, listed from `top`.
/// A name need not be UTF-8.
fn git_paths<'a>(top: &'a Path, stdout: &'a [u8]) -> impl Iterator<Item = PathBuf> + 'a {
    stdout
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(crate::index_view::path_of)
        .map(|path| top.join(path))
}

/// The path `bytes` in double quotes, escaped as git unquotes.
/// A control byte becomes three octal digits.
fn c_quoted(bytes: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'"'];
    for &byte in bytes {
        match byte {
            b'"' | b'\\' => quoted.extend([b'\\', byte]),
            0..=0x1f | 0x7f => quoted.extend(format!("\\{byte:03o}").bytes()),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    quoted
}

/// The directories of `listed` and their ancestors.
/// They stop at the repository root.
pub(crate) fn dirs_above(listed: &[PathBuf]) -> FxHashSet<PathBuf> {
    let mut dirs: FxHashSet<PathBuf> = FxHashSet::default();
    for dir in listed.iter().filter_map(|path| path.parent()) {
        for up in ancestors_in_repo(dir) {
            // A known directory brought its ancestors already.
            if !dirs.insert(up.to_path_buf()) {
                break;
            }
        }
    }
    dirs
}

/// Refuses the differing files of `read`.
/// `how` says why comply read them.
/// `None`, for a run judging the disk, refuses nothing.
pub fn refuse_divergent<'a>(
    divergence: Option<&Divergence>,
    read: impl IntoIterator<Item = &'a Path>,
    how: &str,
) -> Result<()> {
    let Some(divergence) = divergence else {
        return Ok(());
    };
    let cwd = working_directory()?;
    let mut found: Vec<PathBuf> = read
        .into_iter()
        .map(|path| absolute(&cwd, path))
        .filter(|path| divergence.paths.contains(path))
        .collect();
    found.sort_unstable();
    found.dedup();
    let found: Vec<&Path> = found.iter().map(PathBuf::as_path).collect();
    divergence.refuse(&found, how)
}

/// Refuses the differing files under `dir` that `reads` picks.
/// `None`, for a run judging the disk, refuses nothing.
pub fn refuse_divergent_under(
    divergence: Option<&Divergence>,
    dir: &Path,
    reads: impl Fn(&Path) -> bool,
    how: &str,
) -> Result<()> {
    let Some(divergence) = divergence else {
        return Ok(());
    };
    let dir = absolute(&working_directory()?, dir);
    let mut found: Vec<&Path> = divergence
        .paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| path.starts_with(&dir) && reads(path))
        .collect();
    found.sort_unstable();
    divergence.refuse(&found, how)
}

/// Refuses the differing configs of the directories a walk `entered`.
/// `None`, for a run judging the disk, refuses nothing.
fn refuse_divergent_configs(
    divergence: Option<&Divergence>,
    entered: &FxHashSet<PathBuf>,
) -> Result<()> {
    let Some(divergence) = divergence else {
        return Ok(());
    };
    let cwd = working_directory()?;
    let dirs: FxHashSet<PathBuf> = entered.iter().map(|dir| absolute(&cwd, dir)).collect();
    divergence.refuse_configs_in(&dirs)
}

/// Refuses the judged `files` another comply.toml than `applied` governs.
/// A git run applies its first file's `comply.toml`.
/// Only a git scope refuses: a path scan is exempt.
pub fn refuse_foreign_configs(
    mode: &ScanMode,
    files: &[SourceFile],
    applied: Option<&Path>,
) -> Result<()> {
    if matches!(mode, ScanMode::All(_)) {
        return Ok(());
    }
    let cwd = working_directory()?;
    let top = git_toplevel(&cwd)?;
    let applied = applied.map(|dir| absolute(&cwd, &dir.join(crate::config::CONFIG_FILE_NAME)));
    let shown = |path: &Path| crate::output::path_line(path.strip_prefix(&top).unwrap_or(path));
    let applied_name = applied
        .as_deref()
        .map_or_else(|| "comply's defaults".to_owned(), shown);
    let shown_home = |home: &Path| {
        let name = shown(home);
        if name.is_empty() {
            "the repository root".to_owned()
        } else {
            name
        }
    };
    let why = |own: Option<&Path>| match own {
        Some(config) => format!(
            "they fall under {}, but this run applied {applied_name}, and a run \
             applies one comply.toml. Run comply from {} for them, apart from the others",
            shown(config),
            config.parent().map_or_else(String::new, shown_home)
        ),
        None => format!(
            "they fall under no comply.toml, but this run applied {applied_name}, and a \
             run applies one comply.toml. Judge them apart from the others"
        ),
    };
    let mut governing: FxHashMap<PathBuf, Option<PathBuf>> = FxHashMap::default();
    let gaps: Vec<(PathBuf, String)> = files
        .iter()
        .filter_map(|file| {
            let path = absolute(&cwd, &file.path);
            let dir = path.parent()?;
            let own = governing
                .entry(dir.to_path_buf())
                .or_insert_with(|| crate::config::find_comply_toml(dir));
            (*own != applied).then(|| (file.path.clone(), why(own.as_deref())))
        })
        .collect();
    crate::toolchain::refuse_unanalyzed(&gaps)
}

/// Why comply reads a config or exclusion file.
const TO_DECIDE: &str = "reads them to decide what it lints and how";

/// Why local excludes do not hide a file comply reads.
const LOCAL_EXCLUDES: &str = "Only tracked .gitignore files count, not .git/info/exclude, \
     core.excludesFile or an untracked .gitignore: no commit holds those. ";

/// Whether only comply reads `path`, from the index.
fn is_read_by_comply_only(path: &Path) -> bool {
    config_files::has_role(path, Role::ReadByComply)
        && !config_files::has_role(path, Role::ReadByTool)
}

/// Whether comply reads the config `path` in `dirs`.
fn is_config_in(path: &Path, dirs: &FxHashSet<PathBuf>) -> bool {
    let is_home = config_home(path).is_some_and(|dir| dirs.contains(dir));
    is_home && config_files::has_role(path, Role::Decisive)
}

/// The directory a config at `path` applies from.
/// A cargo config applies from above its `.cargo` directory.
pub(crate) fn config_home(path: &Path) -> Option<&Path> {
    let dir = path.parent()?;
    let is_cargo_dir = dir
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(".cargo"));
    if is_cargo_dir {
        dir.parent()
    } else {
        Some(dir)
    }
}

/// Whether a rule reads `path` beside a judged file.
/// The i18n rules read every locale file of its directory.
fn is_read_beside(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// The directories whose files rules read beside `listed`.
fn locale_dirs(listed: &[PathBuf]) -> FxHashSet<&Path> {
    let beside = listed.iter().filter(|path| is_read_beside(path));
    beside.filter_map(|path| path.parent()).collect()
}

/// Whether a rule reads `path` beside a file of `locale_dirs`.
fn is_beside_listed(locale_dirs: &FxHashSet<&Path>, path: &Path) -> bool {
    is_read_beside(path) && path.parent().is_some_and(|dir| locale_dirs.contains(dir))
}

/// `path` from `cwd`, its `.` and `..` resolved by name.
pub(crate) fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    normalize_lexical(&cwd.join(path))
}

/// `path` named from `cwd`, as a scan names changed files.
/// By name only: links stay as written.
pub(crate) fn named_from(cwd: &Path, path: &Path) -> PathBuf {
    relative_to(&normalize_lexical(&cwd.join(path)), &normalize_lexical(cwd))
}

/// Drop what ESLint ignores, as a walk of `root` does.
/// Paths are relative to `root`.
/// Its ignores cover the TypeScript family only.
/// Their globs often name what ESLint never lints.
fn drop_eslint_ignored(files: Vec<SourceFile>, root: &Path) -> Vec<SourceFile> {
    let by_config = crate::project::eslint_ignore::load(root);
    let by_file = crate::project::eslint_ignore::load_ignore_files(root);
    files
        .into_iter()
        .filter(|file| {
            let path = root.join(&file.path);
            let is_ignored =
                is_ignored_by(by_config.as_ref(), &path) || is_ignored_by(by_file.as_ref(), &path);
            !file.language.is_typescript_family() || !is_ignored
        })
        .collect()
}

/// Whether `matcher` ignores `path`, itself or through a parent.
fn is_ignored_by(matcher: Option<&Gitignore>, path: &Path) -> bool {
    matcher.is_some_and(|gi| {
        path.starts_with(gi.path()) && gi.matched_path_or_any_parents(path, false).is_ignore()
    })
}

fn working_directory() -> Result<PathBuf> {
    std::env::current_dir()
        .and_then(|cwd| cwd.canonicalize())
        .context("failed to resolve the working directory")
}

/// Drop the files a `.complyignore` excludes. The walk gets this from the
/// `ignore` crate; git lists paths itself, so every `.complyignore` between
/// `top` and the file applies, the deepest one deciding, as in the walk.
fn drop_complyignored(files: Vec<SourceFile>, base: &Path, top: &Path) -> Vec<SourceFile> {
    let mut matchers: FxHashMap<PathBuf, Option<Gitignore>> = FxHashMap::default();
    files
        .into_iter()
        .filter(|file| {
            let path = base.join(&file.path);
            let ignored = path
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(top))
                .find_map(|dir| {
                    let matcher = matchers
                        .entry(dir.to_path_buf())
                        .or_insert_with(|| complyignore_in(dir));
                    let decision = matcher.as_ref()?.matched_path_or_any_parents(&path, false);
                    (!decision.is_none()).then(|| decision.is_ignore())
                });
            !ignored.unwrap_or(false)
        })
        .collect()
}

/// The `.complyignore` of `dir`, if it has one that parses.
fn complyignore_in(dir: &Path) -> Option<Gitignore> {
    ignore_file_in(dir, ".complyignore")
}

/// The ignore file `name` of `dir`, if it parses.
/// A staged run reads it from the index.
fn ignore_file_in(dir: &Path, name: &str) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(dir);
    if !crate::index_view::add_ignore_lines(&mut builder, &dir.join(name)) {
        return None;
    }
    builder.build().ok()
}

/// The ignore files a walk obeys, the strongest first.
const WALK_IGNORE_FILES: [&str; 3] = [".complyignore", ".ignore", ".gitignore"];

/// Whether an index ignore file drops the absolute `file`.
/// The strongest kind that decides wins.
/// Within one kind, the deepest file decides.
fn is_index_ignored(file: &Path, matchers: &mut FxHashMap<PathBuf, Option<Gitignore>>) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    let dirs: Vec<PathBuf> = ancestors_in_repo(parent).map(Path::to_path_buf).collect();
    for name in WALK_IGNORE_FILES {
        let decision = dirs.iter().find_map(|dir| {
            let matcher = matchers
                .entry(dir.join(name))
                .or_insert_with(|| ignore_file_in(dir, name));
            let decision = matcher.as_ref()?.matched_path_or_any_parents(file, false);
            (!decision.is_none()).then(|| decision.is_ignore())
        });
        if let Some(is_ignored) = decision {
            return is_ignored;
        }
    }
    false
}

/// The absolute root of the repository that holds `dir`.
pub(crate) fn git_toplevel(dir: &Path) -> Result<PathBuf> {
    let mut cmd = git_command();
    cmd.arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"]);
    let output = run_git(&mut cmd, "git rev-parse --show-toplevel")?;
    if !output.status.success() {
        return Err(git_failure("git rev-parse --show-toplevel", &output).into());
    }
    let top = std::str::from_utf8(&output.stdout)
        .context("git output contained non-UTF-8 bytes — paths cannot be safely processed")?;
    Ok(PathBuf::from(top.trim_end()))
}

/// Walk a directory tree and classify every file.
const EXCLUDED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    ".output",
    "coverage",
    "plans",
    "documents",
    ".git",
    "vendor",
    "vendors",
    "vendored",
    "external",
    "third-party",
    "third_party",
];

/// Hidden (dot-prefixed) directories that hold real TypeScript/JavaScript with
/// genuine ES `import` statements: `.storybook/main.ts` imports framework
/// presets and addons, `.vscode/` holds editor task/extension scripts, and
/// `.vitepress/` is the VitePress documentation-site config dir whose build-time
/// modules (`config.ts`, `vite.config.ts`, plugins) import from project source.
/// The directory walk filters hidden files by default, so these imports never
/// reach the cross-file import index — making the packages and modules they
/// import look unused. Walking these well-known config dirs registers their
/// imports as real usage.
const SCANNED_CONFIG_DOT_DIRS: &[&str] = &[".storybook", ".vitepress", ".vscode"];

/// True if any path segment is a hidden directory that is *not* a known config
/// dir we deliberately scan. The directory walk disables the `ignore` crate's
/// hidden filter so config dot-dirs can be reached, so this restores the
/// "skip hidden" behaviour for every other dot-path.
fn is_hidden_non_config(path: &Path) -> bool {
    path.iter().filter_map(|seg| seg.to_str()).any(|seg| {
        seg.starts_with('.') && seg != "." && seg != ".." && !SCANNED_CONFIG_DOT_DIRS.contains(&seg)
    })
}

/// The outermost directory between `root` and `file` the walk prunes.
/// Both paths must share one form, as canonical paths do.
pub fn pruned_ancestor(root: &Path, file: &Path) -> Option<PathBuf> {
    let below = file.parent()?.strip_prefix(root).ok()?;
    let mut dir = root.to_path_buf();
    below.iter().find_map(|name| {
        dir.push(name);
        let name = name.to_str()?;
        let is_pruned = EXCLUDED_DIRS.contains(&name) || is_hidden_non_config(Path::new(name));
        is_pruned.then(|| dir.clone())
    })
}

/// The directory walker every directory scan shares.
/// It obeys the standard ignore files and `.complyignore`.
/// It prunes `EXCLUDED_DIRS` and hidden paths other than configs.
fn project_walker(path: &Path) -> ignore::Walk {
    // The root itself may be a hidden/absolute path; only entries *below* it are
    // checked against the hidden filter, so strip the root prefix first.
    let root = path.to_path_buf();
    WalkBuilder::new(path)
        .standard_filters(true)
        // Disable the crate's blanket hidden filter so config dot-dirs are
        // reachable; `filter_entry` below re-prunes every other hidden path.
        .hidden(false)
        .add_custom_ignore_filename(".complyignore")
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if is_dir
                && let Some(name) = entry.file_name().to_str()
                && EXCLUDED_DIRS.contains(&name)
            {
                return false;
            }
            // Re-prune hidden paths the crate's `hidden` filter would have
            // dropped, except the config dot-dirs we deliberately scan. Only
            // segments below the scan root count, so a hidden root stays in.
            if let Ok(rel) = entry.path().strip_prefix(&root)
                && is_hidden_non_config(rel)
            {
                return false;
            }
            true
        })
        .build()
}

/// The files a walk of `path` classifies.
/// Also every directory it enters.
fn walk_directory(path: &Path) -> Result<(Vec<SourceFile>, FxHashSet<PathBuf>)> {
    // ESLint's ignores list globs like `*.rs` it never lints.
    // So they drop the TypeScript family only.
    let by_config = crate::project::eslint_ignore::load(path);
    let by_file = crate::project::eslint_ignore::load_ignore_files(path);
    let (found, entered) = walked_paths(path)?;
    let files: Vec<SourceFile> = found
        .iter()
        .filter_map(|found| classify(found))
        .filter(|file| {
            let is_ignored = is_ignored_by(by_config.as_ref(), &file.path)
                || is_ignored_by(by_file.as_ref(), &file.path);
            !file.language.is_typescript_family() || !is_ignored
        })
        .collect();
    let paths: Vec<PathBuf> = files.iter().map(|file| file.path.clone()).collect();
    crate::index_view::load(&paths)?;
    Ok((files, entered))
}

/// Files a walk of `path` finds, and directories it enters.
/// A staged run walks the index; others walk the disk.
fn walked_paths(path: &Path) -> Result<(Vec<PathBuf>, FxHashSet<PathBuf>)> {
    if let Some((cwd, indexed)) = crate::index_view::staged_walk(path) {
        return Ok(staged_paths(path, &cwd, indexed));
    }
    let mut found = Vec::new();
    let mut entered = FxHashSet::default();
    for entry in project_walker(path) {
        let entry = entry.context("failed to read directory entry")?;
        let kind = entry.file_type();
        if kind.is_some_and(|kind| kind.is_dir()) {
            entered.insert(entry.path().to_path_buf());
        } else if kind.is_some_and(|kind| kind.is_file()) {
            found.push(entry.path().to_path_buf());
        }
    }
    Ok((found, entered))
}

/// Of the `indexed` files under `root`, those a walk keeps.
/// Also the directories that hold them.
/// Ignore files come from the index; local excludes never apply.
/// Relative paths start from `cwd`.
fn staged_paths(
    root: &Path,
    cwd: &Path,
    indexed: Vec<PathBuf>,
) -> (Vec<PathBuf>, FxHashSet<PathBuf>) {
    let mut matchers: FxHashMap<PathBuf, Option<Gitignore>> = FxHashMap::default();
    let mut found = Vec::new();
    let mut entered = FxHashSet::default();
    let below_root = indexed.into_iter().filter_map(|file| {
        let below = file.strip_prefix(root).ok()?.to_path_buf();
        Some((file, below))
    });
    for (file, below) in below_root {
        let mut dirs = below.parent().into_iter().flat_map(Path::iter);
        let is_pruned = dirs.any(|name| {
            name.to_str()
                .is_some_and(|name| EXCLUDED_DIRS.contains(&name))
        }) || is_hidden_non_config(&below);
        if is_pruned || is_index_ignored(&absolute(cwd, &file), &mut matchers) {
            continue;
        }
        let mut dir = file.parent();
        while let Some(at) = dir.filter(|at| at.starts_with(root)) {
            // A known directory brought its ancestors already.
            if !entered.insert(at.to_path_buf()) {
                break;
            }
            dir = at.parent();
        }
        found.push(file);
    }
    (found, entered)
}

/// TypeScript declaration files (`.d.ts`, `.d.mts`, `.d.cts`, `.d.tsx`) under
/// `path`, using the same walk exclusions as the lint scan (`project_walker`).
/// The TypeScript-family `.eslintignore` filter lives in `walk_directory` and
/// does not apply here — declaration files are never in the lint set anyway,
/// and keeping their references maximizes cross-file usage coverage. Declaration
/// files
/// are dropped from the linted source set, but they carry real
/// `import`/`export … from`/`declare module` references; cross-file rules that
/// reason about dependency usage scan them through this function. Best-effort:
/// unreadable directory entries are skipped rather than aborting the walk.
#[must_use]
pub fn discover_declaration_files(path: &Path) -> Vec<PathBuf> {
    let by_config = crate::project::eslint_ignore::load(path);
    let found: Vec<PathBuf> = match crate::index_view::staged_walk(path) {
        Some((cwd, indexed)) => staged_paths(path, &cwd, indexed).0,
        None => project_walker(path)
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let is_file = entry.file_type().is_some_and(|ft| ft.is_file());
                is_file.then(|| entry.path().to_path_buf())
            })
            .collect(),
    };
    found
        .into_iter()
        .filter(|found| {
            config_files::is_declaration(found) && !is_ignored_by(by_config.as_ref(), found)
        })
        .collect()
}

/// The `-z` names git prints for the files `mode` changes.
/// A path scan changes none.
fn changed_output(mode: &ScanMode) -> Result<Vec<u8>> {
    match mode {
        ScanMode::All(_) => Ok(Vec::new()),
        ScanMode::WorkingTree => git_diff_output(&[]),
        ScanMode::Staged => git_diff_output(&["--cached"]),
        // Without the second `HEAD`, git diffs the working tree.
        // That would mix unstaged changes in.
        ScanMode::LastCommit => git_diff_output(&["HEAD~1", "HEAD"]),
        ScanMode::Commit(sha) => git_show_output(sha),
        ScanMode::Range(from, to) => git_diff_output(&[from.as_str(), to.as_str()]),
    }
}

/// Every file `mode` changes, from the repository root.
/// Unlike a scan, it keeps files of no language.
pub(crate) fn changed_names(mode: &ScanMode) -> Result<Vec<PathBuf>> {
    let stdout = changed_output(mode)?;
    let names = stdout
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
        .filter_map(crate::index_view::path_of);
    Ok(names.collect())
}

/// `git diff --name-only` with the given args. Used for working-tree, staged,
/// last-commit, and range modes.
/// Paths come from the repository root, whatever the working directory.
fn git_diff_output(args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = crate::index_view::git_in(Path::new("."));
    cmd.arg("diff")
        .args(args)
        .args(["-z", "--name-only", "--diff-filter=d", "--no-relative"]);
    git_stdout(cmd, "git diff")
}

/// `git show --name-only` for a single commit — handles initial and merge
/// commits, which `git diff <sha>~1 <sha>` cannot.
fn git_show_output(sha: &str) -> Result<Vec<u8>> {
    let mut cmd = crate::index_view::git_in(Path::new("."));
    cmd.args([
        "show",
        "-z",
        "--name-only",
        "--pretty=format:",
        "--diff-filter=d",
    ])
    .arg(sha);
    git_stdout(cmd, "git show")
}

/// The stdout of the git `cmd` named `label`.
/// The command must succeed.
fn git_stdout(mut cmd: Command, label: &str) -> Result<Vec<u8>> {
    let output = run_git(&mut cmd, label)?;
    if !output.status.success() {
        return Err(git_failure(label, &output).into());
    }
    Ok(output.stdout)
}

/// The gap of the git command `label` that failed.
/// Its `output` says how.
pub(crate) fn git_failure(
    label: &str,
    output: &std::process::Output,
) -> crate::toolchain::ToolchainError {
    let what = format!(
        "{label} failed (exit {}): {}",
        output.status.code().unwrap_or(-1),
        crate::runner_helpers::excerpt(&output.stderr)
    );
    crate::toolchain::ToolchainError::Unusable { what }
}

/// Runs the git `cmd` named `label`, within `GIT_TIMEOUT`.
pub(crate) fn run_git(cmd: &mut Command, label: &str) -> Result<std::process::Output> {
    let timeout = crate::runner_helpers::GIT_TIMEOUT;
    let Some(output) = crate::runner_helpers::run_bounded(cmd, timeout, label)? else {
        let what = format!("{label} ran past {}s", timeout.as_secs());
        return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
    };
    Ok(output)
}

/// The files comply lints among `-z` git output.
/// Git quotes no name there.
/// A non-UTF-8 path bails only when comply would lint it.
fn parse_git_output(stdout: &[u8]) -> Result<Vec<SourceFile>> {
    let mut files = Vec::new();
    let paths = stdout
        .split(|&byte| byte == 0)
        .filter_map(crate::index_view::path_of);
    for path in paths {
        let Some(file) = classify(&path) else {
            continue;
        };
        if path.to_str().is_none() {
            let what = format!(
                "comply would lint {}, but its name is not UTF-8. Rename it",
                path.display()
            );
            return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
        }
        files.push(file);
    }
    Ok(files)
}

/// The language comply reads the file at `path` in.
/// `None` for a file comply skips.
pub(crate) fn language_of(path: &Path) -> Option<Language> {
    classify(path).map(|file| file.language)
}

/// Returns None for unsupported extensions (silently skipped).
fn classify(path: &Path) -> Option<SourceFile> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if config_files::is_declaration(path) {
        return None;
    }
    let is_nginx_name = name == "nginx.conf" || name.ends_with(".nginx");
    let is_conf = name.ends_with(".conf") || name.ends_with(".conf.template");
    let is_conf_under_nginx_dir = is_conf
        && path
            .parent()
            .is_some_and(|dir| dir.components().any(|c| c.as_os_str() == "nginx"));
    if is_nginx_name || is_conf_under_nginx_dir {
        return Some(SourceFile {
            path: path.to_path_buf(),
            language: Language::Nginx,
        });
    }
    // An extension counts whatever its case.
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let language = if let Some(ext) = ext.as_deref() {
        if TS_EXTENSIONS.contains(&ext) {
            Language::TypeScript
        } else if TSX_EXTENSIONS.contains(&ext) {
            Language::Tsx
        } else if JS_EXTENSIONS.contains(&ext) {
            Language::JavaScript
        } else if RUST_EXTENSIONS.contains(&ext) {
            Language::Rust
        } else if VUE_EXTENSIONS.contains(&ext) {
            Language::Vue
        } else if TOML_EXTENSIONS.contains(&ext) {
            Language::Toml
        } else if JSON_EXTENSIONS.contains(&ext) {
            Language::Json
        } else if CSS_EXTENSIONS.contains(&ext) {
            Language::Css
        } else if YAML_EXTENSIONS.contains(&ext) {
            Language::Yaml
        } else if SQL_EXTENSIONS.contains(&ext) {
            Language::Sql
        } else if MARKDOWN_EXTENSIONS.contains(&ext) {
            Language::Markdown
        } else if HTML_EXTENSIONS.contains(&ext) {
            Language::Html
        } else if DOCKERFILE_EXTENSIONS.contains(&ext) {
            Language::Dockerfile
        } else {
            return None;
        }
    } else if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "Dockerfile" || n.starts_with("Dockerfile."))
    {
        Language::Dockerfile
    } else {
        return None;
    };
    Some(SourceFile {
        path: path.to_path_buf(),
        language,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs git in `dir`, which must succeed.
    fn git_at(dir: &Path, args: &[&str]) {
        let status = test_git().arg("-C").arg(dir).args(args).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    // A linked worktree's link names `.git/worktrees`.
    // The workspace search stops at the worktree.
    #[test]
    fn the_workspace_search_stops_at_a_linked_worktree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().canonicalize().unwrap().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git_at(&main, &["init", "-q"]);
        let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
        let commit = [
            identity.as_slice(),
            &["commit", "-q", "--allow-empty", "-m", "a"],
        ]
        .concat();
        git_at(&main, &commit);
        git_at(&main, &["worktree", "add", "-q", "--detach", "wt"]);
        std::fs::create_dir_all(main.join("wt/member")).unwrap();
        let member = main.join("wt/member");
        let last = ancestors_in_scan(&member).last();
        assert_eq!(last, Some(main.join("wt").as_path()));
    }

    // A `.git` that git cannot open cuts no search.
    #[test]
    fn an_empty_git_file_is_no_repository_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().canonicalize().unwrap();
        git_at(&top, &["init", "-q"]);
        std::fs::create_dir_all(top.join("sub/inner")).unwrap();
        std::fs::write(top.join("sub/.git"), "").unwrap();
        let inner = top.join("sub/inner");
        assert_eq!(ancestors_in_repo(&inner).last(), Some(top.as_path()));
    }

    // An ESLint ignore keeps every other language.
    #[test]
    fn eslint_ignores_drop_the_typescript_family_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().canonicalize().unwrap();
        let rc = "{\"ignorePatterns\": [\"*.yaml\", \"*.ts\"]}";
        std::fs::write(top.join(".eslintrc.json"), rc).unwrap();
        let files: Vec<SourceFile> = ["cm.yaml", "a.ts"]
            .iter()
            .filter_map(|name| classify(Path::new(name)))
            .collect();
        let kept = drop_eslint_ignored(files, &top);
        let names: Vec<&Path> = kept.iter().map(|file| file.path.as_path()).collect();
        assert_eq!(names, vec![Path::new("cm.yaml")]);
    }

    // Scopes of one process share no divergence.
    #[test]
    fn a_walk_refuses_only_the_divergence_it_is_given() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let top = repo_dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| git_at(&top, args);
        git(&["init", "-q"]);
        std::fs::write(top.join("a.ts"), "export const A = 1;\n").unwrap();
        git(&["add", "a.ts"]);
        std::fs::write(top.join("a.ts"), "export const A = 2;\n").unwrap();
        let staged = Divergence::of(&ScanMode::Staged, &top, &[]).unwrap();
        assert!(staged.is_some());
        assert!(walk(&top, staged.as_ref()).is_err());
        let (files, divergence) = discover(&ScanMode::All(top.clone())).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(divergence.is_none());
    }

    #[test]
    fn absolute_resolves_dots_by_name() {
        let path = absolute(Path::new("/r/ws"), Path::new("./src/../build/gen.rs"));
        assert_eq!(path, PathBuf::from("/r/ws/build/gen.rs"));
        let path = absolute(Path::new("/r/ws"), Path::new("/c/clippy.toml"));
        assert_eq!(path, PathBuf::from("/c/clippy.toml"));
    }

    // Each walk form names one file as git lists it.
    #[test]
    fn every_walk_form_is_named_as_a_changed_file() {
        let cases = [
            ("/r/ws", "./src/a.rs", "src/a.rs"),
            ("/r/ws", "src/a.rs", "src/a.rs"),
            ("/r/ws", "/r/ws/src/a.rs", "src/a.rs"),
            ("/r/ws", "../ws/src/a.rs", "src/a.rs"),
            ("/r/ws", "/r/other/a.rs", "../other/a.rs"),
            ("", "../a.rs", "../a.rs"),
        ];
        for (cwd, path, named) in cases {
            let got = named_from(Path::new(cwd), Path::new(path));
            assert_eq!(got, PathBuf::from(named), "{path} from {cwd}");
        }
    }

    #[test]
    fn decision_files_are_known_by_name_wherever_they_sit() {
        for path in [
            "comply.toml",
            "a/b/.complyignore",
            "crates/x/clippy.toml",
            ".cargo/config.toml",
            "tools/.cargo/config",
            "web/tsconfig.app.json",
            "web/eslint.config.mjs",
            "web/src/env.d.ts",
        ] {
            assert!(
                config_files::has_role(Path::new(path), Role::Decisive),
                "{path}"
            );
        }
        for path in [
            "src/lib.rs",
            ".cargo/registry/x.toml",
            "config.toml",
            "web/a.ts",
        ] {
            assert!(
                !config_files::has_role(Path::new(path), Role::Decisive),
                "{path}"
            );
        }
    }

    fn lang_for(ext: &str) -> Language {
        classify(&PathBuf::from(format!("foo.{ext}")))
            .unwrap()
            .language
    }

    #[test]
    fn classify_routes_extension_to_language() {
        for ext in ["ts", "mts", "cts"] {
            assert_eq!(lang_for(ext), Language::TypeScript, "{ext}");
        }
        for ext in ["tsx", "jsx"] {
            assert_eq!(lang_for(ext), Language::Tsx, "{ext} → TSX grammar");
        }
        for ext in ["js", "mjs", "cjs"] {
            assert_eq!(lang_for(ext), Language::JavaScript, "{ext}");
        }
        assert_eq!(lang_for("rs"), Language::Rust);
    }

    #[test]
    fn javascript_source_covers_jsx_but_no_typescript_extension() {
        for ext in ["js", "mjs", "cjs", "jsx"] {
            assert!(
                is_javascript_source(&PathBuf::from(format!("foo.{ext}"))),
                "{ext} is JavaScript"
            );
        }
        for ext in ["ts", "mts", "cts", "tsx"] {
            assert!(
                !is_javascript_source(&PathBuf::from(format!("foo.{ext}"))),
                "{ext} is TypeScript"
            );
        }
        assert!(!is_javascript_source(&PathBuf::from("Makefile")));
    }

    /// `from_path` (LSP) and `classify` (scan) agree on every script extension.
    /// CommonJS ones included.
    #[test]
    fn from_path_matches_classify_for_every_script_extension() {
        for ext in ["ts", "mts", "cts", "tsx", "js", "mjs", "cjs", "jsx"] {
            let path = PathBuf::from(format!("foo.{ext}"));
            assert_eq!(Language::from_path(&path), Some(lang_for(ext)), "{ext}");
        }
    }

    #[test]
    fn classify_skips_unsupported_or_extensionless() {
        for ext in ["txt", "py"] {
            assert!(classify(&PathBuf::from(format!("foo.{ext}"))).is_none());
        }
        assert!(classify(&PathBuf::from("Makefile")).is_none());
    }

    #[test]
    fn classify_nginx_globs() {
        for path in [
            "apps/webapp/nginx.conf",
            "deploy/nginx/site.conf",
            "nginx/default.conf.template",
            "site.nginx",
        ] {
            let file = classify(&PathBuf::from(path)).unwrap();
            assert_eq!(file.language, Language::Nginx, "{path}");
        }
        for path in ["etc/app.conf", "foo.conf.template"] {
            assert!(classify(&PathBuf::from(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn classify_markdown_files() {
        // `.md` / `.mdx` are indexed for their top-of-file ESM imports so a
        // component consumed only from a docs page is recorded as used.
        assert_eq!(lang_for("md"), Language::Markdown);
        assert_eq!(lang_for("mdx"), Language::Markdown);
    }

    #[test]
    fn classify_json_files() {
        assert_eq!(lang_for("json"), Language::Json);
        assert_eq!(lang_for("toml"), Language::Toml);
    }

    #[test]
    fn is_typescript_family_groups_correctly() {
        assert!(Language::TypeScript.is_typescript_family());
        assert!(Language::Tsx.is_typescript_family());
        assert!(Language::JavaScript.is_typescript_family());
        assert!(!Language::Rust.is_typescript_family());
    }

    #[test]
    fn a_path_outside_the_working_directory_climbs_out_whole() {
        let cases = [
            ("pkg/q.sql", "pkg", "q.sql"),
            ("a.sql", "pkg", "../a.sql"),
            ("sub/z.sql", "pkg/sub", "../../sub/z.sql"),
            ("pkg/sub/r.sql", "pkg/sub", "r.sql"),
            ("a.sql", "", "a.sql"),
        ];
        for (path, prefix, shown) in cases {
            let got = relative_to(Path::new(path), Path::new(prefix));
            assert_eq!(got, PathBuf::from(shown), "{path} from {prefix}");
        }
    }

    #[test]
    fn parse_git_output_strict_utf8() {
        assert_eq!(parse_git_output(b"a.ts\0b.rs\0").unwrap().len(), 2);
        // A judged name that is not UTF-8 errors, never corrupted.
        assert!(parse_git_output(b"\xff\xfe.rs\0").is_err());
        // An unjudged one is no concern of comply's.
        assert!(parse_git_output(b"\xff\xfe\0").unwrap().is_empty());
    }

    // Git quotes these names, except under `-z`.
    #[test]
    fn parse_git_output_keeps_names_git_would_quote() {
        let files = parse_git_output("café.ts\0a\tb\"c\nd.rs\0".as_bytes()).unwrap();
        let paths: Vec<&Path> = files.iter().map(|file| file.path.as_path()).collect();
        assert_eq!(paths, [Path::new("café.ts"), Path::new("a\tb\"c\nd.rs")]);
    }

    fn walked_names(root: &Path) -> Vec<String> {
        walk_directory(root)
            .expect("walk")
            .0
            .into_iter()
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_outermost_pruned_directory_holds_the_file() {
        let root = Path::new("/r");
        let file = Path::new("/r/third_party/x/node_modules/y.ts");
        assert_eq!(
            pruned_ancestor(root, file),
            Some(PathBuf::from("/r/third_party"))
        );
        let hidden = Path::new("/r/src/.cache/y.ts");
        assert_eq!(
            pruned_ancestor(root, hidden),
            Some(PathBuf::from("/r/src/.cache"))
        );
        assert_eq!(
            pruned_ancestor(root, Path::new("/r/.storybook/main.ts")),
            None
        );
        assert_eq!(pruned_ancestor(root, Path::new("/r/src/a.ts")), None);
    }

    #[test]
    fn walk_directory_honors_complyignore() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::write(root.join("skipped.ts"), "x").unwrap();
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/also-skipped.ts"), "x").unwrap();
        std::fs::write(root.join(".complyignore"), "skipped.ts\nnested/\n").unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(!names.contains(&"skipped.ts".to_string()));
        assert!(!names.contains(&"also-skipped.ts".to_string()));
    }

    #[test]
    fn git_modes_honor_complyignore() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let top = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(top.join("skill/scripts")).unwrap();
        std::fs::create_dir_all(top.join("app/keep")).unwrap();
        std::fs::write(top.join(".complyignore"), "skill/\napp/*.ts\n").unwrap();
        std::fs::write(top.join("app/.complyignore"), "!kept.ts\n").unwrap();
        let listed = [
            "skill/scripts/live.js",
            "app/dropped.ts",
            "app/kept.ts",
            "app/keep/deep.ts",
        ]
        .map(|path| classify(Path::new(path)).unwrap());

        let kept: Vec<_> = drop_complyignored(listed.into(), &top, &top)
            .into_iter()
            .map(|file| file.path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(kept, ["app/kept.ts", "app/keep/deep.ts"]);
    }

    #[test]
    fn git_modes_resolve_paths_from_a_subdirectory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let top = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(top.join("app/vendored")).unwrap();
        std::fs::write(top.join(".complyignore"), "app/vendored/\n").unwrap();
        let listed = ["vendored/a.js", "b.js"].map(|path| classify(Path::new(path)).unwrap());

        let kept: Vec<_> = drop_complyignored(listed.into(), &top.join("app"), &top)
            .into_iter()
            .map(|file| file.path.to_string_lossy().into_owned())
            .collect();

        assert_eq!(kept, ["b.js"]);
    }

    #[test]
    fn subdirectory_scan_honors_complyignore_above_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let top = tmp.path().canonicalize().unwrap();
        git_init(&top);
        std::fs::create_dir_all(top.join("app/vendored")).unwrap();
        std::fs::write(top.join("app/kept.ts"), "x").unwrap();
        std::fs::write(top.join("app/vendored/skipped.ts"), "x").unwrap();
        std::fs::write(top.join(".complyignore"), "app/vendored/\n").unwrap();

        let names: Vec<_> = discover(&ScanMode::All(top.join("app/vendored")))
            .expect("discover")
            .0
            .into_iter()
            .chain(
                discover(&ScanMode::All(top.join("app")))
                    .expect("discover")
                    .0,
            )
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(names, ["kept.ts"]);
    }

    #[test]
    fn walk_directory_honors_eslintignore_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::write(root.join("gen.ts"), "x").unwrap();
        std::fs::write(root.join(".eslintignore"), "gen.ts\n").unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(!names.contains(&"gen.ts".to_string()));
    }

    #[test]
    fn walk_directory_eslintignore_scopes_to_typescript_family() {
        // Issue #7657: `.eslintignore` (often a `.prettierignore` symlink) lists
        // non-JS globs like `*.rs` that ESLint/Prettier never process. Those must
        // not suppress Rust discovery, while TS globs — including files inside an
        // ignored directory — are still honored.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("a.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("b.ts"), "x").unwrap();
        std::fs::write(root.join("ignored.ts"), "x").unwrap();
        std::fs::create_dir(root.join("generated")).unwrap();
        std::fs::write(root.join("generated/deep.ts"), "x").unwrap();
        std::fs::write(root.join("generated/keep.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join(".eslintignore"), "*.rs\nignored.ts\ngenerated/\n").unwrap();

        let names = walked_names(root);

        assert!(
            names.contains(&"a.rs".to_string()),
            "a *.rs eslintignore glob must not suppress Rust, got: {names:?}"
        );
        assert!(names.contains(&"b.ts".to_string()));
        assert!(
            !names.contains(&"ignored.ts".to_string()),
            "a TS glob in .eslintignore must still exclude TS, got: {names:?}"
        );
        // A directory pattern must still exclude the TS files under it (the
        // matcher checks the file's ancestors, since the walker no longer prunes
        // the directory), but never the non-TS files.
        assert!(
            !names.contains(&"deep.ts".to_string()),
            "a TS file inside an eslintignore'd directory must still be excluded, got: {names:?}"
        );
        assert!(
            names.contains(&"keep.rs".to_string()),
            "a Rust file inside an eslintignore'd directory must not be suppressed, got: {names:?}"
        );
    }

    #[test]
    fn walk_directory_complyignore_stays_language_agnostic() {
        // `.complyignore` is comply's own ignore file — unlike ESLint's it is not
        // scoped to any language, so a `*.rs` line still suppresses Rust. Guards
        // against accidentally rescoping the wrong ignore file (issue #7657).
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("a.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("b.ts"), "x").unwrap();
        std::fs::write(root.join(".complyignore"), "*.rs\n").unwrap();

        let names = walked_names(root);

        assert!(
            !names.contains(&"a.rs".to_string()),
            ".complyignore must stay language-agnostic, got: {names:?}"
        );
        assert!(names.contains(&"b.ts".to_string()));
    }

    #[test]
    fn walk_directory_honors_flat_config_global_ignores() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::write(root.join("schema.gen.ts"), "x").unwrap();
        std::fs::write(
            root.join("eslint.config.mjs"),
            "export default [{ ignores: [\"**/*.gen.ts\"] }];\n",
        )
        .unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(!names.contains(&"schema.gen.ts".to_string()));
    }

    #[test]
    fn walk_directory_honors_eslintrc_ignore_patterns() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::create_dir(root.join("build")).unwrap();
        std::fs::write(root.join("build/out.ts"), "x").unwrap();
        std::fs::write(
            root.join(".eslintrc.json"),
            "{ \"ignorePatterns\": [\"build/\"] }",
        )
        .unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(!names.contains(&"out.ts".to_string()));
    }

    #[test]
    fn walk_directory_scans_known_config_dot_dirs() {
        // Issue #1769: `.storybook/` and `.vscode/` hold real ES imports; their
        // files must be discovered so those imports register as dependency use.
        // Issue #7058: `.vitepress/` is the VitePress docs-site config dir; its
        // build-time modules import from project source, so a `.vitepress/`
        // nested anywhere (e.g. `packages/.vitepress/`) must also be walked.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir(root.join(".storybook")).unwrap();
        std::fs::write(
            root.join(".storybook/manager.ts"),
            "import { addons } from '@storybook/manager-api';\naddons.setConfig({});",
        )
        .unwrap();
        std::fs::create_dir(root.join(".vscode")).unwrap();
        std::fs::write(root.join(".vscode/tasks.ts"), "export const x = 1;").unwrap();
        std::fs::create_dir_all(root.join("packages/.vitepress/plugins")).unwrap();
        std::fs::write(
            root.join("packages/.vitepress/plugins/markdownTransform.ts"),
            "import { replacer } from '../../../scripts/utils';\nreplacer();",
        )
        .unwrap();

        let names = walked_names(root);

        assert!(
            names.contains(&"manager.ts".to_string()),
            ".storybook files must be walked, got: {names:?}"
        );
        assert!(
            names.contains(&"tasks.ts".to_string()),
            ".vscode files must be walked, got: {names:?}"
        );
        assert!(
            names.contains(&"markdownTransform.ts".to_string()),
            ".vitepress files must be walked, got: {names:?}"
        );
    }

    #[test]
    fn walk_directory_still_skips_other_hidden_dirs() {
        // Only the config allowlist is scanned; stray hidden dirs stay skipped.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::create_dir(root.join(".cache")).unwrap();
        std::fs::write(root.join(".cache/gen.ts"), "x").unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(
            !names.contains(&"gen.ts".to_string()),
            "unlisted hidden dirs must stay skipped, got: {names:?}"
        );
    }

    #[test]
    fn walk_directory_skips_hidden_files_at_root() {
        // A hidden dotfile (`.eslintrc.json`) is not in a config dot-dir and
        // must remain unscanned even with the hidden filter disabled.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::write(root.join(".hidden.ts"), "x").unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(
            !names.contains(&".hidden.ts".to_string()),
            "hidden files outside config dirs must stay skipped, got: {names:?}"
        );
    }

    #[test]
    fn walk_directory_honors_package_json_eslint_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("kept.ts"), "x").unwrap();
        std::fs::write(root.join("vendor.ts"), "x").unwrap();
        std::fs::write(
            root.join("package.json"),
            "{ \"eslintConfig\": { \"ignorePatterns\": [\"vendor.ts\"] } }",
        )
        .unwrap();

        let names = walked_names(root);

        assert!(names.contains(&"kept.ts".to_string()));
        assert!(!names.contains(&"vendor.ts".to_string()));
    }
}
