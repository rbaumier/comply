//! The JavaScript tools comply runs, pinned by hash.
//! `pins/` holds each archive's sha512, then each file's sha256.
//! Every run rehashes every file before running any.

mod install;
mod lockfile;
mod node;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use rustc_hash::FxHashSet;

use crate::files::SourceFile;
use crate::output::path_line;
use crate::toolchain::ToolchainError;

/// One registry package, as published.
struct Pinned {
    /// Its npm name.
    name: &'static str,
    version: &'static str,
    /// The archive's sha512, then each file's sha256.
    manifest: &'static str,
}

/// The typescript-go build every release runs.
macro_rules! tsgo_version {
    () => {
        "7.0.0-dev.20260707.2"
    };
}

/// The package `name` at `version`, and its file in `pins/`.
macro_rules! pinned {
    ($name:expr, $file:expr, $version:expr) => {
        Pinned {
            name: $name,
            version: $version,
            manifest: include_str!(concat!("pins/", $file, "@", $version, ".sha256")),
        }
    };
}

/// oxlint, its tsgolint and typescript-go, built for each platform.
/// Per platform: Rust's OS and arch, then npm suffixes.
/// oxlint's module carries its own suffix, `-gnu` on Linux.
macro_rules! release {
    ($oxlint:expr, $tsgolint:expr, $tsgo:expr) => {
        release!($oxlint, $tsgolint, $tsgo;
            "macos" "aarch64" "darwin-arm64" "darwin-arm64",
            "macos" "x86_64" "darwin-x64" "darwin-x64",
            "linux" "x86_64" "linux-x64-gnu" "linux-x64",
            "linux" "aarch64" "linux-arm64-gnu" "linux-arm64")
    };
    ($oxlint:expr, $tsgolint:expr, $tsgo:expr;
     $($os:literal $arch:literal $binding:literal $suffix:literal),+) => {
        Release {
            oxlint: pinned!("oxlint", "oxlint", $oxlint),
            api: pinned!("@typescript/native-preview", "typescript+native-preview", $tsgo),
            natives: [$(Natives {
                os: $os,
                arch: $arch,
                binding: pinned!(
                    concat!("@oxlint/binding-", $binding),
                    concat!("oxlint+binding-", $binding),
                    $oxlint
                ),
                binding_file: concat!("oxlint.", $binding, ".node"),
                tsgolint: pinned!(
                    concat!("@oxlint-tsgolint/", $suffix),
                    concat!("oxlint-tsgolint+", $suffix),
                    $tsgolint
                ),
                tsgo: pinned!(
                    concat!("@typescript/native-preview-", $suffix),
                    concat!("typescript+native-preview-", $suffix),
                    $tsgo
                ),
            }),+],
        }
    };
}

/// The native builds of one platform.
struct Natives {
    /// Rust's names for its OS and architecture.
    os: &'static str,
    arch: &'static str,
    /// oxlint's Node module, and its file.
    binding: Pinned,
    binding_file: &'static str,
    tsgolint: Pinned,
    tsgo: Pinned,
}

/// Tools comply runs together, tested as one.
struct Release {
    oxlint: Pinned,
    /// The typescript-go API the sidecar imports.
    api: Pinned,
    natives: [Natives; 4],
}

/// How many releases comply pins.
const RELEASE_COUNT: usize = 3;

/// The release a project without a lockfile entry gets.
const DEFAULT: usize = 0;

/// Every release comply runs, the default first.
/// The others match lockfiles of existing projects.
/// Each pairs oxlint with the tsgolint of its day.
static RELEASES: [Release; RELEASE_COUNT] = [
    release!("1.90.0", "7.0.2005", tsgo_version!()),
    release!("1.83.0", "7.0.2001", tsgo_version!()),
    release!("1.81.0", "7.0.2001", tsgo_version!()),
];

/// oxlint's launcher, a Node script.
const OXLINT_BIN: &str = "bin/oxlint";
/// The typescript-go API modules the sidecar imports.
const API_SYNC: &str = "dist/api/sync/api.js";
const API_AST: &str = "dist/ast/index.js";
const TSGOLINT_BIN: &str = "tsgolint";
const TSGO_BIN: &str = "lib/tsgo";

/// The only `PATH` a tool gets.
const SYSTEM_PATH: &str = "/usr/bin:/bin";

/// The caller's variables a tool still gets.
/// `HOME` is not one: Node loads modules from `~/.node_modules`.
const KEPT_VARS: [&str; 2] = ["TMPDIR", "LANG"];

impl Release {
    /// Its build for this machine, if comply pins one.
    fn natives(&self) -> Option<&Natives> {
        // The gnu builds need a glibc.
        let is_libc_known = cfg!(not(target_os = "linux")) || cfg!(target_env = "gnu");
        self.natives.iter().find(|natives| {
            is_libc_known
                && natives.os == std::env::consts::OS
                && natives.arch == std::env::consts::ARCH
        })
    }

