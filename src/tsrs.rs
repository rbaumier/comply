//! tsrs, the TypeScript 7 checker every type-aware phase runs on.
//!
//! oxlint's `--type-aware` group runs its `tsrs-lint`.
//! The sidecar loads its checker API (`tsrs/sync`, `tsrs/ast`).
//! Both get the one tsrs a run resolves, in this order:
//!
//! 1. the nearest `node_modules/.bin/tsrs-lint` up from the project,
//! 2. the first `tsrs-lint` on `PATH`,
//! 3. comply's own install, `<user cache>/comply/tsrs/<TSRS_VERSION>`.
//!
//! A found tsrs older than [`TSRS_VERSION`] is passed over.
//! Without a usable one, [`provision`] installs [`TSRS_VERSION`] with npm.
//! A failed install stops the run: type-aware rules never silently skip.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::toolchain::{
    ToolchainError, drain_and_wait, find_on_path, installed_package, nearest_local_bin,
    require_at_least,
};

/// The tsrs comply installs, and the floor a found tsrs must meet.
pub(crate) const TSRS_VERSION: &str = "7.1.0";
/// The manual install of [`TSRS_VERSION`].
const INSTALL_CMD: &str = "npm install -g tsrs@7.1.0";
const LINT_BIN: &str = "tsrs-lint";
/// A staging dir left behind by a killed install starts with this.
const STAGING_PREFIX: &str = ".install-";
/// npm fetches about 12 MB once.
/// Offline, the retry flags of [`npm_install`] fail it in about 2 s.
const NPM_INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The tsrs a type-aware run uses.
#[derive(Debug)]
pub struct Tsrs {
    /// `node_modules/.bin/tsrs-lint`, the binary oxlint runs.
    pub lint_bin: PathBuf,
    /// The `tsrs` package dir the sidecar loads the checker API from.
    pub package_dir: PathBuf,
    pub version: String,
    origin: Origin,
}

#[derive(Debug)]
enum Origin {
    /// In the project or on `PATH`: the user installed it.
    Found,
    /// comply installed it into `dir`.
    Managed { dir: PathBuf },
}

impl Tsrs {
    /// How the user repairs this tsrs when it fails to run.
    #[must_use]
    pub fn repair_hint(&self) -> String {
        match &self.origin {
            Origin::Found => format!("reinstall it: {INSTALL_CMD}"),
            Origin::Managed { dir } => format!(
                "comply installed it; delete {} and the next run reinstalls it",
                dir.display()
            ),
        }
    }
}

/// Where comply installs tsrs: one subdirectory per version.
#[must_use]
pub fn managed_root() -> PathBuf {
    crate::clippy::config_writer::user_cache_dir().join("comply/tsrs")
}

/// A usable tsrs that needs no install.
/// The project's wins, then `PATH`'s, then comply's under `managed_root`.
#[must_use]
pub fn find(start: &Path, path_env: Option<&OsStr>, managed_root: &Path) -> Option<Tsrs> {
    nearest_local_bin(start, LINT_BIN)
        .and_then(|bin| usable(bin, Origin::Found))
        .or_else(|| find_on_path(LINT_BIN, path_env).and_then(|bin| usable(bin, Origin::Found)))
        .or_else(|| installed(managed_root))
}

