//! The index of a staged run, as comply reads it.
//! Configs and judged files come from `git cat-file --batch`.
//! One run reads a bounded number of blob bytes.

use anyhow::{Context, Result};
use ignore::gitignore::GitignoreBuilder;
use rustc_hash::{FxHashMap, FxHashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{OnceLock, RwLock};

use crate::config_files::Role;
use crate::rules::path_utils::normalize_lexical;
use crate::staged_policy::{DiskClosure, StagedPolicy};
use crate::toolchain::ToolchainError;

/// The type bits of an index mode.
const TYPE_BITS: u32 = 0o170_000;
/// A regular file's type bits.
const REGULAR_TYPE: u32 = 0o100_000;
/// A symbolic link's type bits.
const LINK_TYPE: u32 = 0o120_000;
/// A submodule's type bits.
const GITLINK_TYPE: u32 = 0o160_000;
/// How many links one read follows.
const LINK_HOPS: usize = 8;
/// The most blob bytes one staged run reads, in all.
const BLOB_BYTES: u64 = crate::runner_helpers::OUTPUT_BYTES;
/// The most files one revision read returns.
const REVISION_FILES: usize = 65_536;

/// One index entry, or one tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Its mode, as git records it.
    mode: u32,
    /// Its object id.
    oid: String,
    /// Whether `git ls-files -v` marks it assume-unchanged or skip-worktree.
    is_masked: bool,
}

impl Entry {
    /// Whether the entry is a regular file.
    pub(crate) fn is_regular(&self) -> bool {
        self.mode & TYPE_BITS == REGULAR_TYPE
    }

    /// Whether the entry is a symbolic link.
    pub(crate) fn is_link(&self) -> bool {
        self.mode & TYPE_BITS == LINK_TYPE
    }

    /// Whether the entry is a submodule.
    pub(crate) fn is_gitlink(&self) -> bool {
        self.mode & TYPE_BITS == GITLINK_TYPE
    }

    /// Whether git hides changes to it from its own diff.
    pub(crate) fn is_masked(&self) -> bool {
        self.is_masked
    }

    /// Its object id.
    pub(crate) fn oid(&self) -> &str {
        &self.oid
    }

    /// Whether two entries record the same content.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        self.mode == other.mode && self.oid == other.oid
    }
}

/// Entries keyed by their path from the repository root.
pub(crate) type Entries = FxHashMap<PathBuf, Entry>;

/// Blobs keyed by their object id.
pub(crate) type Blobs = FxHashMap<String, Vec<u8>>;

/// Git at `top`, blind to stat tricks and replacements.
/// A faked stat then shows as a change.
pub(crate) fn git_in(top: &Path) -> Command {
    let mut cmd = crate::files::git_command();
    cmd.current_dir(top).args([
        "--no-replace-objects",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.checkStat=default",
        "-c",
        "core.trustctime=true",
        "-c",
        "core.untrackedCache=false",
    ]);
    // A read must never rewrite the index it judges.
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}

/// The stdout of the git `cmd` named `label`.
/// The command must succeed.
pub(crate) fn stdout_of(mut cmd: Command, label: &str) -> Result<Vec<u8>> {
    let output = crate::files::run_git(&mut cmd, label)?;
    if !output.status.success() {
        return Err(crate::files::git_failure(label, &output).into());
    }
    Ok(output.stdout)
}

/// The git output `label` printed something comply cannot read.
fn malformed(label: &str, record: &[u8]) -> ToolchainError {
    let text = String::from_utf8_lossy(record);
    let what = format!(
        "{label} printed a record comply cannot read: {}. {GIT_ITSELF}",
        crate::output::one_line(&text)
    );
    ToolchainError::Unusable { what }
}

/// The remedy for git output comply cannot read.
const GIT_ITSELF: &str = "Check that the `git` on PATH is git itself";

/// How a git listing lays out a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `ls-files -s`: the mode, the id, then the merge stage.
    Index,
    /// `ls-tree`: the mode, the object type, then the id.
    Tree,
}

/// One parsed record: path, entry and merge stage.
type Record = (PathBuf, Entry, String);

/// The index entries of the repository at `top`.
/// An index with unmerged entries is refused.
pub(crate) fn entries(top: &Path) -> Result<Entries> {
    entries_by(git_in(top))
}

/// The entries of the repository's own index, whatever `GIT_INDEX_FILE` names.
pub(crate) fn own_entries(top: &Path) -> Result<Entries> {
    let mut cmd = git_in(top);
    cmd.env_remove("GIT_INDEX_FILE");
    entries_by(cmd)
}

/// The entries of the index the git `cmd` reads.
fn entries_by(mut cmd: Command) -> Result<Entries> {
    let label = "git ls-files -s -v";
    cmd.args(["ls-files", "-z", "-s", "-v"]);
    let stdout = stdout_of(cmd, label)?;
    let mut entries = Entries::default();
    let mut unmerged = Vec::new();
    for record in stdout.split(|&byte| byte == 0).filter(|r| !r.is_empty()) {
        let (tag, rest) = record.split_at(record.iter().position(|&b| b == b' ').unwrap_or(0));
        let (path, entry, stage) = parse_record(rest, Layout::Index, label)?;
        if stage != "0" {
            unmerged.push(path);
            continue;
        }
        let is_masked = tag == b"S" || tag.iter().all(u8::is_ascii_lowercase);
        entries.insert(path, Entry { is_masked, ..entry });
    }
    if unmerged.is_empty() {
        return Ok(entries);
    }
    unmerged.sort_unstable();
    unmerged.dedup();
    let shown: Vec<&Path> = unmerged.iter().map(PathBuf::as_path).collect();
    let what = format!(
        "the index holds unmerged entries, so comply cannot tell what is staged:{}\n\
         Resolve the conflict and stage the result first",
        crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES)
    );
    Err(ToolchainError::Unusable { what }.into())
}

