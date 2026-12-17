//! Per-file data of the project-wide passes (import index, duplicate
//! detectors): every file is read and parsed once, whichever passes want it,
//! and a pass's data can be kept between runs.
//!
//! A cache hit needs the same file identity, content, binary and config.
//! An unreadable or foreign cache counts as empty.
//!
//! Disk policy: each binary keeps its own file per pass, so binaries never
//! evict each other; a write keeps the [`KEPT_FILES_PER_PASS`] most recently
//! used files of its pass and, once per run, evicts other projects' dirs (see
//! [`EVICTION`]). A cold measurement runs with `XDG_CACHE_HOME` set to an
//! empty dir.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once, OnceLock};
use std::time::{Duration, SystemTime};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHasher};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tree_sitter::Parser;

use crate::config::Config;
use crate::diagnostic::Diagnostic;
use crate::files::{Language, SourceFile};
use crate::parsing::SharedParse;

/// Rewrite once more than 1/8 of the files missed.
/// A rewrite costs about a quarter of a full re-parse.
const REWRITE_MISS_DIVISOR: usize = 8;

/// Cache files kept per pass in a project dir: the running binary's and the
/// last other binary's (a release build beside a dev build).
const KEPT_FILES_PER_PASS: usize = 2;

/// Names the canonical project root inside its cache dir, so a dir whose
/// project is gone can be evicted.
const ROOT_MARKER: &str = "root";

const EVICTION: Eviction = Eviction {
    age_max: Duration::from_secs(14 * 24 * 60 * 60),
    idle_min: Duration::from_secs(60 * 60),
    total_bytes_max: 2 * 1024 * 1024 * 1024,
};

/// When the first cache write of a run deletes other projects' cache dirs.
struct Eviction {
    /// A dir unused for longer is deleted.
    age_max: Duration,
    /// Over budget, only dirs unused for longer are deleted: a younger one
    /// may belong to a concurrent run.
    idle_min: Duration,
    /// Every project's cache together, the current one included.
    total_bytes_max: u64,
}

/// Spelled path → canonical path, for every file whose canonicalize succeeds.
pub type CanonicalPaths = FxHashMap<PathBuf, PathBuf>;

#[must_use]
pub fn canonicalize_all(files: &[&SourceFile]) -> CanonicalPaths {
    files
        .par_iter()
        .filter_map(|file| {
            let canonical = std::fs::canonicalize(&file.path).ok()?;
            Some((file.path.clone(), canonical))
        })
        .collect()
}

/// Where the cached pass data of one project lives.
#[derive(Clone)]
pub struct CacheDir {
    dir: PathBuf,
    /// Canonical project root: cache keys are relative to it, so every cwd
    /// and every spelling of a project file shares one entry.
    root: PathBuf,
    /// Identity of the running binary: its files never serve another binary.
    stamp: u64,
    /// Shared by every pass of the run: other projects' dirs are evicted once.
    eviction: Arc<Once>,
}

impl CacheDir {
    /// The cache of the project rooted at `root`, created on demand.
    #[must_use]
    pub fn for_project(root: &Path) -> Option<Self> {
        let root = std::fs::canonicalize(root).ok()?;
        let dir = crate::clippy::config_writer::user_cache_dir()
            .join("comply/cross-file")
            .join(format!("{:016x}", fx_hash(&root)));
        std::fs::create_dir_all(&dir).ok()?;
        // Written right away: an empty dir looks stale to a concurrent eviction.
        let marker = dir.join(ROOT_MARKER);
        if !marker.exists() {
            // Best effort: a dir without its marker only ages out.
            write_atomic(&marker, root.as_os_str().as_encoded_bytes()).ok();
        }
        Some(Self {
            dir,
            root,
            stamp: binary_stamp()?,
            eviction: Arc::new(Once::new()),
        })
    }

    fn pass_file(&self, pass: &str, config_key: u64) -> PathBuf {
        self.dir
            .join(format!("{pass}-{config_key:016x}-{:016x}.bin", self.stamp))
    }
}

/// One project-wide pass fed by `prepass`.
pub trait Consumer: Sync {
    /// The files this pass wants, in its own order and spelling.
    fn files(&self) -> &[&SourceFile];
    /// Called once per readable file of `files()`, with its position.
    fn visit(&self, pos: usize, file: &mut FileVisit<'_>);
}

/// One readable file, as `prepass` hands it to each pass that wants it.
pub struct FileVisit<'a> {
    source: &'a Arc<str>,
    pub shared: SharedParse<'a>,
    canonical: Option<&'a Path>,
    hash: Option<u64>,
}

