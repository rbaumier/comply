//! Downloads a pinned package once, then checks it every run.
//! The archive must match its sha512 before extraction.
//! Each extracted file must match its sha256, every run.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256, Sha512};

use super::Pinned;
use crate::output::path_line;
use crate::toolchain::{LockGap, ToolchainError, wait_for_lock};

/// The only registry comply downloads from.
const REGISTRY: &str = "https://registry.npmjs.org";

/// curl by absolute path: the caller's `PATH` picks nothing.
const CURL: &str = "/usr/bin/curl";

/// How long one download may run, in seconds.
const DOWNLOAD_SECS: u64 = 120;

/// The largest archive comply downloads.
const ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// How deep a package's directories may nest.
const MAX_DEPTH: usize = 16;

/// How long a run waits for another run's download.
const LOCK_WAIT: Duration = Duration::from_secs(DOWNLOAD_SECS.saturating_add(60));

/// The caller's proxy and certificate settings, which curl keeps.
const CURL_VARS: [&str; 9] = [
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
];

/// A package's pinned hashes, as its manifest lists them.
pub(super) struct Hashes {
    /// The archive's sha512, in hex.
    archive: &'static str,
    /// Each file's sha256, by its path in the package.
    pub(super) files: FxHashMap<&'static str, &'static str>,
}

/// The hashes `pinned` carries.
pub(super) fn hashes(pinned: &Pinned) -> Result<Hashes, ToolchainError> {
    let malformed = || ToolchainError::Unusable {
        what: format!(
            "comply's pin of {} {} is malformed. Report it upstream",
            pinned.name, pinned.version
        ),
    };
    let mut lines = pinned.manifest.lines().map(|line| line.split_once("  "));
    let Some(Some((archive, _))) = lines.next() else {
        return Err(malformed());
    };
    let files = lines
        .map(|pair| pair.map(|(digest, file)| (file, digest)))
        .collect::<Option<FxHashMap<_, _>>>()
        .ok_or_else(malformed)?;
    Ok(Hashes { archive, files })
}

/// Refuses a `node_modules` in `cache` or above it.
/// Node would load modules from it into the tools.
pub(super) fn no_modules_above(cache: &Path) -> Result<(), ToolchainError> {
    for dir in cache.ancestors() {
        let modules = dir.join("node_modules");
        if std::fs::symlink_metadata(&modules).is_ok() {
            return Err(ToolchainError::Unusable {
                what: format!(
                    "{} exists. Node would load modules from it into the tools \
                     comply keeps in {}.\nMove it, or set XDG_CACHE_HOME to a \
                     directory with none above it",
                    path_line(&modules),
                    path_line(cache)
                ),
            });
        }
    }
    Ok(())
}

/// The directory of `pinned` in `cache`, every file checked.
/// A missing one is downloaded first.
pub(super) fn verified(cache: &Path, pinned: &Pinned) -> Result<PathBuf, ToolchainError> {
    let hashes = hashes(pinned)?;
    let key = key_of(pinned, &hashes);
    let dir = cache.join(&key);
    match std::fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            download(cache, &key, pinned, &hashes)?;
        }
        Err(err) => return Err(unreadable(&dir, &err)),
    }
    check(&dir, pinned, &hashes)?;
    Ok(dir)
}

/// The directory name of `pinned`: its name, version and hash.
fn key_of(pinned: &Pinned, hashes: &Hashes) -> String {
    let name = pinned.name.trim_start_matches('@').replace('/', "+");
    let digest = hashes.archive.get(..16).unwrap_or(hashes.archive);
    format!("{name}@{}-{digest}", pinned.version)
}

/// Downloads, checks and extracts `pinned` into `cache/key`.
/// One run at a time: the others wait, then check.
fn download(
    cache: &Path,
    key: &str,
    pinned: &Pinned,
    hashes: &Hashes,
) -> Result<(), ToolchainError> {
    std::fs::create_dir_all(cache).map_err(|err| unreadable(cache, &err))?;
    let _lock = lock(&cache.join(format!("{key}.lock")), pinned)?;
    let dir = cache.join(key);
    if std::fs::symlink_metadata(&dir).is_ok() {
        return Ok(());
    }
    let archive = cache.join(format!(".{key}.tgz"));
    let partial = cache.join(format!(".{key}.partial"));
    // A run killed midway leaves these behind.
    remove_stale(&archive)?;
    remove_stale(&partial)?;
    fetch(pinned, &archive)?;
    let bytes = read_archive(&archive)?;
    remove_stale(&archive)?;
    let digest = format!("{:x}", Sha512::digest(&bytes));
    if digest != hashes.archive {
        return Err(ToolchainError::Unusable {
            what: format!(
                "the registry served {} {} with sha512 {digest}, not the {} comply pins",
                pinned.name, pinned.version, hashes.archive
            ),
        });
    }
    extract(&bytes, &partial, hashes).map_err(|err| unreadable(&partial, &err))?;
    std::fs::rename(&partial, &dir).map_err(|err| unreadable(&dir, &err))
}

