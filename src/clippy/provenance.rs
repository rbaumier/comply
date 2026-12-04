//! Which sources built each unit of a cargo target.
//!
//! Another copy, or a source dated back, fools cargo.
//! A fresh unit then replays stale findings.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use super::schema::CargoMessage;
use crate::output::path_line;
use crate::toolchain::{LockGap, ToolchainError, wait_for_lock};

/// The record's file, in this root's directory of comply's cache.
const RECORD: &str = "units.json";
/// The largest record comply reads.
const RECORD_BYTES: u64 = 8 * 1024 * 1024;
/// How many unit files the record keeps.
const RECORD_UNITS: usize = 50_000;
/// The largest unit or source file comply hashes.
const HASHED_BYTES: u64 = 1024 * 1024 * 1024;
/// How many bytes comply hashes for one pass's units.
const PASS_HASHED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// How many bytes comply hashes per read.
const HASH_CHUNK: usize = 64 * 1024;
/// How many sources one unit's dep-info may list.
const UNIT_SOURCES: usize = 100_000;
/// How long `cargo clean` may run.
const CLEAN_TIMEOUT: Duration = Duration::from_secs(600);

/// A target's units, and the digests this root left.
/// Its lock keeps other comply runs out until [`Provenance::save`].
pub(super) struct Provenance {
    /// `None` on a file system without locks: nothing is vouched.
    lock: Option<std::fs::File>,
    target: PathBuf,
    root: PathBuf,
    /// Every root's records, in comply's cache.
    records: PathBuf,
    /// This root's directory in comply's cache, out of the target.
    record: PathBuf,
    /// The bytes each pass may hash.
    budget: u64,
    /// Each unit file's digest when this root's pass left it.
    units: BTreeMap<String, String>,
    /// The unit files this run wrote or vouched for.
    noted: BTreeSet<String>,
    /// The packages comply had cargo rebuild.
    rebuilt: BTreeSet<String>,
}

impl Provenance {
    /// Starts tracking `root`'s units in the build directory `target`.
    /// The default `target/`, inside `root`, is tracked too.
    pub(super) fn open(root: &Path, target: &Path) -> Result<Self> {
        let cache = super::cache::user_cache_dir()?;
        Self::open_in(&cache.join("comply/units"), root, target)
    }

