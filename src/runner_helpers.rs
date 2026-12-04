//! Shared helpers for the external-tool subprocess runners.
//! Each tool runs bounded in time and output.
//! A source file's cargo workspace is found here too.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;

use crate::files::SourceFile;
use crate::toolchain::ToolchainError;

/// How long a version probe may run.
/// A rustup proxy may first install a pinned toolchain.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(300);

/// How long one git query may run.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Most bytes comply keeps from one tool stream.
pub(crate) const OUTPUT_BYTES: u64 = 256 * 1024 * 1024;

/// Cap, in characters, on the tool output an error quotes.
pub(crate) const OUTPUT_EXCERPT_CHARS: usize = 2000;

/// How long a stream may outlive its tool.
/// A process the tool started may hold it.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Runs `cmd` with its output captured, for at most `timeout`.
/// `None` when it ran past `timeout` and was killed.
pub(crate) fn run_bounded(
    cmd: &mut Command,
    timeout: Duration,
    tool: &str,
) -> Result<Option<Output>> {
    run_capped(cmd, None, timeout, tool, OUTPUT_BYTES)
}

/// `run_bounded`, fed `stdin`, keeping `cap` bytes of each stream.
/// Each stream is read on its own thread.
/// A tool blocked on a full pipe never exits.
pub(crate) fn run_capped(
    cmd: &mut Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    tool: &str,
    cap: u64,
) -> Result<Option<Output>> {
    let input = if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = crate::process_group::spawn(
        cmd.stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .map_err(|error| launch_failure(tool, Path::new(cmd.get_program()), &error))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A tool that never reads must not block comply.
        std::thread::spawn(move || pipe.write_all(&bytes));
    }
    let readers = [
        spawn_reader(child.stdout.take(), cap),
        spawn_reader(child.stderr.take(), cap),
    ];
    let streams = drain(&mut child, &readers, timeout, tool, cap);
    let status =
        crate::process_group::reap(&mut child).map_err(|error| wait_failure(tool, &error))?;
    let Some([stdout, stderr]) = streams? else {
        return Ok(None);
    };
    Ok(Some(Output {
        status,
        stdout,
        stderr,
    }))
}

/// Both streams of `child`, once it exits within `timeout`.
/// `None` when it outstayed it: its group is killed.
/// Its leader stays unreaped, keeping the group id.
fn drain(
    child: &mut Child,
    readers: &[mpsc::Receiver<Kept>; 2],
    timeout: Duration,
    tool: &str,
    cap: u64,
) -> Result<Option<[Vec<u8>; 2]>> {
    let did_exit =
        crate::process_group::wait_exit(child, timeout).map_err(|error| wait_failure(tool, &error));
    if !matches!(did_exit, Ok(true)) {
        crate::process_group::kill(child);
        child.kill().ok();
        return did_exit.map(|_| None).map_err(Into::into);
    }
    let [stdout, stderr] = readers;
    let stdout = collect(stdout, tool, "stdout", cap, child)?;
    let stderr = collect(stderr, tool, "stderr", cap, child)?;
    Ok(Some([stdout, stderr]))
}

/// A stream's kept bytes, and whether it overflowed.
type Kept = (Vec<u8>, bool);

/// Reads `pipe` on a thread, keeping its first `cap` bytes.
/// The rest is drained, so the tool never blocks.
fn spawn_reader(pipe: Option<impl Read + Send + 'static>, cap: u64) -> mpsc::Receiver<Kept> {
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut did_overflow = false;
        if let Some(mut pipe) = pipe {
            (&mut pipe).take(cap).read_to_end(&mut kept).ok();
            let rest = std::io::copy(&mut pipe, &mut std::io::sink());
            did_overflow = rest.is_ok_and(|rest| rest > 0);
        }
        send.send((kept, did_overflow)).ok();
    });
    receive
}

/// The bytes `reader` kept of `stream`, once `tool` exited.
/// A held stream kills the group of `child`, still unreaped.
fn collect(
    reader: &mpsc::Receiver<Kept>,
    tool: &str,
    stream: &str,
    cap: u64,
    child: &Child,
) -> Result<Vec<u8>> {
    let Ok((kept, did_overflow)) = reader.recv_timeout(DRAIN_GRACE) else {
        crate::process_group::kill(child);
        let what = format!("{tool} exited, but a process it started held its {stream} open");
        return Err(ToolchainError::Unusable { what }.into());
    };
    if did_overflow {
        let what = format!("{tool} wrote more than {cap} bytes to {stream}");
        return Err(ToolchainError::Unusable { what }.into());
    }
    Ok(kept)
}