/// Removes `path`, a file or a directory, if it exists.
fn remove_stale(path: &Path) -> Result<(), ToolchainError> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => Err(err),
    };
    removed.map_err(|err| unreadable(path, &err))
}

/// Holds `path` locked until the file drops.
/// Without locks, two parallel downloads may break the copy.
/// A later run then names the folder to remove.
fn lock(path: &Path, pinned: &Pinned) -> Result<Option<File>, ToolchainError> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|err| unreadable(path, &err))?;
    match wait_for_lock(&file, File::try_lock, LOCK_WAIT) {
        Ok(()) => Ok(Some(file)),
        Err(LockGap::Busy) => Err(ToolchainError::Unusable {
            what: format!(
                "another comply run has held {} for {} seconds, downloading {} {}",
                path_line(path),
                LOCK_WAIT.as_secs(),
                pinned.name,
                pinned.version
            ),
        }),
        Err(LockGap::Unsupported(err)) => {
            crate::output::warn(&format!(
                "{} cannot be locked ({err}). A parallel comply run may break \
                 the copy of {}; a later run then names the folder to remove",
                path_line(path),
                pinned.name
            ));
            Ok(None)
        }
        Err(LockGap::Failed(err)) => Err(unreadable(path, &err)),
    }
}

/// Downloads the archive of `pinned` to `dest`.
fn fetch(pinned: &Pinned, dest: &Path) -> Result<(), ToolchainError> {
    let base = pinned.name.rsplit('/').next().unwrap_or(pinned.name);
    let url = format!("{REGISTRY}/{}/-/{base}-{}.tgz", pinned.name, pinned.version);
    let mut cmd = Command::new(CURL);
    // `-q` first: curl reads no configuration file.
    cmd.env_clear()
        .args([
            "-q",
            "--silent",
            "--show-error",
            "--fail",
            "--proto",
            "=https",
        ])
        .args(["--max-time", &DOWNLOAD_SECS.to_string()])
        .args(["--max-filesize", &ARCHIVE_BYTES.to_string(), "--output"])
        .arg(dest)
        .arg(&url);
    for name in CURL_VARS {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    let timeout = Duration::from_secs(DOWNLOAD_SECS.saturating_add(10));
    let output = crate::runner_helpers::run_bounded(&mut cmd, timeout, CURL);
    let why = match output {
        Ok(Some(output)) if output.status.success() => return Ok(()),
        Ok(Some(output)) => crate::runner_helpers::excerpt(&output.stderr),
        Ok(None) => format!("it ran past {} seconds", timeout.as_secs()),
        Err(err) => err.to_string(),
    };
    Err(ToolchainError::Unusable {
        what: format!(
            "comply could not download {url}: {why}\nThe first run after an install \
             or upgrade needs the network, to fetch the tools it pins"
        ),
    })
}

/// The archive at `path`, refused past `ARCHIVE_BYTES`.
fn read_archive(path: &Path) -> Result<Vec<u8>, ToolchainError> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| {
            file.take(ARCHIVE_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
        })
        .map_err(|err| unreadable(path, &err))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > ARCHIVE_BYTES {
        return Err(ToolchainError::Unusable {
            what: format!("{} is larger than {ARCHIVE_BYTES} bytes", path_line(path)),
        });
    }
    Ok(bytes)
}

/// Writes the files `hashes` lists from the archive into `dest`.
/// Each lands read-only, under its listed name.
fn extract(bytes: &[u8], dest: &Path, hashes: &Hashes) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let is_file = entry.header().entry_type().is_file();
        let path = entry.path()?.into_owned();
        let Some(name) = path
            .strip_prefix("package")
            .ok()
            .and_then(|rel| hashes.files.get_key_value(rel.to_str()?))
            .filter(|_| is_file)
            .map(|(name, _)| *name)
        else {
            continue;
        };
        let target = dest.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        entry.unpack(&target)?;
        let mut perms = std::fs::metadata(&target)?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&target, perms)?;
    }
    Ok(())
}

