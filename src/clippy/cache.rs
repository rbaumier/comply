//! comply's private cache, and the purge of its unused entries.
//!
//! A run writing an entry holds the cache's lock shared.
//! Only a run holding it alone purges.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::toolchain::{LockGap, ToolchainError, wait_for_lock};

/// How long a run waits for another run's purge.
const CACHE_LOCK_WAIT: Duration = Duration::from_secs(10);

/// How long an entry no run uses stays cached.
const KEPT_UNUSED: Duration = Duration::from_secs(30 * 24 * 3600);

/// Locks `cache` for one run, purging it first when idle.
/// Only an exclusive lock purges; a busy cache skips it.
/// The shared lock returned keeps `dir` until dropped.
pub(super) fn lock_cache(
    cache: &Path,
    dir: &Path,
) -> Result<Option<std::fs::File>, ToolchainError> {
    let path = cache.join(".lock");
    let unusable = |err: &dyn std::fmt::Display| ToolchainError::Unusable {
        what: format!(
            "comply could not lock {}: {err}",
            crate::output::path_line(&path)
        ),
    };
    std::fs::create_dir_all(cache).map_err(|err| unusable(&err))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| unusable(&err))?;
    match wait_for_lock(&lock, std::fs::File::try_lock, Duration::ZERO) {
        Ok(()) => {
            purge_unused(cache, dir);
            lock.unlock().map_err(|err| unusable(&err))?;
        }
        // A busy cache skips the purge.
        Err(LockGap::Busy) => {}
        Err(LockGap::Unsupported(err)) => return Ok(run_unlocked(&path, &err)),
        Err(LockGap::Failed(err)) => return Err(unusable(&err)),
    }
    match wait_for_lock(&lock, std::fs::File::try_lock_shared, CACHE_LOCK_WAIT) {
        Ok(()) => Ok(Some(lock)),
        Err(LockGap::Busy) => Err(unusable(&format_args!(
            "another comply run held it past {} s. Wait for that run, \
             or point XDG_CACHE_HOME at a local disk",
            CACHE_LOCK_WAIT.as_secs()
        ))),
        Err(LockGap::Unsupported(err)) => Ok(run_unlocked(&path, &err)),
        Err(LockGap::Failed(err)) => Err(unusable(&err)),
    }
}

/// Warns once that the cache runs unlocked.
/// Grants no lock.
fn run_unlocked(path: &Path, err: &std::io::Error) -> Option<std::fs::File> {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        crate::output::warn(&format!(
            "{} cannot be locked ({err}). comply runs without the lock and \
             purges nothing from its cache. Point XDG_CACHE_HOME at a local disk",
            crate::output::path_line(path)
        ));
    });
    None
}

/// Removes the directories in `cache` no run used lately.
/// `dir`, the one of this run, stays.
/// A failed removal is retried on the next run.
/// Each run checks them all.
fn purge_unused(cache: &Path, dir: &Path) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let is_unused = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|used| used.elapsed().ok())
            .is_some_and(|idle| idle > KEPT_UNUSED);
        let is_removable = entry.path() != dir && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_unused && is_removable {
            std::fs::remove_dir_all(entry.path()).ok();
        }
    }
}

/// A per-user cache, not the temp dir.
/// macOS purges `$TMPDIR` after a few idle days.
/// A shared `/tmp` path is predictable to other users.
/// A relative path is refused.
pub(crate) fn user_cache_dir() -> Result<PathBuf, ToolchainError> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
    };
    if let Some(dir) = absolute("XDG_CACHE_HOME") {
        return Ok(dir);
    }
    match absolute("HOME") {
        Some(home) if cfg!(target_os = "macos") => Ok(home.join("Library/Caches")),
        Some(home) => Ok(home.join(".cache")),
        None => Err(ToolchainError::Unusable {
            what: "neither XDG_CACHE_HOME nor HOME is an absolute path, so comply has no \
                   private cache for its tools, clippy.toml and unit records. Set HOME"
                .to_owned(),
        }),
    }
}
