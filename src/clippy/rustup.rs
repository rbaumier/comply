//! Picks the toolchain cargo runs for a workspace.
//! A toolchain file above the repository must not pick it.
//! Nor may the caller's `RUSTUP_TOOLCHAIN` or `PATH`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use crate::output::path_line;
use crate::runner_helpers::{PROBE_TIMEOUT, excerpt, run_bounded};
use crate::toolchain::ToolchainError;

/// The toolchain files rustup reads in a directory.
/// It prefers the first when both exist.
const TOOLCHAIN_FILES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];

/// How rustup installs itself.
const RUSTUP_INSTALL: &str = "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh";

/// The toolchain cargo runs for a workspace.
pub(crate) struct Toolchain {
    /// rustup's name for it.
    pub(crate) channel: String,
    /// The directory of its cargo and rustc.
    bin: PathBuf,
}

impl Toolchain {
    /// The path of its binary `name`.
    pub(crate) fn binary(&self, name: &str) -> PathBuf {
        self.bin
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    }

    /// The path of its tool `name`, which must exist.
    /// Absent, the error names the component to add.
    pub(crate) fn tool(&self, name: &str) -> Result<PathBuf, ToolchainError> {
        let tool = self.binary(name);
        if tool.is_file() {
            return Ok(tool);
        }
        let component = name.strip_prefix("cargo-").unwrap_or(name);
        Err(ToolchainError::Missing {
            what: format!(
                "the {} toolchain has no {name}: comply runs it only from {}",
                self.channel,
                path_line(&tool)
            ),
            install_cmd: format!(
                "rustup component add {component} --toolchain {}",
                self.channel
            ),
        })
    }

    /// The caller's `PATH`, behind this toolchain's directory.
    pub(crate) fn path_first(&self) -> Result<std::ffi::OsString, ToolchainError> {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(self.bin.clone()).chain(std::env::split_paths(&inherited));
        std::env::join_paths(dirs).map_err(|err| ToolchainError::Unusable {
            what: format!(
                "comply could not put {} first on PATH: {err}",
                path_line(&self.bin)
            ),
        })
    }
}

/// The toolchain `workspace` pins.
/// The nearest toolchain file in its repository names it.
/// Else rustup's default does.
/// rustup says where it sits.
pub(crate) fn pinned_toolchain(workspace: &Path) -> Result<Toolchain, ToolchainError> {
    let channel = match repo_channel(workspace)? {
        Some(channel) => channel,
        None => default_toolchain()?,
    };
    let bin = toolchain_bin(&channel)?;
    Ok(Toolchain { channel, bin })
}

/// cargo's home: `CARGO_HOME`, else `~/.cargo`.
/// cargo reads its global config there.
pub(crate) fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")))
}

/// The binary `name` in `cargo_home`'s `bin`.
/// rustup and `cargo install` put their binaries there.
/// `PATH` never picks it: a caller leads it anywhere.
/// Absent, the error names that path.
pub(crate) fn installed_tool(name: &str, install_cmd: &str) -> Result<PathBuf, ToolchainError> {
    let home = cargo_home().filter(|home| home.is_absolute());
    let home = home.ok_or_else(|| ToolchainError::Unusable {
        what: format!("comply finds {name} in CARGO_HOME, which must be an absolute path"),
    })?;
    let tool = home
        .join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if tool.is_file() {
        return Ok(tool);
    }
    Err(ToolchainError::Missing {
        what: format!(
            "{name} is required to lint Rust. comply runs it only from {}, where it is missing",
            path_line(&tool)
        ),
        install_cmd: install_cmd.to_owned(),
    })
}

/// The directory where rustup keeps the binaries of `channel`.
/// rustup may first install a missing channel.
/// Its proxy would too.
fn toolchain_bin(channel: &str) -> Result<PathBuf, ToolchainError> {
    let output = rustup(&["which", "--toolchain", channel, "cargo"])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let cargo = Path::new(stdout.trim());
    let bin = cargo
        .parent()
        .filter(|_| output.status.success() && cargo.is_absolute());
    bin.map(Path::to_path_buf)
        .ok_or_else(|| ToolchainError::Unusable {
            what: format!(
                "rustup found no cargo in the {channel} toolchain: {}",
                excerpt(&output.stderr)
            ),
        })
}