/// One record of `layout`, without its tag.
/// `ls-files -v` prints that tag first.
/// A path need not be UTF-8.
fn parse_record(record: &[u8], layout: Layout, label: &str) -> Result<Record> {
    let fail = || malformed(label, record);
    let tab = record
        .iter()
        .position(|&byte| byte == b'\t')
        .ok_or_else(fail)?;
    let (meta, path) = record.split_at(tab);
    let path = path_of(path.get(1..).unwrap_or_default()).ok_or_else(fail)?;
    let meta = std::str::from_utf8(meta).map_err(|_| fail())?;
    let fields: Vec<&str> = meta.split_whitespace().collect();
    let (mode, oid, stage) = match (layout, fields.as_slice()) {
        (Layout::Index, [mode, oid, stage]) => (*mode, *oid, *stage),
        (Layout::Tree, [mode, _kind, oid]) => (*mode, *oid, "0"),
        _ => return Err(fail().into()),
    };
    // A record of the other layout swaps these fields.
    let is_oid = !oid.is_empty() && oid.bytes().all(|byte| byte.is_ascii_hexdigit());
    let is_stage = matches!(stage, "0" | "1" | "2" | "3");
    if !is_oid || !is_stage {
        return Err(fail().into());
    }
    let mode = u32::from_str_radix(mode, 8).map_err(|_| fail())?;
    let entry = Entry {
        mode,
        oid: oid.to_owned(),
        is_masked: false,
    };
    Ok((path, entry, stage.to_owned()))
}