/// Install tsrs [`TSRS_VERSION`] under `managed_root` with the npm on `path_env`.
///
/// Concurrent comply runs wait on one lock: only the first installs.
/// npm fills a staging dir, renamed into place once its tsrs runs.
/// A killed install never leaves a half-written version dir behind.
pub fn provision(path_env: Option<&OsStr>, managed_root: &Path) -> Result<Tsrs, ToolchainError> {
    let npm = find_on_path("npm", path_env).ok_or_else(|| ToolchainError::Missing {
        what: format!(
            "type-aware rules need tsrs >= {TSRS_VERSION}, which comply installs on first use \
             with npm, but npm was not found"
        ),
        install_cmd: format!("{INSTALL_CMD} (npm ships with Node.js)"),
    })?;
    let cache_error = |err: std::io::Error| ToolchainError::Unusable {
        what: format!(
            "could not prepare the tsrs cache {}: {err}. Fix its permissions, or install tsrs \
             yourself: {INSTALL_CMD}",
            managed_root.display()
        ),
    };
    std::fs::create_dir_all(managed_root).map_err(cache_error)?;
    let lock = std::fs::File::create(managed_root.join(".lock")).map_err(cache_error)?;
    lock.lock().map_err(cache_error)?;
    // Another run may have installed it while this one waited.
    if let Some(tsrs) = installed(managed_root) {
        return Ok(tsrs);
    }
    // The lock proves no install is live: every staging dir is abandoned.
    remove_staging_dirs(managed_root);

    let target = managed_root.join(TSRS_VERSION);
    let install_error = |reason: InstallFailure| ToolchainError::Unusable {
        what: format!(
            "could not install tsrs {TSRS_VERSION} into {} ({reason}). Check your network or npm \
             registry, or install it yourself: {INSTALL_CMD}",
            target.display()
        ),
    };
    eprintln!(
        "comply: installing tsrs {TSRS_VERSION} (type-aware checker) into {} — first run only",
        target.display()
    );
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(managed_root)
        .map_err(cache_error)?;
    npm_install(&npm, staging.path()).map_err(install_error)?;
    if target.exists() {
        std::fs::remove_dir_all(&target).map_err(cache_error)?;
    }
    std::fs::rename(staging.keep(), &target).map_err(cache_error)?;
    installed(managed_root)
        .ok_or_else(|| install_error(InstallFailure::LostAfterRename))
}

/// The tsrs behind `lint_bin`, when it meets [`TSRS_VERSION`].
fn usable(lint_bin: PathBuf, origin: Origin) -> Option<Tsrs> {
    let package = installed_package(&lint_bin, "tsrs")?;
    require_at_least("tsrs", &package.version, &package.dir, TSRS_VERSION, INSTALL_CMD).ok()?;
    Some(Tsrs {
        lint_bin,
        package_dir: package.dir,
        version: package.version,
        origin,
    })
}

/// comply's install of exactly [`TSRS_VERSION`] under `managed_root`.
fn installed(managed_root: &Path) -> Option<Tsrs> {
    let dir = managed_root.join(TSRS_VERSION);
    let lint_bin = dir.join("node_modules/.bin").join(LINT_BIN);
    usable(lint_bin, Origin::Managed { dir }).filter(|tsrs| tsrs.version == TSRS_VERSION)
}