/// Runs `rustup args`, within the probe timeout.
/// rustup checks the caller's `RUSTUP_TOOLCHAIN`, even under `--toolchain`.
fn rustup(args: &[&str]) -> Result<Output, ToolchainError> {
    let mut cmd = Command::new(installed_tool("rustup", RUSTUP_INSTALL)?);
    cmd.args(args).env_remove("RUSTUP_TOOLCHAIN");
    let label = format!("rustup {}", args.join(" "));
    let unusable = |what: String| ToolchainError::Unusable { what };
    run_bounded(&mut cmd, PROBE_TIMEOUT, &label)
        .map_err(|err| unusable(format!("{err:#}")))?
        .ok_or_else(|| unusable(format!("{label} ran past {}s", PROBE_TIMEOUT.as_secs())))
}

/// The channel of the nearest toolchain file in the repository.
fn repo_channel(workspace: &Path) -> Result<Option<String>, ToolchainError> {
    let candidates = crate::files::ancestors_in_repo(workspace)
        .flat_map(|dir| TOOLCHAIN_FILES.map(|name| dir.join(name)));
    for path in candidates {
        match toolchain_file_text(&path) {
            Ok(text) => return channel_of(&path, &text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // rustup looks in the next file, then further up.
            }
            Err(err) => {
                let what = format!("comply cannot read {}: {err}", path_line(&path));
                return Err(ToolchainError::Unusable { what });
            }
        }
    }
    Ok(None)
}

/// The text of the toolchain file at `path`.
/// A staged run reads it from the index.
pub(crate) fn toolchain_file_text(path: &Path) -> std::io::Result<String> {
    crate::index_view::read_to_string(path)
}

/// The channel the toolchain file at `path` names.
/// rustup reads a one-line `rust-toolchain` as a channel.
/// It reads anything else as TOML.
/// It refuses an empty file.
/// A path is refused, since rustup would run its binaries.
fn channel_of(path: &Path, text: &str) -> Result<Option<String>, ToolchainError> {
    if text.trim().is_empty() {
        let what = format!(
            "{} is empty, so rustup would refuse it too",
            path_line(path)
        );
        return Err(ToolchainError::Unusable { what });
    }
    let is_legacy = path
        .file_name()
        .is_some_and(|name| name == TOOLCHAIN_FILES[0]);
    let channel = if is_legacy && text.lines().count() == 1 {
        Some(text.trim().to_owned())
    } else {
        toml_channel(path, text)?
    };
    let is_path = channel
        .as_deref()
        .is_some_and(|channel| channel.contains(['/', '\\']));
    if is_path {
        return Err(named_by_path(path, "names a path, as toolchain.path does"));
    }
    Ok(channel)
}

/// The `toolchain.channel` of the `rust-toolchain.toml` at `path`.
fn toml_channel(path: &Path, text: &str) -> Result<Option<String>, ToolchainError> {
    let Ok(file) = text.parse::<toml::Table>() else {
        let what = format!(
            "{} is not valid TOML, so rustup would refuse it too",
            path_line(path)
        );
        return Err(ToolchainError::Unusable { what });
    };
    let toolchain = file.get("toolchain");
    if toolchain.and_then(|section| section.get("path")).is_some() {
        return Err(named_by_path(path, "sets toolchain.path"));
    }
    let channel = toolchain.and_then(|section| section.get("channel"));
    Ok(channel.and_then(toml::Value::as_str).map(str::to_owned))
}

/// Refuses the file at `path`, which names a toolchain path.
fn named_by_path(path: &Path, how: &str) -> ToolchainError {
    ToolchainError::Unusable {
        what: format!(
            "{} {how}. rustup would run whatever binaries sit there: name a channel instead",
            path_line(path)
        ),
    }
}

/// rustup's default toolchain, asked once per process.
fn default_toolchain() -> Result<String, ToolchainError> {
    static DEFAULT: OnceLock<Result<String, ToolchainError>> = OnceLock::new();
    DEFAULT.get_or_init(ask_rustup_default).clone()
}