/// The path git printed as `bytes`, whatever their encoding.
#[cfg(unix)]
pub(crate) fn path_of(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// The path git printed as `bytes`, if they are UTF-8.
#[cfg(not(unix))]
pub(crate) fn path_of(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// Every entry of the commit `sha`.
pub(crate) fn tree(top: &Path, sha: &str) -> Result<Entries> {
    let label = "git ls-tree -r";
    let mut cmd = git_in(top);
    cmd.args(["ls-tree", "-r", "-z", "--full-tree", sha]);
    let stdout = stdout_of(cmd, label)?;
    let mut entries = Entries::default();
    for record in stdout.split(|&byte| byte == 0).filter(|r| !r.is_empty()) {
        let (path, entry, _) = parse_record(record, Layout::Tree, label)?;
        entries.insert(path, entry);
    }
    Ok(entries)
}

/// A revision's files, by path from the root, with bytes.
pub(crate) type RevisionFiles = Vec<(PathBuf, Vec<u8>)>;

/// How much one revision read may return.
#[derive(Debug, Clone, Copy)]
struct Caps {
    /// The most files.
    files: usize,
    /// The most blob bytes.
    bytes: u64,
}

/// The caps of every revision read.
const CAPS: Caps = Caps {
    files: REVISION_FILES,
    bytes: BLOB_BYTES,
};

/// The files of `rev` that `keep` accepts, from git alone.
/// A link gives its target text; a submodule is skipped.
pub(crate) fn revision_files(
    top: &Path,
    rev: &str,
    keep: impl Fn(&Path) -> bool,
) -> Result<RevisionFiles> {
    read_revision(top, rev, keep, CAPS)
}

/// The staged files that `keep` accepts, as `revision_files` reads.
pub(crate) fn index_files(top: &Path, keep: impl Fn(&Path) -> bool) -> Result<RevisionFiles> {
    read_entries(top, "the index", entries(top)?, keep, CAPS)
}

/// The files of `rev` that `keep` accepts, within `caps`.
fn read_revision(
    top: &Path,
    rev: &str,
    keep: impl Fn(&Path) -> bool,
    caps: Caps,
) -> Result<RevisionFiles> {
    let name = format!("the revision {}", crate::output::one_line(rev));
    read_entries(top, &name, tree(top, rev)?, keep, caps)
}

/// The `entries` of `name` that `keep` accepts, within `caps`.
/// Past a cap, the read is refused, never cut short.
fn read_entries(
    top: &Path,
    name: &str,
    entries: Entries,
    keep: impl Fn(&Path) -> bool,
    caps: Caps,
) -> Result<RevisionFiles> {
    let mut kept: Vec<(PathBuf, Entry)> = entries
        .into_iter()
        .filter(|(path, entry)| !entry.is_gitlink() && keep(path))
        .collect();
    if kept.len() > caps.files {
        let cause = format!("it holds {} such files", kept.len());
        return Err(over_cap(name, caps, &cause).into());
    }
    let oids: FxHashSet<String> = kept.iter().map(|(_, entry)| entry.oid.clone()).collect();
    let mut loader = Loader {
        top: top.to_path_buf(),
        remaining: caps.bytes,
    };
    let blobs = loader
        .load(&oids)
        .map_err(|error| over_cap(name, caps, &error.root_cause().to_string()))?;
    kept.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    // The loader returned every wanted blob.
    let read = kept.into_iter().filter_map(|(path, entry)| {
        let bytes = blobs.get(&entry.oid)?;
        Some((path, bytes.clone()))
    });
    Ok(read.collect())
}

/// A refused read of `name`, naming its caps and `cause`.
fn over_cap(name: &str, caps: Caps, cause: &str) -> ToolchainError {
    let what = format!(
        "comply could not read {name} within its caps of {} files and {} bytes: {}",
        caps.files,
        caps.bytes,
        cause.trim_end_matches('.')
    );
    ToolchainError::Unusable { what }
}

/// The entries that a converting attribute runs through.
/// A filter, an encoding or `ident` rewrites the disk copy.
/// The disk then differs from the blob unseen.
pub(crate) fn filtered(top: &Path, entries: &Entries) -> Result<FxHashSet<PathBuf>> {
    let mut input = Vec::new();
    for path in entries.keys() {
        input.extend_from_slice(path.as_os_str().as_encoded_bytes());
        input.push(0);
    }
    if input.is_empty() {
        return Ok(FxHashSet::default());
    }
    let label = "git check-attr";
    let mut cmd = git_in(top);
    cmd.args(["check-attr", "-z", "--stdin"]);
    cmd.args(["filter", "working-tree-encoding", "ident"]);
    let timeout = crate::runner_helpers::GIT_TIMEOUT;
    let cap = crate::runner_helpers::OUTPUT_BYTES;
    let ran = crate::runner_helpers::run_capped(&mut cmd, Some(input), timeout, label, cap)?;
    let Some(output) = ran else {
        let what = format!("{label} ran past {}s", timeout.as_secs());
        return Err(ToolchainError::Unusable { what }.into());
    };
    if !output.status.success() {
        return Err(crate::files::git_failure(label, &output).into());
    }
    let fields: Vec<&[u8]> = output.stdout.split(|&byte| byte == 0).collect();
    let mut found = FxHashSet::default();
    let (triples, _) = fields.as_chunks::<3>();
    for [path, _attribute, value] in triples {
        let is_unfiltered = matches!(*value, b"unspecified" | b"unset");
        if is_unfiltered {
            continue;
        }
        let Some(path) = path_of(path) else {
            let what = format!("{label} printed a path that is not UTF-8");
            return Err(ToolchainError::Unusable { what }.into());
        };
        found.insert(path);
    }
    Ok(found)
}

/// What a staged commit starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Base {
    /// The commit HEAD names, by its sha.
    Head(String),
    /// A branch with no commit yet, beside other commits.
    Orphan(String),
    /// A repository with no commit at all.
    Empty,
}

impl Base {
    /// What a changed config differs from, in words.
    pub(crate) fn describe(&self) -> String {
        match self {
            Base::Head(_) => "HEAD".to_owned(),
            Base::Orphan(branch) => format!(
                "the empty tree of the orphan branch {}, which has no commit yet",
                crate::output::one_line(branch)
            ),
            Base::Empty => "nothing, as the repository has no commit".to_owned(),
        }
    }
}

/// The base of a staged commit in `top`.
/// An unborn HEAD beside other commits is an orphan branch.
pub(crate) fn base_of(top: &Path) -> Result<Base> {
    let mut head = git_in(top);
    head.args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
    let output = crate::files::run_git(&mut head, "git rev-parse HEAD")?;
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() && !sha.is_empty() {
        return Ok(Base::Head(sha));
    }
    if !has_commits(top)? {
        return Ok(Base::Empty);
    }
    let mut branch = git_in(top);
    branch.args(["symbolic-ref", "--short", "--quiet", "HEAD"]);
    let output = crate::files::run_git(&mut branch, "git symbolic-ref HEAD")?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(Base::Orphan(name))
}

/// Whether `top` holds a commit, reachable or not.
/// Deleted refs and reflogs leave their commits behind.
fn has_commits(top: &Path) -> Result<bool> {
    let mut reachable = git_in(top);
    reachable.args(["rev-list", "--all", "--max-count=1"]);
    let commits = stdout_of(reachable, "git rev-list --all")?;
    if !commits.iter().all(u8::is_ascii_whitespace) {
        return Ok(true);
    }
    let label = "git cat-file --batch-all-objects";
    let mut cmd = git_in(top);
    cmd.args([
        "cat-file",
        "--batch-all-objects",
        "--unordered",
        "--batch-check=%(objecttype)",
    ]);
    let timeout = crate::runner_helpers::GIT_TIMEOUT;
    let cap = crate::runner_helpers::OUTPUT_BYTES;
    let ran = crate::runner_helpers::run_capped(&mut cmd, None, timeout, label, cap)?;
    let Some(output) = ran else {
        let what = format!("{label} ran past {}s", timeout.as_secs());
        return Err(ToolchainError::Unusable { what }.into());
    };
    if !output.status.success() {
        return Err(crate::files::git_failure(label, &output).into());
    }
    Ok(output
        .stdout
        .split(|&byte| byte == b'\n')
        .any(|kind| kind == b"commit"))
}

/// Loads blobs within the run's byte budget.
#[derive(Debug)]
pub(crate) struct Loader {
    /// The repository root.
    top: PathBuf,
    /// The blob bytes the run may still read.
    remaining: u64,
}

impl Loader {
    /// A loader for `top`, with the whole budget.
    pub(crate) fn new(top: &Path) -> Self {
        Self {
            top: top.to_path_buf(),
            remaining: BLOB_BYTES,
        }
    }

    /// The blobs `oids` name, from one `git cat-file --batch`.
    /// Past the budget, the run fails rather than judge less.
    pub(crate) fn load(&mut self, oids: &FxHashSet<String>) -> Result<Blobs> {
        if oids.is_empty() {
            return Ok(Blobs::default());
        }
        let mut input = Vec::new();
        for oid in oids {
            input.extend_from_slice(oid.as_bytes());
            input.push(b'\n');
        }
        let label = "git cat-file --batch";
        let mut cmd = git_in(&self.top);
        cmd.args(["cat-file", "--batch"]);
        let timeout = crate::runner_helpers::GIT_TIMEOUT;
        let cap = self.remaining;
        let ran = crate::runner_helpers::run_capped(&mut cmd, Some(input), timeout, label, cap)
            .with_context(|| {
                format!("a staged run reads at most {BLOB_BYTES} bytes of blobs from the index")
            })?;
        let Some(output) = ran else {
            let what = format!("{label} ran past {}s", timeout.as_secs());
            return Err(ToolchainError::Unusable { what }.into());
        };
        if !output.status.success() {
            return Err(crate::files::git_failure(label, &output).into());
        }
        let read = u64::try_from(output.stdout.len()).unwrap_or(u64::MAX);
        self.remaining = self.remaining.saturating_sub(read);
        parse_batch(&output.stdout, label, oids)
    }
}

/// The blobs of a `git cat-file --batch` output.
/// Each of `wanted` must come back.
/// Else comply would judge less.
fn parse_batch(stdout: &[u8], label: &str, wanted: &FxHashSet<String>) -> Result<Blobs> {
    let mut blobs = Blobs::default();
    let mut rest = stdout;
    while !rest.is_empty() {
        let end = rest
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or_else(|| malformed(label, rest))?;
        let (header, tail) = rest.split_at(end);
        let fields: Vec<&[u8]> = header.split(|&byte| byte == b' ').collect();
        if let [oid, b"missing"] = fields.as_slice() {
            let oid = String::from_utf8_lossy(oid);
            let what = format!(
                "{label} found no blob {oid}: the object database lacks it. Run `git fsck`"
            );
            return Err(ToolchainError::Unusable { what }.into());
        }
        let [oid, b"blob", size] = fields.as_slice() else {
            return Err(malformed(label, header).into());
        };
        let size: usize = std::str::from_utf8(size)
            .ok()
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| malformed(label, header))?;
        let body = tail.get(1..).unwrap_or_default();
        let blob = body.get(..size).ok_or_else(|| malformed(label, header))?;
        blobs.insert(String::from_utf8_lossy(oid).into_owned(), blob.to_vec());
        rest = body.get(size.saturating_add(1)..).unwrap_or_default();
    }
    if let Some(oid) = wanted.iter().find(|oid| !blobs.contains_key(*oid)) {
        let what = format!("{label} gave no record for blob {oid}. {GIT_ITSELF}");
        return Err(ToolchainError::Unusable { what }.into());
    }
    Ok(blobs)
}

