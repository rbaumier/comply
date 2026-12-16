//! Per-file data of the project-wide passes (import index, duplicate
//! detectors): every file is read and parsed once, whichever passes want it,
//! and a pass's data can be kept between runs.
//!
//! A cache hit needs the same file identity, content, binary and config.
//! An unreadable or foreign cache counts as empty.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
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

/// A project cache dir unused for this long is deleted by the next write
/// of any project's cache.
const STALE_CACHE_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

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
pub struct CacheDir {
    dir: PathBuf,
    /// Canonical project root: cache keys are relative to it, so every cwd
    /// and every spelling of a project file shares one entry.
    root: PathBuf,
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
        Some(Self { dir, root })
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
    path: PathBuf,
    stamp: u64,
    dir: PathBuf,
    root: PathBuf,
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
        let cache = cache_dir.zip(binary_stamp()).map(|(cache_dir, stamp)| {
            let path = cache_dir.dir.join(format!("{pass}-{config_key:016x}.bin"));
            Cache {
                entries: read_cache(&path, stamp),
                path,
                stamp,
                dir: cache_dir.dir.clone(),
                root: cache_dir.root.clone(),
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
                // A failed write only leaves the next run cold.
                write_cache(&cache.path, &(cache.stamp, entries)).ok();
                evict_stale_siblings(&cache.dir, SystemTime::now(), STALE_CACHE_AGE);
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
            canonical.strip_prefix(&self.root).unwrap_or(canonical)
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

/// Renamed into place: readers never see half a file.
fn write_cache(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let bytes = bincode::serialize(value).map_err(std::io::Error::other)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut staging = tempfile::NamedTempFile::new_in(dir)?;
    staging.write_all(&bytes)?;
    staging.persist(path)?;
    Ok(())
}

/// Best effort: delete the other project cache dirs whose newest file is
/// older than `max_age`. A concurrent reader keeps its open file; a
/// concurrent writer's rename fails and only leaves its next run cold.
fn evict_stale_siblings(current: &Path, now: SystemTime, max_age: Duration) {
    let Some(parent) = current.parent() else {
        return;
    };
    let Ok(siblings) = std::fs::read_dir(parent) else {
        return;
    };
    for sibling in siblings.flatten() {
        let dir = sibling.path();
        if dir == current || !dir.is_dir() {
            continue;
        }
        let newest = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.metadata().ok()?.modified().ok())
            .max();
        let is_stale = newest
            .is_none_or(|modified| now.duration_since(modified).is_ok_and(|age| age > max_age));
        if is_stale {
            // Best effort: a dir that survives goes in a later run.
            std::fs::remove_dir_all(&dir).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        let cache_dir = CacheDir {
            dir: cache_root.path().join("project"),
            root: std::fs::canonicalize(dir.path()).unwrap(),
        };
        std::fs::create_dir(&cache_dir.dir).unwrap();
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
        std::fs::File::options()
            .append(true)
            .open(stale.join("pass.bin"))
            .unwrap()
            .set_modified(stale_time)
            .unwrap();
        std::fs::File::options()
            .append(true)
            .open(current.join("pass.bin"))
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        evict_stale_siblings(&current, now, STALE_CACHE_AGE);

        assert!(current.exists(), "never the current dir");
        assert!(fresh.exists());
        assert!(!stale.exists());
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

        let index = IndexPass::new(&refs);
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