/// Runs `rustup default`.
/// It reads neither the cwd nor `RUSTUP_TOOLCHAIN`.
fn ask_rustup_default() -> Result<String, ToolchainError> {
    let output = rustup(&["default"])?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let name = stdout.split_whitespace().next();
    match name.filter(|_| output.status.success()) {
        Some(name) => Ok(name.to_owned()),
        None => Err(ToolchainError::Unusable {
            what: format!(
                "rustup default named no toolchain: {}. \
                 Set one with `rustup default stable`, or pin a channel in rust-toolchain.toml",
                excerpt(&output.stderr)
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // rustup reads a one-line `rust-toolchain` as a channel.
    // A `rust-toolchain.toml` is TOML, whatever its length.
    #[test]
    fn a_toolchain_file_names_its_channel_as_rustup_reads_it() {
        let cases = [
            ("rust-toolchain", "1.85.0\n", Some("1.85.0")),
            (
                "rust-toolchain",
                "  nightly-2026-01-01  ",
                Some("nightly-2026-01-01"),
            ),
            (
                "rust-toolchain",
                "[toolchain]\nchannel = \"stable\"\n",
                Some("stable"),
            ),
            (
                "rust-toolchain",
                "[toolchain]\ncomponents = [\"clippy\"]\n",
                None,
            ),
            (
                "rust-toolchain.toml",
                "toolchain.channel = \"1.85.0\"\n",
                Some("1.85.0"),
            ),
        ];
        for (name, text, channel) in cases {
            let named = channel_of(Path::new(name), text).unwrap();
            assert_eq!(named.as_deref(), channel, "{name}: {text:?}");
        }
    }

    // rustup refuses an empty toolchain file.
    #[test]
    fn an_empty_toolchain_file_is_refused() {
        for name in TOOLCHAIN_FILES {
            for text in ["", "\n", "  \n\n"] {
                let why = channel_of(Path::new(name), text).unwrap_err().to_string();
                assert!(why.contains("is empty"), "{name}: {text:?}: {why}");
            }
        }
    }

    // A missing tool names its own toolchain's remedy.
    #[test]
    fn a_missing_tool_names_its_toolchain() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let toolchain = Toolchain {
            channel: "comply-x".to_owned(),
            bin: dir.path().to_path_buf(),
        };
        let why = toolchain.tool("cargo-clippy").unwrap_err().to_string();
        let remedy = "rustup component add clippy --toolchain comply-x";
        assert!(why.contains(remedy), "{why}");
        assert!(!why.contains("PATH"), "{why}");
    }

    // Both forms of a path run binaries from anywhere.
    #[test]
    fn a_toolchain_named_by_path_is_refused() {
        for text in [
            "[toolchain]\npath = \"/opt/tc\"\n",
            "/opt/tc\n",
            "[toolchain]\nchannel = \"../tc\"\n",
            "C:\\tc\n",
        ] {
            let why = channel_of(Path::new("rust-toolchain"), text).unwrap_err();
            let why = why.to_string();
            assert!(why.contains("toolchain.path"), "{text:?}: {why}");
        }
    }

    #[test]
    fn a_toolchain_file_rustup_cannot_parse_is_refused() {
        let path = Path::new("rust-toolchain.toml");
        let why = channel_of(path, "[toolchain\nchannel = 1\n").unwrap_err();
        let why = why.to_string();
        assert!(why.contains("not valid TOML"), "{why}");
    }

    // In one directory, `rust-toolchain` wins, as in rustup.
    #[test]
    fn the_nearest_toolchain_file_wins_and_the_legacy_name_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = dir.path();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let workspace = repo.join("crates/app");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            repo.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"a\"\n",
        )
        .unwrap();
        assert_eq!(repo_channel(&workspace).unwrap().as_deref(), Some("a"));
        std::fs::write(repo.join("rust-toolchain"), "b\n").unwrap();
        assert_eq!(repo_channel(&workspace).unwrap().as_deref(), Some("b"));
        std::fs::write(
            workspace.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"c\"\n",
        )
        .unwrap();
        assert_eq!(repo_channel(&workspace).unwrap().as_deref(), Some("c"));
    }

    // A file above the repository root is not the repo's.
    #[test]
    fn a_toolchain_file_above_the_repository_is_not_read() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("rust-toolchain.toml"),
            "[toolchain]\npath = \"/x\"\n",
        )
        .unwrap();
        let repo = dir.path().join("repo");
        crate::files::git_init(&repo);
        assert_eq!(repo_channel(&repo).unwrap(), None);
    }
}