impl FileVisit<'_> {
    fn content_hash(&mut self) -> u64 {
        *self.hash.get_or_insert_with(|| fx_hash(&**self.source))
    }
}

/// Read and parse each file once for every consumer that wants it.
///
/// A file reached under several spellings is one physical file when its
/// canonical path is in `canonical`. Each consumer still sees its own spelling.
pub fn prepass(consumers: &[&dyn Consumer], canonical: &CanonicalPaths) {
    // The language is part of the identity: it picks the grammar.
    let mut groups: FxHashMap<(&Path, Language), Vec<(usize, usize)>> = FxHashMap::default();
    for (consumer_idx, consumer) in consumers.iter().enumerate() {
        for (pos, file) in consumer.files().iter().enumerate() {
            let identity = canonical
                .get(&file.path)
                .map_or(file.path.as_path(), PathBuf::as_path);
            groups
                .entry((identity, file.language))
                .or_default()
                .push((consumer_idx, pos));
        }
    }
    let groups: Vec<Vec<(usize, usize)>> = groups.into_values().collect();
    groups
        .par_iter()
        .for_each_init(Parser::new, |parser, slots| {
            let (first_consumer, first_pos) = slots[0];
            let first = consumers[first_consumer].files()[first_pos];
            let Ok(source) = std::fs::read_to_string(&first.path) else {
                return;
            };
            let source: Arc<str> = Arc::from(source);
            let mut file = FileVisit {
                source: &source,
                shared: SharedParse::new(parser, first.language, &source),
                canonical: canonical.get(&first.path).map(PathBuf::as_path),
                hash: None,
            };
            for &(consumer_idx, pos) in slots {
                consumers[consumer_idx].visit(pos, &mut file);
            }
        });
}

/// Per-file `extract` data of one pass, cached per file under a `CacheDir`.
/// A file unchanged since the last write skips `extract`.
pub struct PerFile<'f, T> {
    files: Vec<&'f SourceFile>,
    cache: Option<Cache<T>>,
    slots: Vec<OnceLock<Slot<T>>>,
}

struct Slot<T> {
    source: Arc<str>,
    data: T,
    /// Key and content hash, when cached.
    entry: Option<(PathBuf, u64)>,
    extracted: bool,
}

struct Cache<T> {
    cache_dir: CacheDir,
    pass: String,
    path: PathBuf,
    entries: FxHashMap<PathBuf, (u64, T)>,
}

