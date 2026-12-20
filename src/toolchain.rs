//! Mandatory external toolchains.
//!
//! comply delegates rules to programs it does not own.
//! clippy, cargo-shear and oxlint are three of them.
//! tsrs, the TypeScript 7 checker behind every type-aware rule, is the fourth;
//! comply installs it itself when no usable one is found (see `crate::tsrs`).
//! None is optional: skipping one would silently under-report.
//! comply refuses to run rather than print a false "clean".
//!
//! A refusal is a diagnosis, not a crash. This type is what every refusal
//! raises, so `main` can answer with the remedy instead of a bug-report banner.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use wait_timeout::ChildExt;

/// A toolchain comply requires but cannot use.
#[derive(Debug, thiserror::Error)]
pub enum ToolchainError {
    /// Absent, and one command installs it.
    #[error("{what}.\nInstall it with: {install_cmd}")]
    Missing { what: String, install_cmd: String },

    /// A gap comply can name but no single command closes.
    /// An interpreter with no one-line install, a checker API that won't start.
    #[error("{what}.")]
    Unusable { what: String },

    /// Installed, but older than comply's minimum version.
    #[error(
        "{tool} {found} at {} is too old (need >= {required}). Install: {install_cmd}",
        path.display()
    )]
    Outdated {
        tool: &'static str,
        found: String,
        path: std::path::PathBuf,
        required: &'static str,
        install_cmd: &'static str,
    },
}

/// `VersionReq` and `Comparator` refuse every prerelease.
/// The floor is therefore a plain `Version`, compared by precedence.
pub(crate) fn require_at_least(
    tool: &'static str,
    found: &str,
    path: &Path,
    required: &'static str,
    install_cmd: &'static str,
) -> Result<(), ToolchainError> {
    let found_version = semver::Version::parse(found).map_err(|_| ToolchainError::Unusable {
        what: format!(
            "{tool} at {} reports version `{found}`, which is not a semantic version",
            path.display()
        ),
    })?;
    let floor = semver::Comparator::parse(&format!(">={required}")).map_err(|_| {
        ToolchainError::Unusable {
            what: format!("comply's {tool} floor `{required}` is not a version"),
        }
    })?;
    let floor = semver::Version {
        major: floor.major,
        minor: floor.minor.unwrap_or(0),
        patch: floor.patch.unwrap_or(0),
        pre: floor.pre,
        build: semver::BuildMetadata::EMPTY,
    };
    if found_version >= floor {
        return Ok(());
    }
    Err(ToolchainError::Outdated {
        tool,
        found: found.to_owned(),
        path: path.to_path_buf(),
        required,
        install_cmd,
    })
}

/// `node_modules/.bin/<name>` in `start` or its nearest ancestor holding one.
pub(crate) fn nearest_local_bin(start: &Path, name: &str) -> Option<PathBuf> {
    let start = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    start
        .ancestors()
        .map(|dir| dir.join("node_modules/.bin").join(name))
        .find(|bin| bin.is_file())
}

pub(crate) fn find_on_path(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path_env?)
        .map(|dir| dir.join(name))
        .find(|bin| bin.is_file())
}

/// An npm package found behind one of its bins.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InstalledPackage {
    /// The directory holding the package's `package.json`.
    pub dir: PathBuf,
    pub version: String,
}

/// The `package` owning `bin`.
///
/// npm links `bin` into the package. A pnpm shim stays in `.bin`.
/// Each ancestor therefore also probes its `node_modules/<package>`.
pub(crate) fn installed_package(bin: &Path, package: &str) -> Option<InstalledPackage> {
    let bin = std::fs::canonicalize(bin).ok()?;
    bin.parent()?.ancestors().find_map(|dir| {
        let read = |dir: PathBuf| -> Option<(PathBuf, serde_json::Value)> {
            let manifest = std::fs::read_to_string(dir.join("package.json")).ok()?;
            Some((dir, serde_json::from_str(&manifest).ok()?))
        };
        let (dir, manifest) = read(dir.to_path_buf())
            .filter(|(_, manifest)| manifest["name"] == package)
            .or_else(|| read(dir.join("node_modules").join(package)))?;
        let version = manifest["version"].as_str()?.to_owned();
        Some(InstalledPackage { dir, version })
    })
}