/// Why comply could not start `tool`, run as `program`.
/// A missing program on `PATH` gets the install hint.
/// A missing path is named; any other error stays raw.
fn launch_failure(tool: &str, program: &Path, error: &std::io::Error) -> ToolchainError {
    let is_not_found = error.kind() == std::io::ErrorKind::NotFound;
    let is_missing_path = program.is_absolute() && !program.exists();
    let what = if is_not_found && is_missing_path {
        format!(
            "{tool} could not start: {} does not exist",
            crate::output::path_line(program)
        )
    } else if is_not_found && !program.is_absolute() {
        format!("{tool} could not start: it is not installed, or not on PATH")
    } else {
        format!("{tool} could not start: {error}")
    };
    ToolchainError::Unusable { what }
}

/// Why comply could not wait for `tool`.
fn wait_failure(tool: &str, error: &std::io::Error) -> ToolchainError {
    let what = format!("comply could not wait for {tool}: {error}");
    ToolchainError::Unusable { what }
}

/// The start of `output`, for an error to quote.
/// Its hidden characters are escaped; its lines stay.
pub(crate) fn excerpt(output: &[u8]) -> String {
    let start: String = String::from_utf8_lossy(output)
        .trim()
        .chars()
        .take(OUTPUT_EXCERPT_CHARS)
        .collect();
    crate::output::lines(&start).into_owned()
}

/// Walk parents of `path` to the root of the *cargo workspace* it
/// belongs to: the nearest ancestor `Cargo.toml` that declares a
/// `[workspace]` table. Falls back to the nearest ancestor `Cargo.toml`
/// (a standalone crate) when none declares a workspace. Returns the
/// directory, not the manifest path.
///
/// The first `Cargo.toml` of a workspace member is the member's own —
/// grouping by it makes a runner compile each member separately instead of
/// once per workspace. Resolving to the workspace root lets one `cargo`
/// invocation cover every member with a shared build.
///
/// Detection is a textual `[workspace]` probe, so it does not honor
/// `workspace.exclude`: a file under an excluded member is still
/// attributed to the parent workspace.
///
/// Pick this resolver for runners that accept `--workspace` and benefit
/// from a shared build (clippy lint, cargo-shear).
#[must_use]
pub fn find_cargo_workspace_root(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let mut current = canonical.parent();
    let mut nearest = None;
    while let Some(dir) = current {
        let cargo_toml = dir.join("Cargo.toml");
        if cargo_toml.is_file() {
            if nearest.is_none() {
                nearest = Some(dir.to_path_buf());
            }
            if std::fs::read_to_string(&cargo_toml)
                .is_ok_and(|content| content.contains("[workspace]"))
            {
                return Some(dir.to_path_buf());
            }
        }
        current = dir.parent();
    }
    nearest
}

/// Cargo's package selection for a clippy run over `files` in `workspace`:
/// one `-p <name>` per package owning a file, so a scoped run builds only
/// those crates. Falls back to `--workspace` when a file has no package.
#[must_use]
pub fn cargo_package_args(workspace: &Path, files: &[&SourceFile]) -> Vec<String> {
    let names: Option<std::collections::BTreeSet<String>> = files
        .iter()
        .map(|f| owning_manifest(workspace, &f.path).map(|(_, name)| name))
        .collect();
    match names {
        Some(names) if !names.is_empty() => names
            .into_iter()
            .flat_map(|name| ["-p".to_owned(), name])
            .collect(),
        _ => vec!["--workspace".to_owned()],
    }
}