/// The blobs a snapshot holds, and its loading budget.
#[derive(Debug)]
struct Loaded {
    /// The loaded blobs.
    blobs: Blobs,
    /// Loads the blobs a read misses.
    loader: Loader,
}

/// The index of a staged run, with blobs comply reads.
#[derive(Debug)]
pub(crate) struct Snapshot {
    /// The repository root.
    top: PathBuf,
    /// The working directory relative paths start from.
    cwd: PathBuf,
    /// The index entries.
    entries: Entries,
    /// The loaded blobs; a walk or a read adds more.
    loaded: RwLock<Loaded>,
    /// The directories of the entries, from the root.
    dirs: OnceLock<FxHashSet<PathBuf>>,
}

impl Snapshot {
    /// The staged snapshot of `top`, and the commit's policy changes.
    /// `judged` holds absolute paths; `disk` is what tools read.
    pub(crate) fn load(
        top: &Path,
        entries: Entries,
        judged: &[PathBuf],
        disk: &DiskClosure,
    ) -> Result<(Self, StagedPolicy)> {
        let cwd = std::env::current_dir()
            .and_then(|cwd| cwd.canonicalize())
            .context("comply cannot read its working directory")?;
        let mut loader = Loader::new(top);
        let mut blobs = Blobs::default();
        let policy = StagedPolicy::of(top, &entries, judged, disk, &mut loader, &mut blobs)?;
        let read = entries
            .iter()
            .filter(|(path, _)| crate::config_files::has_role(path, Role::ReadByComply))
            .map(|(_, entry)| entry);
        let judged = judged
            .iter()
            .filter_map(|path| path.strip_prefix(top).ok())
            .filter_map(|path| entries.get(path));
        let wanted: FxHashSet<String> = read
            .chain(judged)
            .filter(|entry| !entry.is_gitlink() && !blobs.contains_key(&entry.oid))
            .map(|entry| entry.oid.clone())
            .collect();
        blobs.extend(loader.load(&wanted)?);
        let snapshot = Self {
            top: top.to_path_buf(),
            cwd,
            entries,
            loaded: RwLock::new(Loaded { blobs, loader }),
            dirs: OnceLock::new(),
        };
        Ok((snapshot, policy))
    }

    /// `path` from the repository root, if it lies inside.
    fn relative(&self, path: &Path) -> Option<PathBuf> {
        let absolute = normalize_lexical(&self.cwd.join(path));
        if let Ok(inside) = absolute.strip_prefix(&self.top) {
            return Some(inside.to_path_buf());
        }
        let dir = absolute.parent()?.canonicalize().ok()?;
        let inside = dir.strip_prefix(&self.top).ok()?;
        Some(inside.join(absolute.file_name()?))
    }

    /// The index blob at `path`, through links inside the index.
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        let Some(mut inside) = self.relative(path) else {
            return std::fs::read(path);
        };
        let shown = || crate::output::path_line(path);
        for hop in 0..LINK_HOPS {
            let Some(entry) = self.entries.get(&inside) else {
                let missing = if hop == 0 {
                    shown()
                } else {
                    let target = crate::output::path_line(&inside);
                    format!("{target}, which {} links to", shown())
                };
                let why = format!("the index holds no file at {missing}");
                return Err(refused(std::io::ErrorKind::NotFound, why));
            };
            // A submodule reads like a directory, as on disk.
            if entry.is_gitlink() {
                let why = format!("{} is a submodule", shown());
                return Err(refused(std::io::ErrorKind::IsADirectory, why));
            }
            let blob = self.blob(entry, &inside)?;
            if !entry.is_link() {
                return Ok(blob);
            }
            let Some(target) = path_of(&blob) else {
                let why = format!("{} names a link target comply cannot read", shown());
                return Err(refused(std::io::ErrorKind::InvalidData, why));
            };
            let dir = inside.parent().map(Path::to_path_buf).unwrap_or_default();
            inside = normalize_lexical(&dir.join(&target));
            let is_escaping = target.is_absolute() || inside.starts_with("..");
            if is_escaping {
                let why = format!("{} links outside the repository", shown());
                return Err(refused(std::io::ErrorKind::InvalidData, why));
            }
        }
        let why = format!("{} links through more than {LINK_HOPS} links", shown());
        Err(refused(std::io::ErrorKind::InvalidData, why))
    }

    /// The blob of `entry`, at `inside`, loaded if missing.
    fn blob(&self, entry: &Entry, inside: &Path) -> std::io::Result<Vec<u8>> {
        let loaded = self.loaded.read().map_err(|_| poisoned())?;
        if let Some(blob) = loaded.blobs.get(&entry.oid) {
            return Ok(blob.clone());
        }
        drop(loaded);
        let mut loaded = self.loaded.write().map_err(|_| poisoned())?;
        let wanted = FxHashSet::from_iter([entry.oid.clone()]);
        let more = loaded.loader.load(&wanted).map_err(|error| {
            let why = format!(
                "comply cannot read {} (blob {}) from the index: {error:#}",
                inside.display(),
                entry.oid
            );
            refused(std::io::ErrorKind::Other, why)
        })?;
        loaded.blobs.extend(more);
        loaded.blobs.get(&entry.oid).cloned().ok_or_else(|| {
            let why = format!(
                "git cat-file gave no blob {} for {}",
                entry.oid,
                inside.display()
            );
            refused(std::io::ErrorKind::Other, why)
        })
    }

    /// Loads the unloaded blobs of `paths`, in one batch.
    fn load_blobs(&self, paths: &[PathBuf]) -> Result<()> {
        let mut loaded = self.loaded.write().map_err(|_| poisoned())?;
        let wanted: FxHashSet<String> = paths
            .iter()
            .filter_map(|path| self.relative(path))
            .filter_map(|inside| self.entries.get(&inside))
            .filter(|entry| entry.is_regular() && !loaded.blobs.contains_key(&entry.oid))
            .map(|entry| entry.oid.clone())
            .collect();
        let more = loaded.loader.load(&wanted)?;
        loaded.blobs.extend(more);
        Ok(())
    }

    /// Whether comply finds a file or link at `path`.
    /// Outside the repository, the disk answers.
    fn holds(&self, path: &Path) -> bool {
        let Some(inside) = self.relative(path) else {
            return path.is_file();
        };
        self.entries
            .get(&inside)
            .is_some_and(|entry| !entry.is_gitlink())
    }

    /// The indexed files under `root`, in `root`'s form.
    /// A masked file the checkout left out counts too.
    fn files_under(&self, root: &Path) -> Option<Vec<PathBuf>> {
        let below = self.relative(&root.join("."))?;
        let mut files: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|(path, entry)| entry.is_regular() && path.starts_with(&below))
            .filter_map(|(path, _)| path.strip_prefix(&below).ok())
            .map(|path| root.join(path))
            .collect();
        files.sort_unstable();
        Some(files)
    }
}