impl<'f, T> PerFile<'f, T>
where
    T: Default + Clone + Serialize + DeserializeOwned + Send + Sync,
{
    pub fn new(
        files: Vec<&'f SourceFile>,
        cache_dir: Option<&CacheDir>,
        pass: &str,
        config: impl Hash,
    ) -> Self {
        let config_key = fx_hash(config);
        let cache = cache_dir.map(|cache_dir| {
            let path = cache_dir.pass_file(pass, config_key);
            Cache {
                entries: read_cache(&path, cache_dir.stamp),
                cache_dir: cache_dir.clone(),
                pass: pass.to_owned(),
                path,
            }
        });
        let slots = std::iter::repeat_with(OnceLock::new)
            .take(files.len())
            .collect();
        Self {
            files,
            cache,
            slots,
        }
    }

    #[must_use]
    pub fn files(&self) -> &[&'f SourceFile] {
        &self.files
    }

    /// Record the data of `self.files()[pos]`: cached, or fresh from `extract`.
    pub fn visit(
        &self,
        pos: usize,
        file: &mut FileVisit<'_>,
        extract: impl FnOnce(&SourceFile, &mut SharedParse<'_>) -> T,
    ) {
        let spelled = self.files[pos];
        let entry = self
            .cache
            .as_ref()
            .map(|cache| (cache.key(spelled, file.canonical), file.content_hash()));
        let hit = self
            .cache
            .as_ref()
            .zip(entry.as_ref())
            .and_then(|(cache, (key, hash))| {
                cache
                    .entries
                    .get(key)
                    .filter(|(cached_hash, _)| cached_hash == hash)
            });
        let (data, extracted) = match hit {
            Some((_, cached)) => (cached.clone(), false),
            None => (extract(spelled, &mut file.shared), true),
        };
        let slot = Slot {
            source: Arc::clone(file.source),
            data,
            entry,
            extracted,
        };
        assert!(
            self.slots[pos].set(slot).is_ok(),
            "prepass visits each position once"
        );
    }

    /// Each file's source with its data, in `files()` order.
    /// An unreadable file yields an empty source and `T::default()`.
    #[must_use]
    pub fn finish(self) -> Vec<(Arc<str>, T)> {
        let slots: Vec<Option<Slot<T>>> =
            self.slots.into_iter().map(OnceLock::into_inner).collect();
        if let Some(cache) = &self.cache {
            let misses = slots.iter().flatten().filter(|slot| slot.extracted).count();
            if misses.saturating_mul(REWRITE_MISS_DIVISOR) > self.files.len() {
                let entries: Vec<(&Path, u64, &T)> = slots
                    .iter()
                    .flatten()
                    .filter_map(|slot| {
                        let (key, hash) = slot.entry.as_ref()?;
                        Some((key.as_path(), *hash, &slot.data))
                    })
                    .collect();
                let cache_dir = &cache.cache_dir;
                // A failed write only leaves the next run cold.
                write_cache(&cache.path, &(cache_dir.stamp, entries)).ok();
                prune_pass_files(&cache_dir.dir, &cache.pass);
                cache_dir
                    .eviction
                    .call_once(|| evict_siblings(&cache_dir.dir, SystemTime::now(), &EVICTION));
            }
        }
        let empty: Arc<str> = Arc::from("");
        slots
            .into_iter()
            .map(|slot| match slot {
                Some(slot) => (slot.source, slot.data),
                None => (Arc::clone(&empty), T::default()),
            })
            .collect()
    }
}

impl<T> Cache<T> {
    /// The root-relative canonical path, under the spelled file name: the
    /// name is the only spelling an extractor reads (minified and lockfile
    /// checks), so a symlink with another name never reuses this entry.
    fn key(&self, spelled: &SourceFile, canonical: Option<&Path>) -> PathBuf {
        let identity = canonical.map_or(spelled.path.as_path(), |canonical| {
            canonical
                .strip_prefix(&self.cache_dir.root)
                .unwrap_or(canonical)
        });
        match spelled.path.file_name() {
            Some(name) => identity.with_file_name(name),
            None => identity.to_path_buf(),
        }
    }
}

/// A duplicate detector: a `prepass` consumer that reports once every file
/// is in.
pub trait Detector<'f>: Consumer + Sized {
    /// A duplicate shared with `reference` reports on the `files` side.
    fn new(
        files: &[&'f SourceFile],
        reference: &[&'f SourceFile],
        config: &Config,
        cache_dir: Option<&CacheDir>,
    ) -> Self;

    fn finish(self) -> Vec<Diagnostic>;
}

/// Run one detector on its own, outside the pipeline's shared prepass.
#[must_use]
pub fn lint_files<'f, D: Detector<'f>>(
    files: &[&'f SourceFile],
    reference: &[&'f SourceFile],
    config: &Config,
    cache_dir: Option<&CacheDir>,
) -> Vec<Diagnostic> {
    let detector = D::new(files, reference, config, cache_dir);
    prepass_one(&detector, cache_dir);
    detector.finish()
}

/// `prepass` for a pass run on its own. Only a cached pass needs canonical
/// identities: an uncached one reads each spelling.
pub fn prepass_one(consumer: &dyn Consumer, cache_dir: Option<&CacheDir>) {
    let canonical = if cache_dir.is_some() {
        canonicalize_all(consumer.files())
    } else {
        CanonicalPaths::default()
    };
    prepass(&[consumer], &canonical);
}

/// Identity of the running binary, from its size and mtime.
fn binary_stamp() -> Option<u64> {
    let meta = std::env::current_exe().ok()?.metadata().ok()?;
    let mut hasher = FxHasher::default();
    meta.len().hash(&mut hasher);
    meta.modified().ok()?.hash(&mut hasher);
    Some(hasher.finish())
}

fn fx_hash(value: impl Hash) -> u64 {
    let mut hasher = FxHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

fn read_cache<T: DeserializeOwned>(path: &Path, stamp: u64) -> FxHashMap<PathBuf, (u64, T)> {
    let Ok(bytes) = std::fs::read(path) else {
        return FxHashMap::default();
    };
    match bincode::deserialize::<(u64, Vec<(PathBuf, u64, T)>)>(&bytes) {
        Ok((cached_stamp, entries)) if cached_stamp == stamp => {
            // A run that only hits never rewrites: keep the dir young for eviction.
            if let Ok(file) = std::fs::File::options().append(true).open(path) {
                // Best effort: a failure only lets the dir age out sooner.
                file.set_modified(SystemTime::now()).ok();
            }
            entries
                .into_iter()
                .map(|(file, hash, data)| (file, (hash, data)))
                .collect()
        }
        _ => FxHashMap::default(),
    }
}

fn write_cache(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let bytes = bincode::serialize(value).map_err(std::io::Error::other)?;
    write_atomic(path, &bytes)
}

/// Renamed into place: readers never see half a file.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut staging = tempfile::NamedTempFile::new_in(dir)?;
    staging.write_all(bytes)?;
    staging.persist(path)?;
    Ok(())
}

/// The two shapes of a cache file name.
#[derive(Debug, PartialEq, Eq)]
enum CacheFileName<'a> {
    /// `{pass}-{config:016x}-{stamp:016x}.bin`
    Stamped { pass: &'a str },
    /// `{pass}-{config:016x}.bin`: one file shared by every binary.
    Legacy { pass: &'a str },
}

impl<'a> CacheFileName<'a> {
    fn parse(name: &'a str) -> Option<Self> {
        let is_key = |part: &str| part.len() == 16 && part.bytes().all(|b| b.is_ascii_hexdigit());
        let (rest, last) = name.strip_suffix(".bin")?.rsplit_once('-')?;
        if !is_key(last) {
            return None;
        }
        Some(match rest.rsplit_once('-') {
            Some((pass, config)) if is_key(config) => Self::Stamped { pass },
            _ => Self::Legacy { pass: rest },
        })
    }
}

/// Best effort: keep the [`KEPT_FILES_PER_PASS`] most recently used stamped
/// files of `pass` in `dir` (a read refreshes the mtime) and delete the rest,
/// stale config keys and legacy names included. Unlinking a file another run
/// is reading leaves its open handle valid.
fn prune_pass_files(dir: &Path, pass: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut stamped: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        match name.to_str().and_then(CacheFileName::parse) {
            Some(CacheFileName::Stamped { pass: p }) if p == pass => {
                let modified = entry.metadata().and_then(|meta| meta.modified());
                stamped.push((modified.unwrap_or(SystemTime::UNIX_EPOCH), entry.path()));
            }
            Some(CacheFileName::Legacy { pass: p }) if p == pass => {
                std::fs::remove_file(entry.path()).ok();
            }
            _ => {}
        }
    }
    stamped.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in stamped.into_iter().skip(KEPT_FILES_PER_PASS) {
        std::fs::remove_file(path).ok();
    }
}

/// What eviction needs to know about one project cache dir.
struct DirUsage {
    dir: PathBuf,
    /// `None` for an empty dir.
    newest: Option<SystemTime>,
    bytes: u64,
    /// `None` for a dir written before the marker existed or whose root is
    /// not UTF-8: such a dir only ages out.
    root: Option<PathBuf>,
}

impl DirUsage {
    fn of(dir: PathBuf) -> Self {
        let mut newest = None;
        let mut bytes = 0_u64;
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            bytes = bytes.saturating_add(meta.len());
            newest = newest.max(meta.modified().ok());
        }
        let root = std::fs::read(dir.join(ROOT_MARKER))
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok())
            .map(PathBuf::from);
        Self {
            dir,
            newest,
            bytes,
            root,
        }
    }

    fn idle(&self, now: SystemTime) -> Option<Duration> {
        self.newest
            .map(|modified| now.duration_since(modified).unwrap_or_default())
    }
}

/// Best effort: delete the other project cache dirs unused for
/// `policy.age_max` or whose project root is provably gone (a root that cannot
/// be stat'ed, e.g. outside a sandbox, is kept), then the least recently
/// used ones idle for `policy.idle_min` while every dir together exceeds
/// `policy.total_bytes_max`. `current` is never deleted. A concurrent reader
/// keeps its open file; a concurrent writer's rename fails and only leaves its
/// next run cold.
fn evict_siblings(current: &Path, now: SystemTime, policy: &Eviction) {
    let Some(parent) = current.parent() else {
        return;
    };
    let Ok(siblings) = std::fs::read_dir(parent) else {
        return;
    };
    let mut total_bytes = 0_u64;
    let mut kept: Vec<DirUsage> = Vec::new();
    for sibling in siblings.flatten() {
        let dir = sibling.path();
        if !dir.is_dir() {
            continue;
        }
        let usage = DirUsage::of(dir);
        if usage.dir == current {
            total_bytes = total_bytes.saturating_add(usage.bytes);
            continue;
        }
        let is_stale = usage.idle(now).is_none_or(|idle| idle > policy.age_max)
            || usage
                .root
                .as_deref()
                .is_some_and(|root| matches!(root.try_exists(), Ok(false)));
        if is_stale {
            // Best effort: a dir that survives goes in a later run.
            std::fs::remove_dir_all(&usage.dir).ok();
            continue;
        }
        total_bytes = total_bytes.saturating_add(usage.bytes);
        kept.push(usage);
    }
    kept.sort_by_key(|usage| usage.newest);
    for usage in kept {
        if total_bytes <= policy.total_bytes_max
            || usage.idle(now).is_none_or(|idle| idle < policy.idle_min)
        {
            break;
        }
        if std::fs::remove_dir_all(&usage.dir).is_ok() {
            total_bytes = total_bytes.saturating_sub(usage.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A cache dir under `parent` for the project at `root`, as `binary` wrote it.
    fn test_cache_dir(parent: &Path, root: &Path, binary: u64) -> CacheDir {
        let dir = parent.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        CacheDir {
            dir,
            root: std::fs::canonicalize(root).unwrap(),
            stamp: binary,
            eviction: Arc::new(Once::new()),
        }
    }

    fn set_mtime(path: &Path, modified: SystemTime) {
        std::fs::File::options()
            .append(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    fn source_file(path: impl Into<PathBuf>) -> SourceFile {
        let path = path.into();
        SourceFile {
            language: Language::from_path(&path).expect("fixture has a known language"),
            path,
        }
    }

    /// Records every spelling it is handed and whether the tree was shared.
    struct Recorder<'f> {
        files: Vec<&'f SourceFile>,
        seen: std::sync::Mutex<Vec<(PathBuf, usize)>>,
    }

    impl Consumer for Recorder<'_> {
        fn files(&self) -> &[&SourceFile] {
            &self.files
        }
        fn visit(&self, pos: usize, file: &mut FileVisit<'_>) {
            let root_id = file.shared.tree().map(|tree| tree.root_node().id());
            self.seen
                .lock()
                .unwrap()
                .push((self.files[pos].path.clone(), root_id.unwrap_or_default()));
        }
    }

    /// Records each file whose tree an earlier consumer of the prepass parsed.
    struct ParseProbe<'f> {
        files: Vec<&'f SourceFile>,
        parsed: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl Consumer for ParseProbe<'_> {
        fn files(&self) -> &[&SourceFile] {
            &self.files
        }
        fn visit(&self, pos: usize, file: &mut FileVisit<'_>) {
            if file.shared.has_parsed() {
                self.parsed
                    .lock()
                    .unwrap()
                    .push(self.files[pos].path.clone());
            }
        }
    }

    struct Single<'f, T, F> {
        per_file: PerFile<'f, T>,
        extract: F,
    }

    impl<T, F> Consumer for Single<'_, T, F>
    where
        T: Default + Clone + Serialize + DeserializeOwned + Send + Sync,
        F: Fn(&SourceFile, &mut SharedParse<'_>) -> T + Sync,
    {
        fn files(&self) -> &[&SourceFile] {
            self.per_file.files()
        }
        fn visit(&self, pos: usize, file: &mut FileVisit<'_>) {
            self.per_file.visit(pos, file, &self.extract);
        }
    }

    fn extract_per_file<T>(
        files: &[&SourceFile],
        cache_dir: Option<&CacheDir>,
        extract: impl Fn(&SourceFile, &mut SharedParse<'_>) -> T + Sync,
    ) -> Vec<(Arc<str>, T)>
    where
        T: Default + Clone + Serialize + DeserializeOwned + Send + Sync,
    {
        let single = Single {
            per_file: PerFile::new(files.to_vec(), cache_dir, "test", ()),
            extract,
        };
        prepass_one(&single, cache_dir);
        single.per_file.finish()
    }

    #[test]
    fn union_reads_and_parses_a_file_once_under_two_spellings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.rs"), "fn a() {}").unwrap();
        let absolute = source_file(dir.path().join("sub/a.rs"));
        let dotted = source_file(dir.path().join("sub/../sub/a.rs"));
        let first = Recorder {
            files: vec![&dotted],
            seen: std::sync::Mutex::default(),
        };
        let second = Recorder {
            files: vec![&absolute],
            seen: std::sync::Mutex::default(),
        };
        let canonical = canonicalize_all(&[&dotted, &absolute]);
        prepass(&[&first, &second], &canonical);

        let first_seen = first.seen.into_inner().unwrap();
        let second_seen = second.seen.into_inner().unwrap();
        assert_eq!(first_seen.len(), 1);
        assert_eq!(second_seen.len(), 1);
        assert_eq!(first_seen[0].0, dotted.path, "own spelling");
        assert_eq!(second_seen[0].0, absolute.path, "own spelling");
        assert_eq!(first_seen[0].1, second_seen[0].1, "one shared tree");
    }

    #[test]
    fn cache_hits_across_spellings_of_one_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}").unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let cache_dir = test_cache_dir(cache_root.path(), dir.path(), 1);
        let calls = AtomicUsize::new(0);
        let extract = |_: &SourceFile, shared: &mut SharedParse<'_>| {
            calls.fetch_add(1, Ordering::Relaxed);
            shared.source().len()
        };

        let absolute = source_file(dir.path().join("src/a.rs"));
        let dotted = source_file(dir.path().join("src/../src/a.rs"));
        let cold = extract_per_file(&[&absolute], Some(&cache_dir), extract);
        let warm = extract_per_file(&[&dotted], Some(&cache_dir), extract);

        assert_eq!(calls.load(Ordering::Relaxed), 1, "second spelling hits");
        assert_eq!(cold[0].1, 9);
        assert_eq!(warm[0].1, 9);
        assert_eq!(&*warm[0].0, "fn a() {}");
    }

    #[test]
    fn unreadable_file_yields_empty_source_and_default() {
        let missing = source_file("/nonexistent/comply/a.rs");
        let out = extract_per_file(&[&missing], None, |_, _| 7_usize);
        assert_eq!(out.len(), 1);
        assert_eq!(&*out[0].0, "");
        assert_eq!(out[0].1, 0);
    }

    #[test]
    fn each_binary_keeps_its_own_cache_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        let file = source_file(dir.path().join("a.rs"));
        let cache_root = tempfile::tempdir().unwrap();
        let calls = AtomicUsize::new(0);
        let extract = |_: &SourceFile, shared: &mut SharedParse<'_>| {
            calls.fetch_add(1, Ordering::Relaxed);
            shared.source().len()
        };
        let [first, second, third] =
            [1, 2, 3].map(|binary| test_cache_dir(cache_root.path(), dir.path(), binary));
        let cache_files = || {
            let mut names: Vec<String> = std::fs::read_dir(&first.dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let config_key = fx_hash(());
        let name = |binary: u64| format!("test-{config_key:016x}-{binary:016x}.bin");

        extract_per_file(&[&file], Some(&first), extract);
        extract_per_file(&[&file], Some(&second), extract);
        extract_per_file(&[&file], Some(&first), extract);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "the first binary still hits"
        );
        assert_eq!(cache_files(), [name(1), name(2)]);

        extract_per_file(&[&file], Some(&third), extract);
        assert_eq!(
            cache_files(),
            [name(1), name(3)],
            "the least recently used binary's file goes"
        );
    }

    #[test]
    fn prune_keeps_the_newest_files_of_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let key = "00000000000000aa";
        let names = [
            (format!("a-{key}-0000000000000001.bin"), 3),
            (format!("a-{key}-0000000000000002.bin"), 1),
            (format!("a-{key}-0000000000000003.bin"), 2),
            (format!("a-{key}.bin"), 0),
            (format!("a-b-{key}-0000000000000001.bin"), 9),
            (ROOT_MARKER.to_owned(), 9),
        ];
        for (name, age_hours) in &names {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            set_mtime(&path, now - Duration::from_secs(age_hours * 60 * 60));
        }

        prune_pass_files(dir.path(), "a");

        let left: Vec<bool> = names
            .iter()
            .map(|(name, _)| dir.path().join(name).exists())
            .collect();
        assert_eq!(
            left,
            [false, true, true, false, true, true],
            "two newest of `a` stay; legacy `a`, other passes and the marker untouched"
        );
    }

    #[test]
    fn eviction_deletes_only_stale_siblings() {
        let parent = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let dir = parent.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("pass.bin"), b"x").unwrap();
            dir
        };
        let current = make("current");
        let fresh = make("fresh");
        let stale = make("stale");
        let now = SystemTime::now() + Duration::from_secs(10 * 24 * 60 * 60);
        // `stale` was last written 20 days before `now`, the others 10.
        let stale_time = now - Duration::from_secs(20 * 24 * 60 * 60);
        set_mtime(&stale.join("pass.bin"), stale_time);
        set_mtime(&current.join("pass.bin"), stale_time);

        evict_siblings(&current, now, &EVICTION);

        assert!(current.exists(), "never the current dir");
        assert!(fresh.exists());
        assert!(!stale.exists());
    }

    #[test]
    fn eviction_deletes_siblings_whose_project_is_gone() {
        let parent = tempfile::tempdir().unwrap();
        let live_root = tempfile::tempdir().unwrap();
        let gone_root = tempfile::tempdir().unwrap().path().to_path_buf();
        let make = |name: &str, root: &Path| {
            let dir = parent.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(ROOT_MARKER), root.as_os_str().as_encoded_bytes()).unwrap();
            dir
        };
        let current = make("current", &gone_root);
        let live = make("live", live_root.path());
        let gone = make("gone", &gone_root);

        evict_siblings(&current, SystemTime::now(), &EVICTION);

        assert!(current.exists(), "never the current dir");
        assert!(live.exists());
        assert!(!gone.exists());
    }

    #[cfg(unix)]
    #[test]
    fn eviction_keeps_siblings_whose_project_cannot_be_stated() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let locked = tempfile::tempdir().unwrap();
        let hidden_root = locked.path().join("project");
        std::fs::create_dir(&hidden_root).unwrap();
        let make = |name: &str, root: &Path| {
            let dir = parent.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(ROOT_MARKER), root.as_os_str().as_encoded_bytes()).unwrap();
            dir
        };
        let current = make("current", &hidden_root);
        let hidden = make("hidden", &hidden_root);
        let set_mode = |mode| {
            std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o000);
        let is_unreadable = hidden_root.try_exists().is_err();

        evict_siblings(&current, SystemTime::now(), &EVICTION);

        set_mode(0o700);
        assert!(is_unreadable, "the sandboxed root must fail to stat");
        assert!(hidden.exists(), "a root that cannot be stat'ed is not gone");
    }

    #[test]
    fn eviction_over_budget_deletes_least_recently_used_idle_siblings() {
        let parent = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let make = |name: &str, idle_mins: u64| {
            let dir = parent.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("pass.bin"), [0; 100]).unwrap();
            set_mtime(
                &dir.join("pass.bin"),
                now - Duration::from_secs(idle_mins * 60),
            );
            dir
        };
        let current = make("current", 600);
        let oldest = make("oldest", 180);
        let older = make("older", 120);
        let young = make("young", 10);
        let policy = Eviction {
            total_bytes_max: 150,
            ..EVICTION
        };

        evict_siblings(&current, now, &policy);

        assert!(current.exists(), "never the current dir");
        assert!(!oldest.exists());
        assert!(!older.exists());
        assert!(
            young.exists(),
            "a dir used within the hour may be a live run's"
        );
    }

    /// Shared by every fixture file so each detector has something to report.
    const SHARED_TS: &str = "\
// Defaults derived from the canonical schema so a change to `statut` / `sort`
// / a new filter default stays in sync; `pageSize` overridden to the
// admin-list bound (one fixed page covers the fixed network set).
export function cellToString(cell: unknown): string {
  if (typeof cell === \"string\") return cell;
  if (typeof cell === \"number\" || typeof cell === \"boolean\") return String(cell);
  return \"\";
}
";

    const SHARED_RS: &str = "\
/// Write an Rgba32FImage assuming the writer is already buffered so in most
/// cases you should wrap your writer inside a BufWriter for the best throughput.
pub fn cell_to_string(cell: Option<&str>, fallback: &str, width: usize) -> String {
    let text = cell.unwrap_or(fallback);
    let padded = format!(\"{text:>width$}\");
    padded.trim_end().to_owned()
}
";

    fn ts_block(n: usize) -> String {
        (1..=n)
            .map(|i| format!("const value_{i} = computeExpensive({i}, \"param_{i}\");\n"))
            .collect()
    }

    fn rs_block(n: usize) -> String {
        let body: String = (1..=n)
            .map(|i| format!("    let value_{i} = compute_expensive({i}, \"param_{i}\");\n"))
            .collect();
        format!("pub fn run() {{\n{body}}}\n")
    }

    fn diagnostic_keys(diags: &[crate::diagnostic::Diagnostic]) -> Vec<String> {
        let mut keys: Vec<String> = diags
            .iter()
            .map(|d| {
                format!(
                    "{}:{}:{} {}",
                    d.path.display(),
                    d.line,
                    d.rule_id,
                    d.message
                )
            })
            .collect();
        keys.sort();
        keys
    }

    fn index_view(index: &crate::project::import_index::ImportIndex) -> Vec<String> {
        let mut paths: Vec<&Path> = index.indexed_paths().collect();
        paths.sort();
        let mut view: Vec<String> = paths
            .iter()
            .map(|path| {
                format!(
                    "{} exports={:?} imports={:?}",
                    path.display(),
                    index.get_exports(path),
                    index.get_imports(path)
                )
            })
            .collect();
        view.push(format!("cycles={:?}", index.cycles()));
        view
    }

    #[test]
    fn import_index_reuses_cached_extracts_across_runs() {
        use crate::project::import_index::{ImportIndex, IndexPass};

        let dir = tempfile::tempdir().unwrap();
        let fixtures = [
            ("src/lib.rs", "mod a;\npub use a::run;\n"),
            ("src/a.rs", "pub fn run() {}\npub enum Mode { A, B }\n"),
            ("src/c.ts", "export const c = 1;\n"),
            (
                "src/d.ts",
                "export { c } from './c';\nimport { c as cc } from './c';\nexport default cc;\n",
            ),
            (
                "src/e.vue",
                "<script setup lang=\"ts\">\nimport d from './d';\n</script>\n<template><p>{{ d }}</p></template>\n",
            ),
            ("docs/guide.md", "<code src=\"../src/c.ts\"></code>\n"),
            ("src/broken.ts", "export const = ;\n"),
        ];
        let files: Vec<SourceFile> = fixtures
            .iter()
            .map(|(rel, content)| {
                let path = dir.path().join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, content).unwrap();
                source_file(path)
            })
            .collect();
        let refs: Vec<&SourceFile> = files.iter().collect();
        let canonical = canonicalize_all(&refs);
        let cache_root = tempfile::tempdir().unwrap();
        let cache_dir = test_cache_dir(cache_root.path(), dir.path(), 1);
        let run = || {
            let index = IndexPass::new(&refs, Some(&cache_dir));
            let probe = ParseProbe {
                files: refs.clone(),
                parsed: std::sync::Mutex::default(),
            };
            prepass(&[&index, &probe], &canonical);
            (
                index_view(&index.finish(&canonical)),
                probe.parsed.into_inner().unwrap(),
            )
        };

        let (cold, cold_parsed) = run();
        let (warm, warm_parsed) = run();

        let uncached = index_view(&ImportIndex::build(&refs));
        assert_eq!(cold, uncached);
        assert_eq!(warm, uncached);
        assert!(!cold_parsed.is_empty(), "a cold run parses Rust and Vue");
        assert_eq!(
            warm_parsed,
            Vec::<PathBuf>::new(),
            "a warm run parses nothing"
        );
    }

    #[test]
    fn prepass_with_every_pass_matches_each_pass_alone() {
        use crate::project::import_index::{ImportIndex, IndexPass};
        use crate::{clone_detection, comment_duplicate_detection, function_duplicate_detection};

        let dir = tempfile::tempdir().unwrap();
        let ts = format!("{SHARED_TS}{}", ts_block(20));
        let rs = format!("{SHARED_RS}{}", rs_block(20));
        let fixtures: Vec<(&str, String)> = vec![
            ("src/lib.rs", "mod a;\nmod b;\n".to_owned()),
            ("src/a.rs", rs.clone()),
            ("src/b.rs", format!("use crate::a::run;\n{rs}")),
            ("src/c.ts", ts.clone()),
            ("src/d.ts", format!("import {{ cellToString }} from './c';\n{ts}")),
            (
                "src/e.vue",
                "<script setup lang=\"ts\">\nimport { cellToString } from './c';\n</script>\n<template><p>{{ cellToString(1) }}</p></template>\n"
                    .to_owned(),
            ),
            ("src/gen.ts", format!("// @generated\n{ts}")),
            ("src/x.min.js", ts_block(20)),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n".repeat(200)),
        ];
        let mut files: Vec<SourceFile> = fixtures
            .iter()
            .map(|(rel, content)| {
                let path = dir.path().join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, content).unwrap();
                source_file(path)
            })
            .collect();
        // Unreadable: no source for any pass, left out of the index.
        files.push(source_file(dir.path().join("src/missing.rs")));
        let refs: Vec<&SourceFile> = files.iter().collect();
        let config = crate::config::Config::default();

        let index = IndexPass::new(&refs, None);
        let clones = clone_detection::Pass::new(&refs, &[], &config, None);
        let comments = comment_duplicate_detection::Pass::new(&refs, &[], &config, None);
        let funcs = function_duplicate_detection::Pass::new(&refs, &[], &config, None);
        let canonical = canonicalize_all(&refs);
        prepass(&[&index, &clones, &comments, &funcs], &canonical);

        let shared_index = index.finish(&canonical);
        assert_eq!(
            index_view(&shared_index),
            index_view(&ImportIndex::build(&refs))
        );
        assert!(!shared_index.is_empty());
        let cache_root = tempfile::tempdir().unwrap();
        let cache_dir = test_cache_dir(cache_root.path(), dir.path(), 1);
        for run in ["cold", "warm"] {
            let cached = IndexPass::new(&refs, Some(&cache_dir));
            prepass(&[&cached], &canonical);
            assert_eq!(
                index_view(&cached.finish(&canonical)),
                index_view(&shared_index),
                "{run}"
            );
        }
        for (shared, alone) in [
            (
                clones.finish(),
                lint_files::<clone_detection::Pass>(&refs, &[], &config, None),
            ),
            (
                comments.finish(),
                lint_files::<comment_duplicate_detection::Pass>(&refs, &[], &config, None),
            ),
            (
                funcs.finish(),
                lint_files::<function_duplicate_detection::Pass>(&refs, &[], &config, None),
            ),
        ] {
            let shared = diagnostic_keys(&shared);
            assert!(!shared.is_empty(), "each pass reports on the fixture");
            assert_eq!(shared, diagnostic_keys(&alone));
        }
    }
}