    /// [`Provenance::open`], with the records in `records`.
    fn open_in(records: &Path, root: &Path, target: &Path) -> Result<Self> {
        let dir = target.join("comply");
        let lock = lock(&dir)?;
        // The judged code can write the target. The record stays out.
        let record = records.join(record_key(root, target));
        let units = if lock.is_some() {
            read_record(&record.join(RECORD))
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            lock,
            target: target.to_path_buf(),
            root: root.to_path_buf(),
            records: records.to_path_buf(),
            record,
            budget: PASS_HASHED_BYTES,
            units,
            noted: BTreeSet::new(),
            rebuilt: BTreeSet::new(),
        })
    }

    /// Runs `pass`, rebuilding fresh units this root did not write.
    /// Cargo removes them first, then the pass runs once more.
    pub(super) fn pass(
        &mut self,
        manifest: &Path,
        pass: impl Fn() -> Result<Output>,
    ) -> Result<Output> {
        let output = pass()?;
        let digests = self.digests(&output.stdout);
        let foreign = self.unvouched(&output.stdout, &digests);
        if foreign.is_empty() {
            self.note(digests);
            return Ok(output);
        }
        clean(manifest, &foreign)?;
        self.rebuilt.extend(foreign);
        let output = pass()?;
        let digests = self.digests(&output.stdout);
        if !self.unvouched(&output.stdout, &digests).is_empty() {
            return Err(ToolchainError::Unusable {
                what: format!(
                    "another cargo run rewrote crates of {} in the cargo target {} \
                     while comply judged them. Run comply again",
                    path_line(manifest),
                    path_line(&self.target)
                ),
            }
            .into());
        }
        self.note(digests);
        Ok(output)
    }

    /// The digest of each unit file of `stdout`'s path packages.
    /// An unhashable unit is left out, so never vouched.
    fn digests(&self, stdout: &[u8]) -> BTreeMap<String, String> {
        let mut artifacts: Vec<CargoMessage> = local_artifacts(stdout).collect();
        // Replayed units go first: only their digests vouch.
        artifacts.sort_by_key(|artifact| artifact.fresh == Some(false));
        let hashing = Hashing::new(self.budget);
        artifacts
            .into_iter()
            .filter_map(|artifact| {
                let sources = hashing.sources_digest(&self.root, &artifact.filenames)?;
                Some((artifact.filenames, sources))
            })
            .flat_map(|(files, sources)| files.into_iter().map(move |file| (file, sources)))
            // The record keeps no more files.
            .take(RECORD_UNITS)
            .filter_map(|(file, sources)| {
                let digest = hashing.unit_digest(Path::new(&file), &sources)?;
                Some((file, digest))
            })
            .collect()
    }

    /// Path packages of `stdout` with an unvouched fresh unit.
    fn unvouched(&self, stdout: &[u8], digests: &BTreeMap<String, String>) -> BTreeSet<String> {
        local_artifacts(stdout)
            .filter(|artifact| artifact.fresh != Some(false))
            .filter(|artifact| {
                !artifact
                    .filenames
                    .iter()
                    .all(|file| self.vouches(file, digests))
            })
            .filter_map(|artifact| artifact.package_id)
            .collect()
    }

    /// Whether this root's pass left `file` as it stands.
    fn vouches(&self, file: &str, digests: &BTreeMap<String, String>) -> bool {
        digests
            .get(file)
            .is_some_and(|now| self.units.get(file) == Some(now))
    }

    /// Records the digests this root's pass left.
    /// Without a lock, only [`Provenance::save`] skips them.
    fn note(&mut self, digests: BTreeMap<String, String>) {
        for (file, digest) in digests {
            self.noted.insert(file.clone());
            self.units.insert(file, digest);
        }
    }

    /// Writes the record, then lifts the lock.
    /// Past its bound, the record keeps this run's units alone.
    pub(super) fn save(mut self) -> Result<()> {
        if !self.rebuilt.is_empty() {
            crate::output::warn(&format!(
                "the cargo target {} held {} crate(s) of {} that no comply run \
                 had judged from this copy. comply rebuilt them, so findings come from its sources",
                path_line(&self.target),
                self.rebuilt.len(),
                path_line(&self.root)
            ));
        }
        if self.lock.is_none() {
            return Ok(());
        }
        if self.units.len() > RECORD_UNITS {
            self.units.retain(|file, _| self.noted.contains(file));
        }
        let kept: BTreeMap<&String, &String> = self.units.iter().take(RECORD_UNITS).collect();
        let dir = &self.record;
        let body = serde_json::to_vec(&kept).context("failed to encode comply's unit record")?;
        // Unused records expire, never while a run writes one.
        let _cache_lock = super::cache::lock_cache(&self.records, dir)?;
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {} for the unit record", path_line(dir)))?;
        // A parallel run never reads a half-written record.
        let draft =
            tempfile::NamedTempFile::new_in(dir).context("failed to create the unit record")?;
        std::fs::write(draft.path(), body).context("failed to write the unit record")?;
        draft
            .persist(dir.join(RECORD))
            .with_context(|| format!("failed to move the unit record into {}", path_line(dir)))?;
        Ok(())
    }
}