/// The nearest `[package]` manifest above `file`, with the package's name.
/// Searched up to `workspace` (canonical) inclusive.
#[must_use]
pub fn owning_manifest(workspace: &Path, file: &Path) -> Option<(PathBuf, String)> {
    let canonical = file.canonicalize().ok()?;
    canonical
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(workspace))
        .find_map(|dir| {
            let path = dir.join("Cargo.toml");
            let manifest: toml::Value = std::fs::read_to_string(&path).ok()?.parse().ok()?;
            let name = manifest.get("package")?.get("name")?.as_str()?.to_owned();
            Some((path, name))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // A tool writing past the pipe buffer still finishes.
    // An undrained pipe would block it until the deadline.
    #[test]
    fn run_bounded_drains_output_past_the_pipe_buffer() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 4000 ]; do printf '%050d\\n' $i; i=$((i + 1)); done",
        ]);
        let output = run_bounded(&mut cmd, Duration::from_secs(30), "sh")
            .expect("wait must not error")
            .expect("child must complete, not time out");
        assert!(output.status.success());
        assert!(output.stdout.len() > 200_000, "{}", output.stdout.len());
    }

    // A stopped tool leaves `sleep` behind.
    // The tool ran past its deadline, or `sleep` held stdout.
    // comply kills `sleep` too: its FIFO then reads EOF.
    #[cfg(unix)]
    #[test]
    fn a_stopped_tool_leaves_nothing_running() {
        let cases = [
            ("sleep 30 2> fifo & wait", Duration::from_secs(2)),
            ("sleep 30 2> fifo & echo ok", Duration::from_secs(20)),
        ];
        for (script, timeout) in cases {
            let dir = tempfile::tempdir().unwrap();
            let fifo = dir.path().join("fifo");
            let made = run_bounded(Command::new("mkfifo").arg(&fifo), PROBE_TIMEOUT, "mkfifo");
            assert!(made.unwrap().is_some_and(|out| out.status.success()));
            let (send, receive) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let mut sink = Vec::new();
                let read =
                    std::fs::File::open(&fifo).and_then(|mut fifo| fifo.read_to_end(&mut sink));
                send.send(read.is_ok()).ok();
            });
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]).current_dir(dir.path());
            assert!(!matches!(run_bounded(&mut cmd, timeout, "sh"), Ok(Some(_))));
            // The FIFO ends once `sleep` dies.
            let ended = receive.recv_timeout(Duration::from_secs(5));
            assert_eq!(ended, Ok(true), "{script}: sleep outlived comply");
        }
    }

    #[test]
    fn run_capped_refuses_a_stream_past_its_cap() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 5000 /dev/zero"]);
        let error = run_capped(&mut cmd, None, Duration::from_secs(30), "sh", 1000).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("more than 1000 bytes to stdout"),
            "{message}"
        );
        assert!(
            error.downcast_ref::<ToolchainError>().is_some(),
            "{message}"
        );
    }

    // Only a missing program gets the install hint.
    #[test]
    fn a_missing_program_is_a_toolchain_gap() {
        let mut cmd = Command::new("definitely-not-a-real-binary-xyz");
        let error = run_bounded(&mut cmd, Duration::from_secs(5), "xyz").unwrap_err();
        let message = error.to_string();
        assert!(
            error.downcast_ref::<ToolchainError>().is_some(),
            "{message}"
        );
        assert!(message.contains("xyz could not start"), "{message}");
        assert!(message.contains("not on PATH"), "{message}");
    }

    // comply runs most tools by path, never from `PATH`.
    #[cfg(unix)]
    #[test]
    fn a_missing_program_path_is_named() {
        let mut cmd = Command::new("/nonexistent/xyz");
        let error = run_bounded(&mut cmd, Duration::from_secs(5), "xyz").unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("/nonexistent/xyz does not exist"),
            "{message}"
        );
        assert!(!message.contains("PATH"), "{message}");
    }

    // execve says "not found" when the interpreter is missing.
    // The script itself exists, so the error stays raw.
    #[cfg(unix)]
    #[test]
    fn a_program_whose_interpreter_is_missing_is_not_called_absent() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tool");
        std::fs::write(&script, "#!/nonexistent/interp\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cmd = Command::new(&script);
        let error = run_bounded(&mut cmd, Duration::from_secs(5), "xyz").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("xyz could not start"), "{message}");
        assert!(!message.contains("does not exist"), "{message}");
        assert!(!message.contains("PATH"), "{message}");
    }

    #[test]
    fn run_bounded_gives_up_past_its_deadline() {
        let started = std::time::Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let output = run_bounded(&mut cmd, Duration::from_millis(300), "sleep").unwrap();
        assert!(output.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    // A grandchild keeps stdout open once the tool exits.
    // comply stops waiting when the grace runs out.
    #[test]
    fn run_bounded_refuses_a_stream_a_grandchild_holds() {
        let started = std::time::Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo ok"]);
        let error = run_bounded(&mut cmd, Duration::from_secs(20), "sh").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("held its stdout open"), "{message}");
        assert!(
            error.downcast_ref::<ToolchainError>().is_some(),
            "{message}"
        );
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn run_capped_feeds_stdin() {
        let mut cmd = Command::new("cat");
        let input = Some(b"ping".to_vec());
        let output = run_capped(
            &mut cmd,
            input,
            Duration::from_secs(30),
            "cat",
            OUTPUT_BYTES,
        )
        .unwrap()
        .unwrap();
        assert_eq!(output.stdout, b"ping");
    }

    #[test]
    fn excerpt_keeps_the_first_characters() {
        let long = "é".repeat(OUTPUT_EXCERPT_CHARS.saturating_add(10));
        let quoted = excerpt(long.as_bytes());
        assert_eq!(quoted.chars().count(), OUTPUT_EXCERPT_CHARS);
    }

    #[test]
    fn workspace_root_resolves_member_to_root_with_workspace_table() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"member\"]\n",
        )
        .unwrap();
        let member_src = root.join("member").join("src");
        std::fs::create_dir_all(&member_src).unwrap();
        std::fs::write(
            root.join("member").join("Cargo.toml"),
            "[package]\nname = \"member\"\n",
        )
        .unwrap();
        let file = member_src.join("lib.rs");
        std::fs::write(&file, "").unwrap();

        // Resolves to the workspace root, NOT the member manifest, so one
        // clippy run covers every member.
        assert_eq!(
            find_cargo_workspace_root(&file),
            Some(std::fs::canonicalize(root).unwrap())
        );
    }

    #[test]
    fn workspace_root_is_none_when_no_ancestor_manifest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("loose.rs");
        std::fs::write(&file, "").unwrap();
        // No Cargo.toml in this branch (TempDir lives under the system temp
        // dir, which has no manifest) → neither a workspace nor a crate.
        assert_eq!(find_cargo_workspace_root(&file), None);
    }

    #[test]
    fn workspace_root_is_noop_for_standalone_crate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"solo\"\n").unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("main.rs");
        std::fs::write(&file, "").unwrap();

        // No `[workspace]` anywhere: falls back to the crate's own dir,
        // matching the previous nearest-Cargo.toml behavior.
        assert_eq!(
            find_cargo_workspace_root(&file),
            Some(std::fs::canonicalize(root).unwrap())
        );
    }

    /// Writes `files` (path, content) under a fresh temp dir.
    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        for (path, content) in files {
            let full = tmp.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }
        tmp
    }

    fn package_args_for(tmp: &tempfile::TempDir, paths: &[&str]) -> Vec<String> {
        let files: Vec<SourceFile> = paths
            .iter()
            .map(|p| SourceFile {
                path: tmp.path().join(p),
                language: crate::files::Language::Rust,
            })
            .collect();
        let refs: Vec<&SourceFile> = files.iter().collect();
        let root = find_cargo_workspace_root(&refs[0].path).unwrap();
        cargo_package_args(&root, &refs)
    }

    #[test]
    fn package_args_select_only_the_members_owning_the_files() {
        let tmp = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("a/tests/it.rs", ""),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
            ("b/src/lib.rs", ""),
        ]);
        assert_eq!(
            package_args_for(&tmp, &["a/src/lib.rs", "a/tests/it.rs"]),
            ["-p", "a"]
        );
        assert_eq!(
            package_args_for(&tmp, &["b/src/lib.rs", "a/src/lib.rs"]),
            ["-p", "a", "-p", "b"]
        );
    }

    #[test]
    fn package_args_select_a_root_package() {
        let tmp = fixture(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"a\"]\n\n[package]\nname = \"root\"\n",
            ),
            ("src/main.rs", ""),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
        ]);
        assert_eq!(package_args_for(&tmp, &["src/main.rs"]), ["-p", "root"]);
    }

    #[test]
    fn package_args_fall_back_to_workspace_for_a_file_outside_any_package() {
        let tmp = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("scripts/loose.rs", ""),
        ]);
        assert_eq!(
            package_args_for(&tmp, &["a/src/lib.rs", "scripts/loose.rs"]),
            ["--workspace"]
        );
    }
}