/// Wait for `child` up to `timeout`, draining its stdout/stderr on dedicated
/// threads. Returns `Ok(None)` if the child was killed for exceeding `timeout`.
///
/// The threads are load-bearing: `wait_timeout` only polls the process and
/// never reads the pipes, so a child that writes past the OS pipe buffer
/// (~64 KiB) blocks on `write()` and can never exit — a deadlock that surfaces
/// as a spurious timeout on any project with enough diagnostics to overflow it.
pub(crate) fn drain_and_wait(
    mut child: std::process::Child,
    timeout: Duration,
) -> anyhow::Result<Option<std::process::Output>> {
    let mut stdout_pipe = child.stdout.take().expect("child stdout must be piped");
    let mut stderr_pipe = child.stderr.take().expect("child stderr must be piped");
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let Some(status) = child
        .wait_timeout(timeout)
        .context("failed to wait for a toolchain subprocess")?
    else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        return Ok(None);
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(Some(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

/// Fake npm installs for the tests of every toolchain lookup.
#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    /// A canonical temp root, so symlinked tempdirs compare equal.
    pub(crate) fn canonical_tmp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    pub(crate) fn write_executable(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// npm layout: `root/node_modules/<package>/bin/<bin>`, linked from `.bin`
    /// by a relative link, as npm does, so the tree survives a move.
    pub(crate) fn install_package(root: &Path, package: &str, version: &str, bin: &str) -> PathBuf {
        let package_dir = root.join("node_modules").join(package);
        write_executable(&package_dir.join("bin").join(bin), "exit 0");
        std::fs::write(
            package_dir.join("package.json"),
            format!(r#"{{"name":"{package}","version":"{version}"}}"#),
        )
        .unwrap();
        let link = root.join("node_modules/.bin").join(bin);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(Path::new("..").join(package).join("bin").join(bin), &link)
        .unwrap();
        link
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_renders_the_install_command_on_its_own_line() {
        let err = ToolchainError::Missing {
            what: "oxlint is required but was not found".to_owned(),
            install_cmd: "npm install -g oxlint".to_owned(),
        };
        assert_eq!(
            err.to_string(),
            "oxlint is required but was not found.\nInstall it with: npm install -g oxlint"
        );
    }

    #[test]
    fn unusable_renders_a_single_sentence() {
        let err = ToolchainError::Unusable {
            what: "`node` was not found".to_owned(),
        };
        assert_eq!(err.to_string(), "`node` was not found.");
    }

    #[test]
    fn outdated_renders_tool_version_path_floor_and_install() {
        let err = ToolchainError::Outdated {
            tool: "oxlint",
            found: "1.80.0".to_owned(),
            path: "/usr/local/bin/oxlint".into(),
            required: "1.92",
            install_cmd: "npm install -g oxlint",
        };
        assert_eq!(
            err.to_string(),
            "oxlint 1.80.0 at /usr/local/bin/oxlint is too old (need >= 1.92). \
             Install: npm install -g oxlint"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nearest_local_bin_is_the_closest_node_modules_bin_up_from_start() {
        use test_support::{canonical_tmp, install_package};
        let (_tmp, tmp) = canonical_tmp();
        let project = tmp.join("proj");
        let nested = project.join("packages/app");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(nearest_local_bin(&nested, "tsrs-lint"), None);

        let root_bin = install_package(&project, "tsrs", "7.1.0", "tsrs-lint");
        assert_eq!(nearest_local_bin(&nested, "tsrs-lint"), Some(root_bin));

        let nested_bin = install_package(&nested, "tsrs", "7.1.0", "tsrs-lint");
        assert_eq!(nearest_local_bin(&nested, "tsrs-lint"), Some(nested_bin));
        assert_eq!(nearest_local_bin(&nested, "tsgolint"), None);
    }

    #[cfg(unix)]
    #[test]
    fn installed_package_resolves_an_npm_link_and_a_pnpm_shim() {
        use test_support::{canonical_tmp, install_package, write_executable};
        let (_tmp, tmp) = canonical_tmp();
        let npm = tmp.join("npm");
        let link = install_package(&npm, "tsrs", "7.1.0", "tsrs-lint");
        // pnpm: a shell shim in `.bin`, the package beside it.
        let pnpm = tmp.join("pnpm");
        install_package(&pnpm, "tsrs", "7.1.2", "tsrs");
        let shim = pnpm.join("node_modules/.bin/tsrs-lint");
        write_executable(&shim, "exec node ../tsrs/bin/tsrs-lint");

        for (bin, root, version) in [(link, npm, "7.1.0"), (shim, pnpm, "7.1.2")] {
            assert_eq!(
                installed_package(&bin, "tsrs"),
                Some(InstalledPackage {
                    dir: root.join("node_modules/tsrs"),
                    version: version.to_owned(),
                })
            );
            assert_eq!(installed_package(&bin, "oxlint-tsgolint"), None);
        }
    }
}