/// The lock on the loaded blobs was poisoned.
fn poisoned() -> std::io::Error {
    std::io::Error::other("a thread panicked while comply loaded the index")
}

/// An I/O error of `kind` carrying the refusal `what`.
/// The run names that cause, not a crash.
fn refused(kind: std::io::ErrorKind, what: String) -> std::io::Error {
    std::io::Error::new(kind, ToolchainError::Unusable { what })
}

/// The snapshot of the staged run, once discovery loaded it.
static STAGED: OnceLock<Snapshot> = OnceLock::new();

/// Makes `snapshot` the source of what comply reads.
/// A process judges one staged index.
pub(crate) fn install(snapshot: Snapshot) -> Result<()> {
    STAGED
        .set(snapshot)
        .map_err(|_| anyhow::anyhow!("comply read the staged index twice"))
}

/// The bytes comply judges at `path`.
/// A staged run reads the index; others read the disk.
pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    match STAGED.get() {
        Some(snapshot) => snapshot.read_loaded(path),
        None => std::fs::read(path),
    }
}

/// The text comply judges at `path`.
/// A found file that fails to read is noted.
pub(crate) fn read_to_string(path: &Path) -> std::io::Result<String> {
    let text = text_at(path);
    if let Err(error) = &text {
        note_unreadable(path, error);
    }
    text
}

/// Appends the text comply judges at `path` to `buf`.
pub(crate) fn read_into(path: &Path, buf: &mut String) -> std::io::Result<()> {
    if STAGED.get().is_none() {
        let mut file = std::fs::File::open(path)?;
        return file.read_to_string(buf).map(drop);
    }
    buf.push_str(&text_at(path)?);
    Ok(())
}

/// Whether comply finds a file at `path`.
pub(crate) fn is_file(path: &Path) -> bool {
    match STAGED.get() {
        Some(snapshot) => snapshot.sees_file(path),
        None => path.is_file(),
    }
}

/// Adds the ignore file lines at `path` to `builder`.
/// Like a walk, it skips lines that fail to parse.
/// Whether a readable file was there.
pub(crate) fn add_ignore_lines(builder: &mut GitignoreBuilder, path: &Path) -> bool {
    if !is_file(path) {
        return false;
    }
    let Ok(text) = read_to_string(path) else {
        return false;
    };
    add_ignore_text(builder, Some(path), text.as_bytes()).is_ok()
}

/// Adds the lines of ignore file `bytes` to `builder`.
/// Only UTF-8 text counts, as a walk reads it.
/// Like a walk, it skips lines that fail to parse.
pub(crate) fn add_ignore_text(
    builder: &mut GitignoreBuilder,
    source: Option<&Path>,
    bytes: &[u8],
) -> std::io::Result<()> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    for line in text.lines() {
        // The `ignore` crate skips such a line too.
        builder.add_line(source.map(Path::to_path_buf), line).ok();
    }
    Ok(())
}

/// Files a staged run walks under `root`, from the index.
/// Also the working directory relative paths start from.
/// `None` outside a staged run, or outside the repository.
pub(crate) fn staged_walk(root: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
    let snapshot = STAGED.get()?;
    Some((snapshot.cwd.clone(), snapshot.files_under(root)?))
}

/// Loads the index blobs of `paths`, for a staged run.
/// A walk calls it with the files it found.
pub(crate) fn load(paths: &[PathBuf]) -> Result<()> {
    match STAGED.get() {
        Some(snapshot) => snapshot.load_blobs(paths),
        None => Ok(()),
    }
}

/// The most unreadable files one staged run records.
const UNREADABLE_FILES: usize = 64;

/// Files a staged run found but could not read.
static UNREADABLE: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());

impl Snapshot {
    /// The blob at `path`, loaded on its first read.
    /// An installed package is read from disk.
    fn read_loaded(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        if self.is_installed(path) {
            return std::fs::read(path);
        }
        let wanted = [path.to_path_buf()];
        self.load_blobs(&wanted).map_err(|error| {
            let why = format!(
                "comply cannot read {} from the index: {error:#}",
                path.display()
            );
            refused(std::io::ErrorKind::Other, why)
        })?;
        self.read(path)
    }

    /// Whether this run finds a file at `path`.
    /// An installed package lives on disk only.
    fn sees_file(&self, path: &Path) -> bool {
        if self.is_installed(path) {
            return path.is_file();
        }
        self.holds(path)
    }

    /// Whether `path` lies in an installed package.
    /// Only the part below the root counts.
    fn is_installed(&self, path: &Path) -> bool {
        let inside = self.relative(path);
        is_package_path(inside.as_deref().unwrap_or(path))
    }

    /// Whether the index holds a directory at `path`.
    /// A submodule reads like a directory, as on disk.
    fn holds_dir(&self, path: &Path) -> bool {
        let Some(inside) = self.relative(path) else {
            return false;
        };
        let dirs = self.dirs.get_or_init(|| {
            let mut dirs = FxHashSet::default();
            for (at, entry) in &self.entries {
                let dir = if entry.is_gitlink() {
                    Some(at.as_path())
                } else {
                    at.parent()
                };
                let above = dir.into_iter().flat_map(Path::ancestors);
                dirs.extend(above.map(Path::to_path_buf));
            }
            dirs
        });
        dirs.contains(&inside)
    }