    /// The version it pins of `package`.
    fn version_of(&self, package: &str) -> Option<&'static str> {
        match package {
            "oxlint" => Some(self.oxlint.version),
            "oxlint-tsgolint" => self.natives.first().map(|natives| natives.tsgolint.version),
            "@typescript/native-preview" => Some(self.api.version),
            _ => None,
        }
    }

    /// Its versions, for a message.
    fn named(&self) -> String {
        let tsgolint = self.version_of("oxlint-tsgolint").unwrap_or("?");
        format!(
            "oxlint {} with oxlint-tsgolint {tsgolint} and @typescript/native-preview {}",
            self.oxlint.version, self.api.version
        )
    }
}

/// Where each verified tool of a release sits.
struct Installed {
    oxlint: PathBuf,
    api: PathBuf,
    binding: PathBuf,
    tsgolint: PathBuf,
    tsgo: PathBuf,
}

/// The verified tools of one release, with their node.
pub(crate) struct Tools {
    release: &'static Release,
    installed: &'static Installed,
    node: PathBuf,
}

impl Tools {
    /// `node` with a cleared environment, which no caller sets.
    pub(crate) fn node(&self) -> Command {
        let mut cmd = Command::new(&self.node);
        cmd.env_clear().env("PATH", SYSTEM_PATH);
        for name in KEPT_VARS {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd
    }

    /// `node` running oxlint, with the verified module and tsgolint.
    pub(crate) fn oxlint(&self) -> Command {
        let mut cmd = self.node();
        cmd.arg(&self.installed.oxlint)
            .env("NAPI_RS_NATIVE_LIBRARY_PATH", &self.installed.binding)
            .env("OXLINT_TSGOLINT_PATH", &self.installed.tsgolint);
        cmd
    }

    /// The API modules and the tsgo the sidecar runs.
    pub(crate) fn typescript_go(&self) -> [(&'static str, PathBuf); 3] {
        [
            ("api", self.installed.api.join(API_SYNC)),
            ("ast", self.installed.api.join(API_AST)),
            ("tsgo", self.installed.tsgo.clone()),
        ]
    }

    /// The tsgolint version oxlint runs.
    pub(crate) fn tsgolint_version(&self) -> &'static str {
        self.release.version_of("oxlint-tsgolint").unwrap_or("?")
    }
}

/// Whether comply pins its tools for this machine.
pub(crate) fn has_build() -> bool {
    RELEASES
        .get(DEFAULT)
        .is_some_and(|release| release.natives().is_some())
}

/// The tools to lint `files` with, verified in this run.
/// A lockfile may pick a pinned release, nothing else.
/// A node under a project root is refused.
pub(crate) fn tools(files: &[&SourceFile]) -> Result<Tools, ToolchainError> {
    let roots = roots_of(files);
    let index = release_for(&roots)?;
    let node = node::resolve(&roots)?;
    static VERIFIED: [OnceLock<Result<Installed, ToolchainError>>; RELEASE_COUNT] =
        [const { OnceLock::new() }; RELEASE_COUNT];
    let (Some(release), Some(verified)) = (RELEASES.get(index), VERIFIED.get(index)) else {
        return Err(ToolchainError::Unusable {
            what: format!("comply pins no release {index}"),
        });
    };
    let installed = verified.get_or_init(|| install(release)).as_ref();
    let installed = installed.map_err(ToolchainError::clone)?;
    Ok(Tools {
        release,
        installed,
        node,
    })
}

/// Downloads what `release` lacks, then checks every file.
fn install(release: &Release) -> Result<Installed, ToolchainError> {
    let Some(natives) = release.natives() else {
        return Err(ToolchainError::Unusable {
            what: format!(
                "comply pins no build of {} for {} {}",
                release.named(),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        });
    };
    let cache = crate::clippy::cache::user_cache_dir()?.join("comply/js-tools");
    install::no_modules_above(&cache)?;
    let dir = |pinned: &Pinned| install::verified(&cache, pinned);
    Ok(Installed {
        oxlint: dir(&release.oxlint)?.join(OXLINT_BIN),
        api: dir(&release.api)?,
        binding: dir(&natives.binding)?.join(natives.binding_file),
        tsgolint: dir(&natives.tsgolint)?.join(TSGOLINT_BIN),
        tsgo: dir(&natives.tsgo)?.join(TSGO_BIN),
    })
}

/// The project roots `files` sit in, each once.
fn roots_of(files: &[&SourceFile]) -> Vec<PathBuf> {
    let dirs: FxHashSet<PathBuf> = files
        .iter()
        .filter_map(|file| std::path::absolute(&file.path).ok())
        .filter_map(|path| path.parent().map(Path::to_path_buf))
        .collect();
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in &dirs {
        let root = root_of(dir);
        if !roots.iter().any(|known| known == root) {
            roots.push(root.to_path_buf());
        }
    }
    roots
}

/// The root of the project holding `dir`.
/// Its repository's, else the scanned directory, else `dir`.
/// The filesystem root is no project's: every node lies there.
fn root_of(dir: &Path) -> &Path {
    let is_project = |root: &&Path| root.parent().is_some();
    let in_repo = crate::files::ancestors_in_repo(dir)
        .last()
        .filter(is_project);
    let in_scan = || {
        crate::files::ancestors_in_scan(dir)
            .last()
            .filter(is_project)
    };
    in_repo.or_else(in_scan).unwrap_or(dir)
}

/// The release the lockfiles under `roots` name, else the default.
/// A version comply does not pin is refused, by file.
fn release_for(roots: &[PathBuf]) -> Result<usize, ToolchainError> {
    let mut named = Vec::new();
    for root in roots {
        named.extend(lockfile::named(root)?);
    }
    let fits = |release: &Release| {
        named
            .iter()
            .all(|entry| release.version_of(entry.package) == Some(entry.version.as_str()))
    };
    if let Some(index) = RELEASES.iter().position(fits) {
        return Ok(index);
    }
    let is_pinned = |entry: &&lockfile::Named| {
        RELEASES
            .iter()
            .any(|release| release.version_of(entry.package) == Some(entry.version.as_str()))
    };
    let stray = named
        .iter()
        .find(|entry| !is_pinned(entry))
        .or(named.first());
    let Some(entry) = stray else {
        return Ok(DEFAULT);
    };
    let pinned: Vec<String> = RELEASES.iter().map(Release::named).collect();
    Err(ToolchainError::Unusable {
        what: format!(
            "{} names {} {}, which comply does not pin.\n\
             comply runs only {}, each checked by hash. Name one of them there",
            path_line(&entry.file),
            entry.package,
            crate::output::one_line(&entry.version),
            pinned.join(", or ")
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pin that does not parse would refuse every run.
    #[test]
    fn every_pin_parses_and_names_its_entry_files() {
        let check = |pinned: &Pinned, entry: &str| {
            let hashes = install::hashes(pinned).expect(pinned.name);
            assert!(
                hashes.files.contains_key(entry),
                "{} lacks {entry}",
                pinned.name
            );
        };
        for release in &RELEASES {
            check(&release.oxlint, OXLINT_BIN);
            check(&release.api, API_SYNC);
            check(&release.api, API_AST);
            for natives in &release.natives {
                check(&natives.binding, natives.binding_file);
                check(&natives.tsgolint, TSGOLINT_BIN);
                check(&natives.tsgo, TSGO_BIN);
            }
        }
    }

    #[test]
    fn a_lockfile_version_comply_does_not_pin_is_refused_by_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let lock = "{\"packages\": {\"node_modules/oxlint\": {\"version\": \"1.58.0\"}}}\n";
        std::fs::write(dir.path().join("package-lock.json"), lock).unwrap();
        let why = release_for(&[dir.path().to_path_buf()]).unwrap_err();
        let why = why.to_string();
        assert!(
            why.contains("package-lock.json names oxlint 1.58.0"),
            "{why}"
        );
        assert!(
            why.contains("oxlint 1.90.0 with oxlint-tsgolint 7.0.2005"),
            "{why}"
        );
    }

    // Outside every repository and scan, a file's own directory.
    #[test]
    fn a_loose_directory_is_its_own_root() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(root_of(dir.path()), dir.path());
    }

    /// The release `yarn.lock` holding `lock` picks.
    fn picked(lock: &str) -> Result<usize, ToolchainError> {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("yarn.lock"), lock).unwrap();
        release_for(&[dir.path().to_path_buf()])
    }

    #[test]
    fn a_pinned_lockfile_version_or_none_picks_the_release() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(release_for(&[dir.path().to_path_buf()]).unwrap(), DEFAULT);
        let lock = "oxlint@^1.90.0:\n  version \"1.90.0\"\n";
        assert_eq!(picked(lock).unwrap(), DEFAULT);
        assert_eq!(picked("oxlint@1:\n  version \"1.83.0\"\n").unwrap(), 1);
        let lock = "oxlint@1:\n  version \"1.81.0\"\n\
                    oxlint-tsgolint@7:\n  version \"7.0.2001\"\n";
        assert_eq!(picked(lock).unwrap(), 2);
    }

    // Each version is pinned, but no release holds both.
    #[test]
    fn versions_of_different_releases_are_refused_together() {
        let lock = "oxlint@1:\n  version \"1.83.0\"\n\
                    oxlint-tsgolint@7:\n  version \"7.0.2005\"\n";
        let why = picked(lock).unwrap_err().to_string();
        assert!(why.contains("yarn.lock names oxlint 1.83.0"), "{why}");
    }

    #[test]
    fn a_typescript_go_build_comply_does_not_pin_is_refused() {
        let entry = "\"@typescript/native-preview@7\":\n  version ";
        let pinned = format!("{entry}\"{}\"\n", tsgo_version!());
        assert_eq!(picked(&pinned).unwrap(), DEFAULT);
        let lock = format!("{entry}\"7.0.0-dev.20250101.1\"\n");
        let why = picked(&lock).unwrap_err().to_string();
        assert!(
            why.contains("names @typescript/native-preview 7.0.0-dev.20250101.1"),
            "{why}"
        );
    }
}