/// Refuses `dir` unless it holds exactly the files `hashes` lists.
/// Links, extra files and changed bytes are all refused.
fn check(dir: &Path, pinned: &Pinned, hashes: &Hashes) -> Result<(), ToolchainError> {
    let refuse = |path: &Path, why: &str| ToolchainError::Unusable {
        what: format!(
            "{} {why}, in the {} {} comply pins.\nRemove {}: the next run \
             downloads it again",
            path_line(path),
            pinned.name,
            pinned.version,
            path_line(dir)
        ),
    };
    let meta = std::fs::symlink_metadata(dir).map_err(|err| unreadable(dir, &err))?;
    if !meta.is_dir() {
        return Err(refuse(dir, "is not a directory"));
    }
    let mut seen = 0_usize;
    let mut pending = vec![(dir.to_path_buf(), 0_usize)];
    while let Some((current, depth)) = pending.pop() {
        let entries = std::fs::read_dir(&current).map_err(|err| unreadable(&current, &err))?;
        for entry in entries {
            let entry = entry.map_err(|err| unreadable(&current, &err))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|err| unreadable(&path, &err))?;
            if kind.is_dir() && depth < MAX_DEPTH {
                pending.push((path, depth.saturating_add(1)));
                continue;
            }
            let Some(expected) = relative_name(dir, &path).and_then(|rel| hashes.files.get(&*rel))
            else {
                return Err(refuse(&path, "is not a file of the package"));
            };
            if !kind.is_file() {
                return Err(refuse(&path, "is not a regular file"));
            }
            if sha256_of(&path).map_err(|err| unreadable(&path, &err))? != *expected {
                return Err(refuse(&path, "differs from its pinned sha256"));
            }
            seen = seen.saturating_add(1);
        }
    }
    if seen == hashes.files.len() {
        return Ok(());
    }
    let mut names: Vec<&str> = hashes.files.keys().copied().collect();
    names.sort_unstable();
    let missing = names.into_iter().find(|name| !dir.join(name).is_file());
    let missing = dir.join(missing.unwrap_or("a file"));
    Err(refuse(&missing, "is missing"))
}

/// `path` under `dir`, its parts joined by `/`.
fn relative_name(dir: &Path, path: &Path) -> Option<String> {
    let parts = path
        .strip_prefix(dir)
        .ok()?
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?;
    Some(parts.join("/"))
}

/// The sha256 of the file at `path`, in hex.
fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Refuses `path`, which comply could not use.
fn unreadable(path: &Path, err: &std::io::Error) -> ToolchainError {
    ToolchainError::Unusable {
        what: format!("comply could not use {}: {err}", path_line(path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-file package pinned with the hash of `content`.
    fn pin_of(content: &[u8]) -> Pinned {
        let digest = format!("{:x}", Sha256::digest(content));
        let manifest = format!("{}  a.tgz\n{digest}  lib/a.js\n", "0".repeat(128));
        Pinned {
            name: "a",
            version: "1.0.0",
            manifest: Box::leak(manifest.into_boxed_str()),
        }
    }

    /// `pinned` extracted in a temporary cache.
    fn installed(pinned: &Pinned, content: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let cache = tempfile::TempDir::new().unwrap();
        let dir = cache.path().join(key_of(pinned, &hashes(pinned).unwrap()));
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/a.js"), content).unwrap();
        (cache, dir)
    }

    #[test]
    fn an_intact_package_passes() {
        let pinned = pin_of(b"ok");
        let (cache, dir) = installed(&pinned, b"ok");
        assert_eq!(verified(cache.path(), &pinned).unwrap(), dir);
    }

    #[test]
    fn a_changed_file_is_refused_by_name() {
        let pinned = pin_of(b"ok");
        let (cache, _dir) = installed(&pinned, b"tampered");
        let why = verified(cache.path(), &pinned).unwrap_err().to_string();
        assert!(
            why.contains("lib/a.js differs from its pinned sha256"),
            "{why}"
        );
    }

    #[test]
    fn an_extra_file_is_refused() {
        let pinned = pin_of(b"ok");
        let (cache, dir) = installed(&pinned, b"ok");
        std::fs::write(dir.join("lib/extra.js"), "").unwrap();
        let why = verified(cache.path(), &pinned).unwrap_err().to_string();
        assert!(
            why.contains("extra.js is not a file of the package"),
            "{why}"
        );
    }

    #[test]
    fn a_missing_file_is_named() {
        let pinned = pin_of(b"ok");
        let (cache, dir) = installed(&pinned, b"ok");
        std::fs::remove_file(dir.join("lib/a.js")).unwrap();
        let why = verified(cache.path(), &pinned).unwrap_err().to_string();
        assert!(why.contains("lib/a.js is missing"), "{why}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_a_file_is_refused() {
        let pinned = pin_of(b"ok");
        let (cache, dir) = installed(&pinned, b"ok");
        let outside = cache.path().join("outside.js");
        std::fs::write(&outside, "ok").unwrap();
        std::fs::remove_file(dir.join("lib/a.js")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("lib/a.js")).unwrap();
        let why = verified(cache.path(), &pinned).unwrap_err().to_string();
        assert!(why.contains("a.js is not a regular file"), "{why}");
    }

    #[test]
    fn a_node_modules_above_the_cache_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let cache = root.path().join("cache/comply/js-tools");
        assert!(no_modules_above(&cache).is_ok());
        std::fs::create_dir_all(root.path().join("cache/node_modules")).unwrap();
        let why = no_modules_above(&cache).unwrap_err().to_string();
        assert!(why.contains("node_modules exists"), "{why}");
    }
}