/// The cache directory of `root`'s record for `target`.
/// Each copy keeps one record per target.
fn record_key(root: &Path, target: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(root.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(target.as_os_str().as_encoded_bytes());
    format!("{:x}", hasher.finalize())
}

/// One pass's hashing, within its byte budget.
/// Units listing the same sources hash them once.
struct Hashing {
    /// The bytes this pass may still hash.
    left: Cell<u64>,
    /// Each source list's digest, keyed by its paths' digest.
    sources: RefCell<BTreeMap<[u8; 32], [u8; 32]>>,
}

impl Hashing {
    /// A pass that may hash `budget` bytes.
    fn new(budget: u64) -> Self {
        Self {
            left: Cell::new(budget),
            sources: RefCell::new(BTreeMap::new()),
        }
    }

    /// The sha256 of the sources the dep-info of `files` lists.
    /// `None` without dep-info, or when one is unusable.
    fn sources_digest(&self, root: &Path, files: &[String]) -> Option<[u8; 32]> {
        let dep_info: BTreeSet<PathBuf> = files
            .iter()
            .flat_map(|file| super::dep_info_files(Path::new(file)))
            .collect();
        // Only the unit's dep-info proves which sources it read.
        if dep_info.is_empty() {
            return None;
        }
        let mut sources = Vec::new();
        for file in dep_info {
            // `dep_info_sources` refuses a file past its byte bound.
            sources.extend(super::dep_info_sources(root, &file).ok()?);
            if sources.len() > UNIT_SOURCES {
                return None;
            }
        }
        let mut paths = Sha256::new();
        for source in &sources {
            paths.update(source.as_os_str().as_encoded_bytes());
            paths.update([0]);
        }
        let key: [u8; 32] = paths.finalize().into();
        if let Some(digest) = self.sources.borrow().get(&key).copied() {
            return Some(digest);
        }
        let mut hasher = Sha256::new();
        for source in &sources {
            self.hash_file(&mut hasher, source)?;
        }
        let digest: [u8; 32] = hasher.finalize().into();
        self.sources.borrow_mut().insert(key, digest);
        Some(digest)
    }

    /// The sha256 of `unit`, then of its sources' digest.
    /// `None` when `unit` is unreadable or past its bound.
    fn unit_digest(&self, unit: &Path, sources: &[u8; 32]) -> Option<String> {
        let mut hasher = Sha256::new();
        self.hash_file(&mut hasher, unit)?;
        hasher.update(sources);
        Some(format!("{:x}", hasher.finalize()))
    }

    /// Feeds `path`, its length, then its bytes to `hasher`.
    /// `None` when unreadable, past a bound, or cut short.
    fn hash_file(&self, hasher: &mut Sha256, path: &Path) -> Option<()> {
        let file = std::fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        let is_over = len > HASHED_BYTES || len > self.left.get();
        if is_over {
            return None;
        }
        self.left.set(self.left.get().saturating_sub(len));
        // A path holds no NUL byte, so fields stay apart.
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update([0]);
        hasher.update(len.to_le_bytes());
        let mut reader = file.take(len);
        let mut chunk = vec![0; HASH_CHUNK];
        let mut hashed: u64 = 0;
        loop {
            let count = reader.read(&mut chunk).ok()?;
            if count == 0 {
                break;
            }
            hasher.update(chunk.get(..count)?);
            hashed = hashed.saturating_add(u64::try_from(count).ok()?);
        }
        (hashed == len).then_some(())
    }
}

/// The `compiler-artifact` messages of path packages.
/// Registry and git packages are the same in every copy.
fn local_artifacts(stdout: &[u8]) -> impl Iterator<Item = CargoMessage> + '_ {
    super::envelopes(stdout)
        .filter(|envelope| envelope.reason == "compiler-artifact")
        .filter(|envelope| {
            envelope
                .package_id
                .as_deref()
                .is_some_and(|id| id.starts_with("path+"))
        })
        .map(|mut artifact| {
            artifact
                .filenames
                .retain(|file| !is_debug_symbols(Path::new(file)));
            artifact
        })
}

/// Whether `file` is a `.dSYM` directory of debug symbols.
/// It never carries a finding, so no digest covers it.
fn is_debug_symbols(file: &Path) -> bool {
    let is_named = file
        .extension()
        .is_some_and(|extension| extension == "dSYM");
    is_named && file.is_dir()
}