    /// The indexed paths right under `dir`, in `dir`'s form.
    fn children(&self, dir: &Path) -> Option<Vec<PathBuf>> {
        let inside = self.relative(&dir.join("."))?;
        let mut found: Vec<PathBuf> = self
            .entries
            .keys()
            .filter_map(|at| at.strip_prefix(&inside).ok())
            .filter_map(|below| below.components().next())
            .map(|first| dir.join(first))
            .collect();
        found.sort_unstable();
        found.dedup();
        Some(found)
    }
}

/// The text at `path`, as comply reads it.
fn text_at(path: &Path) -> std::io::Result<String> {
    let bytes = read(path)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// The text at `path`, cut to its first `cap` bytes.
/// The index and the disk give the same prefix.
/// A char the cap splits is left out.
pub(crate) fn read_head(path: &Path, cap: u64) -> std::io::Result<String> {
    let bytes = if is_viewed(path) {
        read(path).inspect_err(|error| note_unreadable(path, error))?
    } else {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(cap)
            .read_to_end(&mut bytes)?;
        bytes
    };
    head_of(bytes, cap)
}

/// The text of `bytes`, cut to their first `cap` bytes.
/// A char the cap splits is left out.
/// Bytes past the cap never fail the read.
fn head_of(mut bytes: Vec<u8>, cap: u64) -> std::io::Result<String> {
    bytes.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
    let complete = match std::str::from_utf8(&bytes) {
        Ok(text) => text.len(),
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        Err(error) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
    };
    bytes.truncate(complete);
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Whether `below` names a path in an installed package.
/// No index holds one, so the disk answers.
pub(crate) fn is_package_path(below: &Path) -> bool {
    below
        .components()
        .any(|part| part.as_os_str() == "node_modules")
}

/// Whether a staged run reads `path` from the index.
/// Installed packages and outside paths stay on disk.
pub(crate) fn is_viewed(path: &Path) -> bool {
    let inside = STAGED.get().and_then(|snapshot| snapshot.relative(path));
    inside.is_some_and(|inside| !is_package_path(&inside))
}

/// Whether comply finds a directory at `path`.
pub(crate) fn is_dir(path: &Path) -> bool {
    match STAGED.get() {
        Some(snapshot) if !snapshot.is_installed(path) => snapshot.holds_dir(path),
        _ => path.is_dir(),
    }
}

/// Whether comply finds a file or directory at `path`.
pub(crate) fn exists(path: &Path) -> bool {
    is_file(path) || is_dir(path)
}

/// The paths right under `dir`, as comply sees them.
/// Outside the repository, a staged run lists the disk.
pub(crate) fn read_dir(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let staged = STAGED.get().filter(|snapshot| !snapshot.is_installed(dir));
    if let Some(found) = staged.and_then(|snapshot| snapshot.children(dir)) {
        return Ok(found);
    }
    let entries = std::fs::read_dir(dir)?;
    Ok(entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect())
}

/// Notes `path`, found in the index but unreadable.
fn note_unreadable(path: &Path, error: &std::io::Error) {
    let is_indexed = STAGED.get().is_some_and(|snapshot| snapshot.holds(path));
    if !is_indexed {
        return;
    }
    let mut found = UNREADABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let is_new = found.iter().all(|(seen, _)| seen != path);
    if is_new && found.len() < UNREADABLE_FILES {
        found.push((path.to_path_buf(), error.to_string()));
    }
}

/// Refuses a staged run that found unreadable files.
/// A rule would have judged them absent.
pub(crate) fn refuse_unreadable() -> Result<()> {
    let found = UNREADABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_, why)) = found.first() else {
        return Ok(());
    };
    let shown: Vec<&Path> = found.iter().map(|(path, _)| path.as_path()).collect();
    let what = format!(
        "comply found these file(s) in the index but could not read them:{}\n\
         The first failed with: {}. Stage them as UTF-8 text, or remove them \
         with `git rm --cached`",
        crate::toolchain::named_paths(&shown, crate::toolchain::NAMED_FILES),
        crate::output::one_line(why)
    );
    Err(ToolchainError::Unusable { what }.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(mode: u32, oid: &str) -> Entry {
        Entry {
            mode,
            oid: oid.to_owned(),
            is_masked: false,
        }
    }

    /// A snapshot of `files`, its blobs loaded, rooted at `top`.
    /// Each file is a path, a mode and its bytes.
    fn snapshot(top: &Path, files: &[(&str, u32, &[u8])]) -> Snapshot {
        let mut entries = Entries::default();
        let mut blobs = Blobs::default();
        for (index, (path, mode, bytes)) in files.iter().enumerate() {
            let oid = format!("oid{index}");
            entries.insert(PathBuf::from(path), entry(*mode, &oid));
            blobs.insert(oid, bytes.to_vec());
        }
        Snapshot {
            top: top.to_path_buf(),
            cwd: top.to_path_buf(),
            entries,
            loaded: RwLock::new(Loaded {
                blobs,
                loader: Loader::new(top),
            }),
            dirs: OnceLock::new(),
        }
    }

    #[test]
    fn a_batch_output_splits_into_blobs() {
        let out = b"aa blob 3\nabc\nbb blob 0\n\n";
        let wanted = FxHashSet::from_iter(["aa".to_owned(), "bb".to_owned()]);
        let blobs = parse_batch(out, "batch", &wanted).expect("parses");
        assert_eq!(blobs.get("aa").map(Vec::as_slice), Some(&b"abc"[..]));
        assert_eq!(blobs.get("bb").map(Vec::as_slice), Some(&b""[..]));
    }

    // A char the cap splits never fails the whole read.
    #[test]
    fn a_disk_head_drops_a_char_the_cap_splits() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, "a\u{e9}").expect("writes");
        assert_eq!(read_head(&path, 2).expect("reads"), "a");
        assert_eq!(read_head(&path, 3).expect("reads"), "a\u{e9}");
    }

    // An indexed read gets the whole blob, then cuts it.
    // Bad bytes past the cap fail neither read.
    #[test]
    fn bad_bytes_past_the_cap_fail_no_head_read() {
        assert_eq!(head_of(b"a\xff".to_vec(), 1).expect("indexed"), "a");
        let dir = tempfile::TempDir::new().expect("a directory");
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, b"a\xff").expect("writes");
        assert_eq!(read_head(&path, 1).expect("on disk"), "a");
    }

    // A blob git cannot load is refused by name.
    // The run never reads as a crash.
    #[test]
    fn a_blob_git_cannot_load_is_refused() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let file = dir.path().join("a.toml");
        let view = snapshot(dir.path(), &[("a.toml", REGULAR_TYPE, b"x")]);
        let missing = entry(REGULAR_TYPE, "0123456789abcdef0123456789abcdef01234567");
        let by_entry = view
            .blob(&missing, Path::new("a.toml"))
            .expect_err("refused");
        view.loaded.write().expect("a lock").blobs.clear();
        let by_path = view.read_loaded(&file).expect_err("refused");
        for error in [by_entry, by_path] {
            let message = crate::failure_message(&error.into());
            assert!(message.starts_with("comply: "), "{message}");
            assert!(!message.contains("crashed unexpectedly"), "{message}");
        }
    }

    // A short batch is refused, never read as fewer blobs.
    #[test]
    fn a_batch_lacking_a_wanted_blob_is_refused() {
        let wanted = FxHashSet::from_iter(["aa".to_owned(), "bb".to_owned()]);
        assert!(parse_batch(b"aa blob 3\nabc\n", "batch", &wanted).is_err());
    }

    // A missing object names the object database, not git.
    #[test]
    fn a_missing_object_names_the_object_database() {
        let wanted = FxHashSet::from_iter(["0123".to_owned()]);
        let refused = parse_batch(b"0123 missing\n", "batch", &wanted);
        let text = format!("{:#}", refused.expect_err("refused"));
        assert!(text.contains("lacks"), "{text}");
        assert!(!text.contains("PATH"), "{text}");
    }

    #[test]
    fn ls_files_and_ls_tree_records_parse() {
        let record = b" 100644 ab 0\tsrc/a.ts";
        let (path, staged, stage) = parse_record(record, Layout::Index, "ls").expect("ok");
        assert_eq!(path, PathBuf::from("src/a.ts"));
        assert_eq!(staged, entry(0o100_644, "ab"));
        assert_eq!(stage, "0");
        let record = b"120000 blob cd\tcomply.toml";
        let (_, link, _) = parse_record(record, Layout::Tree, "ls").expect("ok");
        assert!(link.is_link());
        assert!(parse_record(record, Layout::Index, "ls").is_err());
    }

    #[test]
    fn a_read_follows_links_inside_the_index() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path();
        let view = snapshot(
            top,
            &[
                ("comply.toml", LINK_TYPE, b"config/x.toml"),
                ("config/x.toml", REGULAR_TYPE, b"policy"),
                ("out.toml", LINK_TYPE, b"../elsewhere.toml"),
                ("far.toml", LINK_TYPE, b"../../elsewhere.toml"),
                ("elsewhere.toml", REGULAR_TYPE, b"inside"),
                ("sub", GITLINK_TYPE, b""),
                ("loop", LINK_TYPE, b"loop"),
            ],
        );
        let read = view.read(&top.join("comply.toml")).expect("read");
        assert_eq!(read, b"policy");
        // A relative path starts from the working directory.
        let read = view.read(Path::new("config/../comply.toml")).expect("read");
        assert_eq!(read, b"policy");
        let kind = |path: &str| view.read(&top.join(path)).map_err(|error| error.kind());
        assert_eq!(kind("out.toml"), Err(std::io::ErrorKind::InvalidData));
        assert_eq!(kind("far.toml"), Err(std::io::ErrorKind::InvalidData));
        assert_eq!(kind("sub"), Err(std::io::ErrorKind::IsADirectory));
        assert_eq!(kind("loop"), Err(std::io::ErrorKind::InvalidData));
        assert_eq!(kind("none.toml"), Err(std::io::ErrorKind::NotFound));
    }

    // A second snapshot never gets the first one's directories.
    #[test]
    fn each_snapshot_holds_its_own_directories() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path();
        let first = snapshot(top, &[("a/x", REGULAR_TYPE, b"")]);
        assert!(first.holds_dir(&top.join("a")));
        let second = snapshot(top, &[("b/y", REGULAR_TYPE, b"")]);
        assert!(second.holds_dir(&top.join("b")));
        assert!(!second.holds_dir(&top.join("a")));
    }

    // The walk and the policy decode ignore files alike.
    #[test]
    fn only_utf8_ignore_text_counts() {
        let mut builder = GitignoreBuilder::new("/repo");
        assert!(add_ignore_text(&mut builder, None, b"*.log\n\xff\n").is_err());
        assert!(add_ignore_text(&mut builder, None, b"*.log\n[\n").is_ok());
        let matcher = builder.build().expect("builds");
        let decision = matcher.matched(Path::new("/repo/a.log"), false);
        assert!(decision.is_ignore());
    }

    // A repository under `node_modules` still reads its index.
    #[test]
    fn a_repository_under_node_modules_reads_its_index() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().join("node_modules/app");
        std::fs::create_dir_all(top.join("node_modules/pkg")).expect("created");
        std::fs::write(top.join("a.toml"), "disk").expect("written");
        std::fs::write(top.join("node_modules/pkg/b.toml"), "disk").expect("written");
        let files: [(&str, u32, &[u8]); 2] = [
            ("a.toml", REGULAR_TYPE, b"index"),
            ("c.toml", REGULAR_TYPE, b"index"),
        ];
        let view = snapshot(&top, &files);
        let read = view.read_loaded(&top.join("a.toml")).expect("read");
        assert_eq!(read, b"index");
        assert!(view.sees_file(&top.join("c.toml")));
        let package = top.join("node_modules/pkg/b.toml");
        assert_eq!(view.read_loaded(&package).expect("read"), b"disk");
    }

    #[test]
    fn outside_the_repository_the_disk_answers() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().join("repo");
        let outside = dir.path().join("rust-toolchain.toml");
        std::fs::write(&outside, "disk").expect("written");
        let view = snapshot(
            &top,
            &[
                ("a.ts", REGULAR_TYPE, b"x"),
                ("link.ts", LINK_TYPE, b"a.ts"),
                ("sub", GITLINK_TYPE, b""),
            ],
        );
        assert!(view.holds(&outside));
        assert_eq!(view.read(&outside).expect("read"), b"disk");
        assert!(view.files_under(dir.path()).is_none());
        assert!(view.holds(&top.join("a.ts")));
        assert!(view.holds(&top.join("link.ts")));
        assert!(!view.holds(&top.join("sub")));
        assert!(!view.holds(&top.join("b.ts")));
    }

    // A masked file off the disk is still listed.
    // Its staged bytes are what the commit holds.
    #[test]
    fn a_walk_lists_regular_files_masked_ones_included() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path();
        std::fs::create_dir_all(top.join("web")).expect("created");
        std::fs::write(top.join("web/kept.ts"), "x").expect("written");
        let mut view = snapshot(
            top,
            &[
                ("web/a.ts", REGULAR_TYPE, b"x"),
                ("web/kept.ts", REGULAR_TYPE, b"x"),
                ("web/gone.ts", REGULAR_TYPE, b"x"),
                ("web/link.ts", LINK_TYPE, b"a.ts"),
                ("other/b.ts", REGULAR_TYPE, b"x"),
            ],
        );
        for path in ["web/kept.ts", "web/gone.ts"] {
            if let Some(found) = view.entries.get_mut(Path::new(path)) {
                found.is_masked = true;
            }
        }
        let walked = view.files_under(&top.join("web")).expect("inside");
        let expected = ["web/a.ts", "web/gone.ts", "web/kept.ts"].map(|path| top.join(path));
        assert_eq!(walked, expected);
    }

    /// The manifest the revision tests read.
    const MANIFEST: &str = "a.yaml";
    /// The file a committed link names.
    const TARGET: &str = "target.yaml";

    /// Runs git `args` in `top`; its trimmed stdout.
    /// A hook's `GIT_*` variables never reach it.
    fn git(top: &Path, args: &[&str]) -> String {
        let output = crate::files::test_git()
            .current_dir(top)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A new repository in its own directory.
    fn repository() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().expect("a directory");
        git(dir.path(), &["init", "-q"]);
        dir
    }

    /// Writes `files` under `top` and commits them all.
    /// Returns the new commit's sha.
    fn commit(top: &Path, files: &[(&str, &str)]) -> String {
        for (path, text) in files {
            std::fs::write(top.join(path), text).expect("written");
        }
        git(top, &["add", "-A"]);
        git(top, &["commit", "-q", "-m", "change"]);
        git(top, &["rev-parse", "HEAD"])
    }

    /// Whether `path` is a YAML manifest.
    fn is_yaml(path: &Path) -> bool {
        path.extension().is_some_and(|ext| ext == "yaml")
    }

    /// The YAML files `rev` holds in `top`.
    fn read(top: &Path, rev: &str) -> RevisionFiles {
        revision_files(top, rev, is_yaml).expect("read")
    }

    /// `files` as a revision read returns them.
    fn owned(files: &[(&str, &str)]) -> RevisionFiles {
        let pair = |(path, text): &(&str, &str)| (PathBuf::from(path), text.as_bytes().to_vec());
        files.iter().map(pair).collect()
    }

    #[test]
    fn a_revision_read_ignores_the_disk() {
        let dir = repository();
        let top = dir.path();
        let files = [(MANIFEST, "kind: Service"), ("b.yaml", "kind: Pod")];
        commit(top, &[files[0], files[1], ("notes.txt", "notes")]);
        std::fs::write(top.join(MANIFEST), "kind: Job").expect("written");
        std::fs::remove_file(top.join("b.yaml")).expect("removed");
        assert_eq!(read(top, "HEAD"), owned(&files));
    }

    #[test]
    fn head_and_a_range_start_read_their_own_bytes() {
        // The index holds a third version; the disk a fourth.
        let dir = repository();
        let top = dir.path();
        let start = commit(top, &[(MANIFEST, "replicas: 1")]);
        commit(top, &[(MANIFEST, "replicas: 2")]);
        std::fs::write(top.join(MANIFEST), "replicas: 3").expect("written");
        git(top, &["add", MANIFEST]);
        std::fs::write(top.join(MANIFEST), "replicas: 4").expect("written");
        assert_eq!(read(top, "HEAD"), owned(&[(MANIFEST, "replicas: 2")]));
        assert_eq!(read(top, &start), owned(&[(MANIFEST, "replicas: 1")]));
        let staged = index_files(top, is_yaml).expect("read");
        assert_eq!(staged, owned(&[(MANIFEST, "replicas: 3")]));
    }

    #[test]
    fn a_link_gives_its_text_and_a_submodule_is_skipped() {
        let dir = repository();
        let top = dir.path();
        let sha = commit(top, &[(TARGET, "kind: Pod")]);
        let link_text_dir = tempfile::TempDir::new().expect("a directory");
        let text = link_text_dir.path().join("link");
        std::fs::write(&text, TARGET).expect("written");
        let blob = git(top, &["hash-object", "-w", &text.to_string_lossy()]);
        let link = format!("120000,{blob},link.yaml");
        let module = format!("160000,{sha},sub.yaml");
        git(top, &["update-index", "--add", "--cacheinfo", &link]);
        git(top, &["update-index", "--add", "--cacheinfo", &module]);
        git(top, &["commit", "-q", "-m", "entries"]);
        let expected = [("link.yaml", TARGET), (TARGET, "kind: Pod")];
        assert_eq!(read(top, "HEAD"), owned(&expected));
    }

    #[test]
    fn a_read_past_a_cap_is_refused() {
        let dir = repository();
        let top = dir.path();
        let sha = commit(top, &[(MANIFEST, "kind: Pod"), ("b.yaml", "kind: Job")]);
        let refusal = |caps: Caps| match read_revision(top, &sha, is_yaml, caps) {
            Ok(files) => format!("read {} files", files.len()),
            Err(error) => error.to_string(),
        };
        let files = refusal(Caps {
            files: 1,
            bytes: BLOB_BYTES,
        });
        let is_file_cap = files.contains(&sha) && files.contains("caps of 1 files");
        assert!(is_file_cap, "{files}");
        let bytes = refusal(Caps { files: 2, bytes: 4 });
        let is_byte_cap = bytes.contains(&sha) && bytes.contains("and 4 bytes");
        assert!(is_byte_cap, "{bytes}");
    }
}