fn remove_staging_dirs(managed_root: &Path) {
    let Ok(entries) = std::fs::read_dir(managed_root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
            // Best effort: a leftover only costs disk, never correctness.
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Why comply could not install tsrs, for the user.
#[derive(Debug, thiserror::Error)]
enum InstallFailure {
    #[error("{program} did not start: {error}")]
    NotStarted {
        program: &'static str,
        error: std::io::Error,
    },
    #[error("waiting for {program} failed: {error:#}")]
    Wait {
        program: &'static str,
        error: anyhow::Error,
    },
    #[error("{program} timed out after {seconds}s")]
    TimedOut { program: &'static str, seconds: u64 },
    #[error("npm exited {code}: {stderr}")]
    NpmFailed { code: i32, stderr: String },
    #[error("npm installed no tsrs {TSRS_VERSION} (found {found:?})")]
    WrongVersion { found: Option<String> },
    #[error("the installed tsrs does not run, its platform binary is likely missing: {stderr}")]
    NoNativeBinary { stderr: String },
    #[error("the renamed install no longer resolves")]
    LostAfterRename,
}

/// `npm install` tsrs [`TSRS_VERSION`] into `prefix`, then run it once.
fn npm_install(npm: &Path, prefix: &Path) -> Result<(), InstallFailure> {
    let mut install = Command::new(npm);
    install
        // Outside any project: its `.npmrc` and `package.json` stay out.
        // The user's and global npm config (registry, proxy, auth) apply.
        .current_dir(prefix)
        .arg("install")
        .arg("--prefix")
        .arg(prefix)
        .args([
            // A user `global=true` would install under `<prefix>/lib`.
            "--global=false",
            // The platform binary is an optional dependency.
            "--include=optional",
            "--ignore-scripts",
            "--no-save",
            "--no-package-lock",
            "--no-audit",
            "--no-fund",
            "--fetch-retries=1",
            "--fetch-retry-mintimeout=1000",
            "--fetch-retry-maxtimeout=2000",
            "--loglevel=error",
        ])
        .arg(format!("tsrs@{TSRS_VERSION}"));
    let output = run_bounded(install, "npm", NPM_INSTALL_TIMEOUT)?;
    if !output.status.success() {
        return Err(InstallFailure::NpmFailed {
            code: output.status.code().unwrap_or(-1),
            stderr: stderr_head(&output.stderr),
        });
    }
    let lint_bin = prefix.join("node_modules/.bin").join(LINT_BIN);
    let found = installed_package(&lint_bin, "tsrs").map(|package| package.version);
    if found.as_deref() != Some(TSRS_VERSION) {
        return Err(InstallFailure::WrongVersion { found });
    }
    // `tsrs --version` runs only when npm installed the `@tsrs/<platform>`
    // binary, an optional dependency.
    let mut probe = Command::new(prefix.join("node_modules/.bin/tsrs"));
    probe.arg("--version");
    let output = run_bounded(probe, "tsrs --version", VERSION_PROBE_TIMEOUT)?;
    if !output.status.success() {
        return Err(InstallFailure::NoNativeBinary {
            stderr: stderr_head(&output.stderr),
        });
    }
    Ok(())
}

/// Run `command` without stdin, killed past `timeout`.
fn run_bounded(
    mut command: Command,
    program: &'static str,
    timeout: Duration,
) -> Result<std::process::Output, InstallFailure> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| InstallFailure::NotStarted { program, error })?;
    drain_and_wait(child, timeout)
        .map_err(|error| InstallFailure::Wait { program, error })?
        .ok_or(InstallFailure::TimedOut {
            program,
            seconds: timeout.as_secs(),
        })
}

/// The first lines of a subprocess's stderr, on one line.
/// npm states the error code and the failed request there.
fn stderr_head(stderr: &[u8]) -> String {
    const LINES_MAX: usize = 4;
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(LINES_MAX)
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::toolchain::test_support::{canonical_tmp, install_package, write_executable};

    #[test]
    fn install_cmd_pins_the_managed_version() {
        assert!(INSTALL_CMD.ends_with(&format!("tsrs@{TSRS_VERSION}")));
    }

    /// A fake npm whose install copies a tsrs `version` tree into `--prefix`.
    /// `tsrs --version` runs `tsrs_script`. Each call appends to `calls.log`.
    struct FakeNpm {
        bin_dir: PathBuf,
        calls: PathBuf,
    }

    impl FakeNpm {
        fn new(root: &Path, version: &str, tsrs_script: &str, extra: &str) -> Self {
            let template = root.join("npm-template");
            install_package(&template, "tsrs", version, LINT_BIN);
            write_executable(&template.join("node_modules/tsrs/bin/tsrs"), tsrs_script);
            std::os::unix::fs::symlink(
                "../tsrs/bin/tsrs",
                template.join("node_modules/.bin/tsrs"),
            )
            .unwrap();
            let bin_dir = root.join("npm-bin");
            let calls = root.join("calls.log");
            write_executable(
                &bin_dir.join("npm"),
                &format!(
                    "echo \"$*\" >> '{calls}'\n\
                     prefix=\n\
                     while [ $# -gt 0 ]; do [ \"$1\" = --prefix ] && prefix=\"$2\"; shift; done\n\
                     {extra}\n\
                     /bin/cp -RP '{template}/node_modules' \"$prefix/\"",
                    calls = calls.display(),
                    template = template.display(),
                ),
            );
            Self { bin_dir, calls }
        }

        fn working(root: &Path) -> Self {
            Self::new(root, TSRS_VERSION, "echo 'Version 7.1.2'", "")
        }

        fn call_count(&self) -> usize {
            std::fs::read_to_string(&self.calls).map_or(0, |log| log.lines().count())
        }
    }

    fn path_of(dirs: &[&Path]) -> std::ffi::OsString {
        std::env::join_paths(dirs).unwrap()
    }

    /// A user install of tsrs `version` in `root`; returns its `.bin` dir.
    fn tsrs_at(root: &Path, version: &str) -> PathBuf {
        install_package(root, "tsrs", version, LINT_BIN);
        root.join("node_modules/.bin")
    }

    #[test]
    fn local_tsrs_beats_path_and_managed() {
        let (_tmp, tmp) = canonical_tmp();
        let project = tmp.join("proj");
        tsrs_at(&project, "7.1.0");
        let global = tsrs_at(&tmp.join("global"), "7.1.2");
        let managed = tmp.join("cache");
        tsrs_at(&managed.join(TSRS_VERSION), TSRS_VERSION);

        let tsrs = find(&project, Some(&path_of(&[&global])), &managed).expect("a tsrs");

        assert_eq!(tsrs.lint_bin, project.join("node_modules/.bin/tsrs-lint"));
        assert_eq!(tsrs.package_dir, project.join("node_modules/tsrs"));
        assert_eq!(tsrs.version, "7.1.0");
    }

    #[test]
    fn path_tsrs_beats_managed() {
        let (_tmp, tmp) = canonical_tmp();
        let global = tsrs_at(&tmp.join("global"), "7.1.2");
        let managed = tmp.join("cache");
        tsrs_at(&managed.join(TSRS_VERSION), TSRS_VERSION);

        let tsrs = find(&tmp.join("proj"), Some(&path_of(&[&global])), &managed).expect("a tsrs");

        assert_eq!(tsrs.lint_bin, global.join(LINT_BIN));
        assert_eq!(tsrs.version, "7.1.2");
        assert!(tsrs.repair_hint().contains(INSTALL_CMD), "{}", tsrs.repair_hint());
    }

    #[test]
    fn too_old_local_tsrs_falls_through_to_the_first_path_tsrs() {
        let (_tmp, tmp) = canonical_tmp();
        let project = tmp.join("proj");
        tsrs_at(&project, "7.1.0-rc.4");
        let global = tsrs_at(&tmp.join("global"), "7.1.0");

        let tsrs = find(&project, Some(&path_of(&[&global])), &tmp.join("cache")).expect("a tsrs");

        assert_eq!(tsrs.lint_bin, global.join(LINT_BIN));
    }

    #[test]
    fn too_old_everywhere_installs_the_managed_tsrs() {
        let (_tmp, tmp) = canonical_tmp();
        let project = tmp.join("proj");
        tsrs_at(&project, "7.0.3");
        let global = tsrs_at(&tmp.join("global"), "0.21.0-ts7.1.0-beta");
        let npm = FakeNpm::working(&tmp);
        let path = path_of(&[&global, &npm.bin_dir]);
        let managed = tmp.join("cache");

        assert!(find(&project, Some(&path), &managed).is_none());
        let tsrs = provision(Some(&path), &managed).expect("managed tsrs");

        assert_eq!(tsrs.lint_bin, managed.join("7.1.0/node_modules/.bin/tsrs-lint"));
        assert_eq!(tsrs.package_dir, managed.join("7.1.0/node_modules/tsrs"));
        assert_eq!(tsrs.version, TSRS_VERSION);
        assert!(tsrs.repair_hint().contains("delete"), "{}", tsrs.repair_hint());
    }

    #[test]
    fn tsgolint_on_path_is_never_used() {
        let (_tmp, tmp) = canonical_tmp();
        install_package(&tmp.join("global"), "oxlint-tsgolint", "0.21.1", "tsgolint");
        let npm = FakeNpm::working(&tmp);
        let path = path_of(&[&tmp.join("global/node_modules/.bin"), &npm.bin_dir]);
        let managed = tmp.join("cache");

        assert!(find(&tmp.join("proj"), Some(&path), &managed).is_none());
        let tsrs = provision(Some(&path), &managed).expect("managed tsrs");

        assert!(tsrs.lint_bin.ends_with("node_modules/.bin/tsrs-lint"));
        assert!(tsrs.lint_bin.starts_with(&managed));
    }

    #[test]
    fn managed_install_runs_npm_once() {
        let (_tmp, tmp) = canonical_tmp();
        let npm = FakeNpm::working(&tmp);
        let path = path_of(&[&npm.bin_dir]);
        let managed = tmp.join("cache");

        let first = provision(Some(&path), &managed).expect("first run installs");
        let second = find(&tmp.join("proj"), Some(&path), &managed).expect("later runs find it");

        assert_eq!(npm.call_count(), 1);
        assert_eq!(first.lint_bin, second.lint_bin);
        assert!(managed.join("7.1.0/node_modules/.bin/tsrs-lint").is_file());
        let args = std::fs::read_to_string(&npm.calls).unwrap();
        assert!(args.contains("--include=optional"), "{args}");
        assert!(args.contains("--global=false"), "{args}");
        assert!(args.trim_end().ends_with("tsrs@7.1.0"), "{args}");
    }

    #[test]
    fn concurrent_resolves_install_once() {
        let (_tmp, tmp) = canonical_tmp();
        let npm = FakeNpm::new(&tmp, TSRS_VERSION, "exit 0", "/bin/sleep 0.3");
        let path = path_of(&[&npm.bin_dir]);
        let managed = tmp.join("cache");

        let lint_bins: Vec<PathBuf> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| provision(Some(&path), &managed).expect("tsrs").lint_bin))
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });

        assert_eq!(npm.call_count(), 1);
        assert!(lint_bins.iter().all(|bin| *bin == lint_bins[0]), "{lint_bins:?}");
    }

    #[test]
    fn leftover_install_dir_is_cleaned_and_reinstalled() {
        let (_tmp, tmp) = canonical_tmp();
        let npm = FakeNpm::working(&tmp);
        let managed = tmp.join("cache");
        std::fs::create_dir_all(managed.join(".install-killed/node_modules")).unwrap();
        // A half-written version dir: its package lacks the `.bin` link.
        std::fs::create_dir_all(managed.join("7.1.0/node_modules/tsrs")).unwrap();

        assert!(find(&tmp.join("proj"), None, &managed).is_none());
        let tsrs = provision(Some(&path_of(&[&npm.bin_dir])), &managed).expect("reinstalled");

        assert_eq!(tsrs.version, TSRS_VERSION);
        assert!(!managed.join(".install-killed").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&managed)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(STAGING_PREFIX))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn npm_failure_is_one_actionable_error() {
        let (_tmp, tmp) = canonical_tmp();
        write_executable(
            &tmp.join("npm-bin/npm"),
            "echo 'npm error code ECONNREFUSED' >&2\necho 'npm error network down' >&2\nexit 1",
        );
        let managed = tmp.join("cache");

        let err = provision(Some(&path_of(&[&tmp.join("npm-bin")])), &managed)
            .expect_err("a failed npm stops the run");

        assert!(matches!(err, ToolchainError::Unusable { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("npm exited 1"), "{msg}");
        assert!(msg.contains("ECONNREFUSED | npm error network down"), "{msg}");
        assert!(msg.contains(INSTALL_CMD), "{msg}");
        assert!(!managed.join(TSRS_VERSION).exists());
    }

    #[test]
    fn missing_npm_is_missing_error() {
        let (_tmp, tmp) = canonical_tmp();

        let err = provision(Some(OsStr::new("")), &tmp.join("cache")).expect_err("no npm");

        assert!(
            matches!(&err, ToolchainError::Missing { what, install_cmd }
                if what.contains("npm was not found") && install_cmd.starts_with(INSTALL_CMD)),
            "{err:?}"
        );
    }

    #[test]
    fn install_that_lacks_the_platform_binary_is_rejected() {
        let (_tmp, tmp) = canonical_tmp();
        let npm = FakeNpm::new(&tmp, TSRS_VERSION, "echo 'no @tsrs/darwin-arm64' >&2; exit 1", "");
        let managed = tmp.join("cache");

        let err = provision(Some(&path_of(&[&npm.bin_dir])), &managed)
            .expect_err("a tsrs that does not run is no install");

        assert!(err.to_string().contains("platform binary"), "{err}");
        assert!(!managed.join(TSRS_VERSION).exists());
    }

    #[test]
    fn npm_installing_another_version_is_rejected() {
        let (_tmp, tmp) = canonical_tmp();
        let npm = FakeNpm::new(&tmp, "7.2.0", "exit 0", "");
        let managed = tmp.join("cache");

        let err = provision(Some(&path_of(&[&npm.bin_dir])), &managed)
            .expect_err("only the pinned version is installed");

        assert!(err.to_string().contains("npm installed no tsrs 7.1.0"), "{err}");
        assert!(!managed.join(TSRS_VERSION).exists());
    }
}