/// The record at `path`, empty when unreadable.
/// An empty record vouches for nothing, so fresh units rebuild.
fn read_record(path: &Path) -> BTreeMap<String, String> {
    let mut bytes = Vec::new();
    let is_read = std::fs::File::open(path)
        .and_then(|file| {
            file.take(RECORD_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
        })
        .is_ok();
    let is_whole = u64::try_from(bytes.len()).is_ok_and(|len| len <= RECORD_BYTES);
    if !is_read || !is_whole {
        return BTreeMap::new();
    }
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Locks `dir` for one run, waiting out another run.
/// Without file locks, the run vouches for nothing.
fn lock(dir: &Path) -> Result<Option<std::fs::File>> {
    let path = dir.join("lock");
    let unusable = |err: &dyn std::fmt::Display| ToolchainError::Unusable {
        what: format!("comply could not lock {}: {err}", path_line(&path)),
    };
    std::fs::create_dir_all(dir).map_err(|err| unusable(&err))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| unusable(&err))?;
    match wait_for_lock(&file, std::fs::File::try_lock, super::CLIPPY_TIMEOUT) {
        Ok(()) => Ok(Some(file)),
        Err(LockGap::Busy) => Err(unusable(&format_args!(
            "another comply run held it past {} s",
            super::CLIPPY_TIMEOUT.as_secs()
        ))
        .into()),
        Err(LockGap::Unsupported(err)) => {
            crate::output::warn(&format!(
                "{} cannot be locked ({err}). comply rebuilds this workspace's crates \
                 on each run. Point CARGO_TARGET_DIR at a local disk",
                path_line(&path)
            ));
            Ok(None)
        }
        Err(LockGap::Failed(err)) => Err(unusable(&err).into()),
    }
}

/// Has cargo remove `packages`' units for the next pass.
fn clean(manifest: &Path, packages: &BTreeSet<String>) -> Result<()> {
    let workspace = manifest.parent().unwrap_or(manifest);
    let mut cmd = super::build_command("cargo", &["clean"], workspace)?;
    cmd.args(["--quiet", "--manifest-path"]).arg(manifest);
    for package in packages {
        cmd.args(["-p", package]);
    }
    let tool = format!("`cargo clean` for {}", path_line(manifest));
    let output = crate::runner_helpers::run_bounded(&mut cmd, CLEAN_TIMEOUT, &tool)?;
    let detail = match output {
        Some(output) if output.status.success() => return Ok(()),
        Some(output) => crate::runner_helpers::excerpt(&output.stderr),
        None => format!("It ran past {}s.", CLEAN_TIMEOUT.as_secs()),
    };
    Err(ToolchainError::Unusable {
        what: format!(
            "cargo clean could not remove the units another copy built for {}; \
             no Rust file was linted.\n{detail}",
            path_line(manifest)
        ),
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_holding(body: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(RECORD);
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    #[test]
    fn an_unreadable_record_vouches_for_nothing() {
        let (_dir, path) = record_holding(b"{");
        assert!(read_record(&path).is_empty());
        // A record of roots and dates vouches for nothing.
        let (_dir, path) = record_holding(br#"{"a":{"root":"/r","modified":1}}"#);
        assert!(read_record(&path).is_empty());
        assert!(read_record(Path::new("/nonexistent/units.json")).is_empty());
    }

    #[test]
    fn a_record_past_its_bound_vouches_for_nothing() {
        let mut body = br#"{"a":"00""#.to_vec();
        let padding = usize::try_from(RECORD_BYTES).unwrap();
        body.extend(std::iter::repeat_n(b' ', padding));
        body.push(b'}');
        let (_dir, path) = record_holding(&body);
        assert!(read_record(&path).is_empty());
        let (_dir, path) = record_holding(br#"{"a":"00"}"#);
        assert_eq!(read_record(&path).len(), 1);
    }

    #[test]
    fn only_path_packages_are_tracked() {
        let stdout = br#"{"reason":"compiler-artifact","package_id":"path+file:///w#a@0.1.0","fresh":true,"filenames":["/t/a.rmeta"]}
{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#b@1.0.0","fresh":true,"filenames":["/t/b.rmeta"]}
{"reason":"compiler-message","package_id":"path+file:///w#a@0.1.0"}
"#;
        let ids: Vec<String> = local_artifacts(stdout)
            .filter_map(|artifact| artifact.package_id)
            .collect();
        assert_eq!(ids, ["path+file:///w#a@0.1.0"]);
    }

    /// Writes `text` as the `src/lib.rs` of `root`.
    fn write_source(root: &Path, text: &str) {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), text).unwrap();
    }

    /// Writes unit `name` in `out`, whose dep-info lists `source`.
    fn write_unit(out: &Path, name: &str, source: &str) -> PathBuf {
        let unit = out.join(format!("lib{name}.rmeta"));
        std::fs::write(&unit, "unit").unwrap();
        // Cargo's dep-info lists sources relative to the root.
        let dep_info = format!("{}: {source}\n\n{source}:\n", unit.display());
        std::fs::write(out.join(format!("{name}.d")), dep_info).unwrap();
        unit
    }

    /// The length of `path`, in bytes.
    fn size(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().len()
    }

    /// A root, its unit in a shared target, comply's cache.
    struct Fixture {
        root: tempfile::TempDir,
        target: tempfile::TempDir,
        records: tempfile::TempDir,
        unit: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let target = tempfile::TempDir::new().unwrap();
            Self::with(root, target)
        }

        /// A target inside the root, like the default `target/`.
        fn local() -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let target = tempfile::TempDir::new_in(root.path()).unwrap();
            Self::with(root, target)
        }

        fn with(root: tempfile::TempDir, target: tempfile::TempDir) -> Self {
            write_source(root.path(), "pub fn f() {}\n");
            let out = target.path().join("debug/build/a/1/out");
            std::fs::create_dir_all(&out).unwrap();
            let unit = write_unit(&out, "a-1", "src/lib.rs");
            let records = tempfile::TempDir::new().unwrap();
            Self {
                root,
                target,
                records,
                unit,
            }
        }

        /// The provenance of `root` in this target.
        fn open(&self, root: &Path) -> Provenance {
            Provenance::open_in(self.records.path(), root, self.target.path()).unwrap()
        }

        /// Cargo's line for the unit, replayed when `is_fresh`.
        fn artifact(&self, is_fresh: bool) -> Vec<u8> {
            listing(is_fresh, &[self.unit.as_path()])
        }

        /// How many packages of `stdout` `root` must rebuild.
        fn foreign(&self, root: &Path, stdout: &[u8]) -> usize {
            self.foreign_within(root, stdout, PASS_HASHED_BYTES)
        }

        /// [`Fixture::foreign`], when a pass may hash `budget` bytes.
        fn foreign_within(&self, root: &Path, stdout: &[u8], budget: u64) -> usize {
            let mut provenance = self.open(root);
            provenance.budget = budget;
            provenance
                .unvouched(stdout, &provenance.digests(stdout))
                .len()
        }

        /// How many replayed packages `root` must rebuild.
        fn unvouched(&self, root: &Path) -> usize {
            self.foreign(root, &self.artifact(true))
        }

        /// A pass of `root` that built the unit.
        fn judge(&self, root: &Path) {
            self.judge_listing(root, &self.artifact(false));
        }

        /// Saves `root`'s digests of the units `stdout` lists.
        fn judge_listing(&self, root: &Path, stdout: &[u8]) {
            let mut provenance = self.open(root);
            let digests = provenance.digests(stdout);
            provenance.note(digests);
            provenance.save().unwrap();
        }
    }

    /// A `compiler-artifact` line listing `files`, fresh when `is_fresh`.
    fn listing(is_fresh: bool, files: &[&Path]) -> Vec<u8> {
        let line = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": "path+file:///w#a@0.1.0",
            "fresh": is_fresh,
            "filenames": files,
        });
        format!("{line}\n").into_bytes()
    }

    // Only the unit's bytes and sources vouch, never a date.
    #[test]
    fn a_unit_is_vouched_only_for_the_contents_that_wrote_it() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        assert_eq!(fixture.unvouched(root), 1);
        fixture.judge(root);
        assert_eq!(fixture.unvouched(root), 0);
        let later = std::time::SystemTime::now()
            .checked_add(Duration::from_secs(5))
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&fixture.unit)
            .and_then(|handle| handle.set_modified(later))
            .unwrap();
        assert_eq!(fixture.unvouched(root), 0);
        // Another build rewrote the unit.
        std::fs::write(&fixture.unit, "rebuilt").unwrap();
        assert_eq!(fixture.unvouched(root), 1);
        // A unit cargo just built is never foreign.
        assert_eq!(fixture.foreign(root, &fixture.artifact(false)), 0);
    }

    // Without a lock, a run vouches for its own passes.
    // It never rebuilds the same crates on every pass.
    #[test]
    fn an_unlocked_run_vouches_for_what_it_built() {
        let fixture = Fixture::new();
        let mut provenance = fixture.open(fixture.root.path());
        provenance.lock = None;
        let built = fixture.artifact(false);
        let digests = provenance.digests(&built);
        provenance.note(digests);
        let replayed = fixture.artifact(true);
        let digests = provenance.digests(&replayed);
        assert!(provenance.unvouched(&replayed, &digests).is_empty());
    }

    // The judged agent can write the shared target.
    // A valid record copied there vouches for nothing.
    #[test]
    fn a_record_forged_in_the_target_vouches_for_nothing() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fixture.judge(root);
        let valid = fixture
            .records
            .path()
            .join(record_key(root, fixture.target.path()));
        let forged = fixture.target.path().join("comply").join(RECORD);
        std::fs::copy(valid.join(RECORD), &forged).unwrap();
        assert_eq!(read_record(&forged).len(), 1);
        // From here, comply's cache is empty.
        std::fs::remove_dir_all(&valid).unwrap();
        assert_eq!(fixture.unvouched(root), 1);
    }

    // `touch -d` restores a changed source's old date.
    // Cargo then replays the unit; its digest catches it.
    // The default `target/`, inside the root, is no exception.
    #[test]
    fn a_source_changed_under_its_old_date_rebuilds() {
        for fixture in [Fixture::new(), Fixture::local()] {
            let root = fixture.root.path();
            fixture.judge(root);
            assert_eq!(fixture.unvouched(root), 0);
            let source = root.join("src/lib.rs");
            let dated = std::fs::metadata(&source).unwrap().modified().unwrap();
            write_source(root, "pub fn g() {}\n");
            std::fs::File::options()
                .write(true)
                .open(&source)
                .and_then(|handle| handle.set_modified(dated))
                .unwrap();
            assert_eq!(fixture.unvouched(root), 1);
        }
    }

    // Another root writing its record holds the cache shared.
    // Unused records wait for an idle cache.
    #[test]
    fn a_busy_record_cache_is_never_purged() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let unused = fixture.records.path().join("unused");
        std::fs::create_dir_all(&unused).unwrap();
        let age = Duration::from_secs(40 * 24 * 3600);
        let month_ago = std::time::SystemTime::now().checked_sub(age).unwrap();
        std::fs::File::open(&unused)
            .and_then(|handle| handle.set_modified(month_ago))
            .unwrap();
        let held = std::fs::File::create(fixture.records.path().join(".lock")).unwrap();
        held.lock_shared().unwrap();
        fixture.judge(root);
        assert!(unused.is_dir());
        held.unlock().unwrap();
        fixture.judge(root);
        assert!(!unused.exists());
    }

    // A pass hashes a bounded number of bytes.
    // A unit past that budget rebuilds.
    #[test]
    fn a_unit_past_the_pass_budget_rebuilds() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fixture.judge(root);
        let needed = size(&root.join("src/lib.rs")).saturating_add(size(&fixture.unit));
        let replayed = fixture.artifact(true);
        assert_eq!(fixture.foreign_within(root, &replayed, needed), 0);
        let short = needed.saturating_sub(1);
        assert_eq!(fixture.foreign_within(root, &replayed, short), 1);
    }

    // Units reading the same sources hash them once per pass.
    #[test]
    fn units_sharing_their_sources_hash_them_once() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let twin = write_unit(fixture.unit.parent().unwrap(), "a-2", "src/lib.rs");
        let units = |is_fresh| {
            let first = listing(is_fresh, &[fixture.unit.as_path()]);
            [first, listing(is_fresh, &[twin.as_path()])].concat()
        };
        fixture.judge_listing(root, &units(false));
        let once = size(&root.join("src/lib.rs"))
            .saturating_add(size(&fixture.unit))
            .saturating_add(size(&twin));
        assert_eq!(fixture.foreign_within(root, &units(true), once), 0);
    }

    // Replayed units take the budget before built ones.
    // Only a replayed unit needs its digest to be vouched.
    #[test]
    fn replayed_units_are_hashed_first() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        std::fs::write(root.join("src/other.rs"), "pub fn f() {}\n").unwrap();
        let built = write_unit(fixture.unit.parent().unwrap(), "b-1", "src/other.rs");
        fixture.judge(root);
        let stdout = [listing(false, &[built.as_path()]), fixture.artifact(true)].concat();
        let needed = size(&root.join("src/lib.rs")).saturating_add(size(&fixture.unit));
        assert_eq!(fixture.foreign_within(root, &stdout, needed), 0);
    }

    // Records written before keep their key.
    #[test]
    fn a_record_key_is_the_sha256_of_its_root_and_target() {
        let key = record_key(Path::new("/repo"), Path::new("/target"));
        let digest = "27186f5d1e7f8e0102ed6f514be97a3d79042d63848c1765f6e64204cc090881";
        assert_eq!(key, digest);
    }

    // Two copies share one target, never one record.
    #[test]
    fn two_roots_never_share_a_record() {
        let fixture = Fixture::new();
        let other = tempfile::TempDir::new().unwrap();
        write_source(other.path(), "pub fn f() {}\n");
        fixture.judge(fixture.root.path());
        assert!(fixture.open(other.path()).units.is_empty());
        assert_eq!(fixture.unvouched(other.path()), 1);
        fixture.judge(other.path());
        assert_eq!(fixture.unvouched(fixture.root.path()), 0);
    }

    // Without a usable dep-info, nothing proves the unit's sources.
    #[test]
    fn a_unit_without_usable_dep_info_is_never_vouched() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let dep_info = fixture.unit.with_file_name("a-1.d");
        let listed = std::fs::read(&dep_info).unwrap();
        std::fs::remove_file(&dep_info).unwrap();
        fixture.judge(root);
        assert_eq!(fixture.unvouched(root), 1);
        // Not UTF-8, so unreadable.
        std::fs::write(&dep_info, b"\xff:\n").unwrap();
        fixture.judge(root);
        assert_eq!(fixture.unvouched(root), 1);
        let past = super::super::DEP_INFO_BYTES.saturating_add(1);
        std::fs::write(&dep_info, &listed).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&dep_info)
            .and_then(|handle| handle.set_len(past))
            .unwrap();
        fixture.judge(root);
        assert_eq!(fixture.unvouched(root), 1);
        std::fs::write(&dep_info, &listed).unwrap();
        fixture.judge(root);
        assert_eq!(fixture.unvouched(root), 0);
    }

    // A vanished source, or a list past its bound, rebuilds.
    #[test]
    fn a_unit_with_unhashable_sources_rebuilds() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fixture.judge(root);
        std::fs::remove_file(root.join("src/lib.rs")).unwrap();
        assert_eq!(fixture.unvouched(root), 1);
        // The same bytes vouch again, whatever their date.
        write_source(root, "pub fn f() {}\n");
        assert_eq!(fixture.unvouched(root), 0);
        let listed = "src/lib.rs:\n".repeat(UNIT_SOURCES.saturating_add(1));
        std::fs::write(fixture.unit.with_file_name("a-1.d"), listed).unwrap();
        fixture.judge(root);
        assert_eq!(fixture.unvouched(root), 1);
    }

    // Cargo on macOS may list a `.dSYM` symbols directory.
    #[test]
    fn a_unit_listing_a_dsym_directory_stays_vouched() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let symbols = fixture.unit.with_file_name("a-1.dSYM");
        std::fs::create_dir_all(symbols.join("Contents")).unwrap();
        let files = [fixture.unit.as_path(), symbols.as_path()];
        fixture.judge_listing(root, &listing(false, &files));
        assert_eq!(fixture.foreign(root, &listing(true, &files)), 0);
    }

    // Any other directory cannot be hashed, so its unit rebuilds.
    #[test]
    fn a_unit_listing_another_directory_rebuilds() {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let other = fixture.unit.with_file_name("a-1.dSYM.old");
        std::fs::create_dir_all(&other).unwrap();
        let files = [fixture.unit.as_path(), other.as_path()];
        fixture.judge_listing(root, &listing(false, &files));
        assert_eq!(fixture.foreign(root, &listing(true, &files)), 1);
    }
}
