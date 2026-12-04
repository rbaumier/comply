//! Mandatory external toolchains.
//!
//! comply delegates part of its rule set to programs it does not own: clippy,
//! cargo-shear, oxlint, and the typescript-go checker behind the
//! type-aware sidecar. None is optional. Skipping one would silently
//! under-report, so comply refuses to run rather than print a false "clean".
//!
//! A refusal is a diagnosis, not a crash. This type is what every refusal
//! raises, so `main` can answer with the remedy instead of a bug-report banner.

/// A toolchain comply requires but cannot use.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ToolchainError {
    /// Absent, and one command installs it.
    #[error("{what}.\nInstall it with: {install_cmd}")]
    Missing { what: String, install_cmd: String },

    /// A gap comply can name but no single command closes.
    /// An interpreter with no one-line install, a checker API that won't start.
    #[error("{what}.")]
    Unusable { what: String },
}

/// What becomes of files a pass could not analyze.
#[derive(Debug, Clone, Copy)]
pub enum Unanalyzed<'p> {
    /// A git file scope refuses them, with exit code 2.
    Refuse,
    /// A full scan lists them in the project.
    /// The run refuses after its findings, with exit code 2.
    Note(&'p crate::project::ProjectCtx),
}

/// How many files, or reasons, a message names.
pub(crate) const NAMED_FILES: usize = 20;

/// At most `budget` of `paths`, one per line.
/// Then the count of the others.
pub(crate) fn named_paths(paths: &[&std::path::Path], budget: usize) -> String {
    let hidden = paths.len().saturating_sub(budget);
    let more = (hidden > 0).then(|| format!("\n  and {hidden} more file(s)"));
    paths
        .iter()
        .take(budget)
        .map(|path| format!("\n  {}", crate::output::path_line(path)))
        .chain(more)
        .collect()
}

/// Names the `files` a pass did not analyze, and why.
pub fn report_unanalyzed(
    why: &str,
    files: &[&crate::files::SourceFile],
    unanalyzed: Unanalyzed<'_>,
) -> anyhow::Result<()> {
    let gaps = files
        .iter()
        .map(|file| (file.path.clone(), why.to_owned()))
        .collect();
    report_gaps(gaps, unanalyzed)
}

/// Refuses each `(path, why)` gap at once, or lists it.
pub fn report_gaps(
    gaps: Vec<(std::path::PathBuf, String)>,
    unanalyzed: Unanalyzed<'_>,
) -> anyhow::Result<()> {
    match unanalyzed {
        Unanalyzed::Refuse => refuse_unanalyzed(&gaps),
        Unanalyzed::Note(project) => {
            for (path, why) in gaps {
                project.note_unanalyzed(&path, why);
            }
            Ok(())
        }
    }
}

/// Refuses a run that left `unanalyzed` files, with exit code 2.
/// Each named file sits under its reason.
/// The message names twenty paths and twenty reasons at most.
pub fn refuse_unanalyzed(unanalyzed: &[(std::path::PathBuf, String)]) -> anyhow::Result<()> {
    if unanalyzed.is_empty() {
        return Ok(());
    }
    let mut by_why: std::collections::BTreeMap<&str, Vec<&std::path::Path>> =
        std::collections::BTreeMap::new();
    for (path, why) in unanalyzed {
        by_why.entry(why).or_default().push(path);
    }
    // Reasons are grouped before the cut, so none is lost.
    let mut budget = NAMED_FILES;
    let groups: Vec<String> = by_why
        .iter()
        .take(NAMED_FILES)
        .map(|(why, paths)| {
            let names = named_paths(paths, budget);
            budget = budget.saturating_sub(paths.len());
            format!("{names}\n{why}")
        })
        .collect();
    let left: usize = by_why.values().skip(NAMED_FILES).map(Vec::len).sum();
    let rest = if left == 0 {
        String::new()
    } else {
        let reasons = by_why.len().saturating_sub(NAMED_FILES);
        format!(".\nand {left} more file(s), under {reasons} other reason(s)")
    };
    // Paths first, one per line; each reason takes a dot.
    let what = format!("these file(s) were not analyzed:{}{rest}", groups.join("."));
    Err(ToolchainError::Unusable { what }.into())
}

/// The largest user database entry comply reads.
#[cfg(unix)]
const PASSWD_BYTES: usize = 16 * 1024;

/// The home directory the user database gives this account.
/// Never `$HOME`, which the caller sets.
#[cfg(unix)]
pub(crate) fn account_home() -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer: Vec<libc::c_char> = vec![0; PASSWD_BYTES];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `getuid` reads no memory and cannot fail.
    let uid = unsafe { libc::getuid() };
    // SAFETY: every pointer outlives the call.
    // The length is the buffer's own.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &raw mut found,
        )
    };
    if status != 0 || found.is_null() {
        return None;
    }
    // SAFETY: a non-null result means `entry` was filled.
    let entry = unsafe { entry.assume_init() };
    if entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: `pw_dir` is a C string inside `buffer`, still alive.
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    let home = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes()));
    home.is_absolute().then_some(home)
}

/// No user database is read off Unix.
#[cfg(not(unix))]
pub(crate) fn account_home() -> Option<std::path::PathBuf> {
    None
}

/// How often a waiting run tries a held lock again.
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Why comply holds no lock on a file.
#[derive(Debug)]
pub(crate) enum LockGap {
    /// Another run held it past the wait.
    Busy,
    /// The file system has no file locks.
    Unsupported(std::io::Error),
    /// Locking failed for another reason.
    Failed(std::io::Error),
}

/// Waits up to `wait` for `try_lock` to lock `file`.
/// Each caller decides what a gap means.
pub(crate) fn wait_for_lock(
    file: &std::fs::File,
    try_lock: fn(&std::fs::File) -> Result<(), std::fs::TryLockError>,
    wait: std::time::Duration,
) -> Result<(), LockGap> {
    let started = std::time::Instant::now();
    loop {
        match try_lock(file) {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(LockGap::Busy),
            Err(std::fs::TryLockError::Error(err)) if is_lock_unsupported(&err) => {
                return Err(LockGap::Unsupported(err));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(LockGap::Failed(err)),
        }
    }
}

/// Whether `err` says the file system has no file locks.
/// Some NFS, SMB, FUSE or 9p mounts lack them.
fn is_lock_unsupported(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::ENOLCK, libc::ENOTSUP, libc::EOPNOTSUPP];
    #[cfg(not(unix))]
    let codes: [i32; 0] = [];
    err.kind() == std::io::ErrorKind::Unsupported
        || err.raw_os_error().is_some_and(|code| codes.contains(&code))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The account's home comes from the password database.
    // A broken lookup hides the mbx store and Volta's node.
    #[cfg(unix)]
    #[test]
    fn the_account_home_is_absolute() {
        let home = account_home().expect("the account has a home");
        assert!(home.is_absolute(), "{}", home.display());
    }

    // Only a system without locks lets a run go unlocked.
    // Any other lock error stops the cache.
    #[cfg(unix)]
    #[test]
    fn only_a_system_without_locks_is_unsupported() {
        use std::fs::TryLockError;
        use std::io::{Error, ErrorKind};
        type TryLock = fn(&std::fs::File) -> Result<(), TryLockError>;
        assert!(is_lock_unsupported(&Error::from(ErrorKind::Unsupported)));
        assert!(is_lock_unsupported(&Error::from_raw_os_error(libc::ENOLCK)));
        assert!(!is_lock_unsupported(&Error::from(
            ErrorKind::PermissionDenied
        )));
        let file = tempfile::tempfile().expect("a file");
        let unsupported: TryLock =
            |_| Err(TryLockError::Error(Error::from_raw_os_error(libc::ENOTSUP)));
        let failed: TryLock = |_| Err(TryLockError::Error(Error::from_raw_os_error(libc::EBADF)));
        let zero = std::time::Duration::ZERO;
        let gap = wait_for_lock(&file, unsupported, zero);
        assert!(matches!(gap, Err(LockGap::Unsupported(_))), "{gap:?}");
        let gap = wait_for_lock(&file, failed, zero);
        assert!(matches!(gap, Err(LockGap::Failed(_))), "{gap:?}");
    }

    #[test]
    fn a_lock_another_handle_holds_is_busy() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let path = dir.path().join("lock");
        let holder = std::fs::File::create(&path).expect("created");
        holder.lock().expect("locked");
        let waiter = std::fs::File::open(&path).expect("opened");
        let zero = std::time::Duration::ZERO;
        let busy = wait_for_lock(&waiter, std::fs::File::try_lock, zero);
        assert!(matches!(busy, Err(LockGap::Busy)), "{busy:?}");
        holder.unlock().expect("unlocked");
        assert!(wait_for_lock(&waiter, std::fs::File::try_lock, zero).is_ok());
    }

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

    /// The message `report_unanalyzed` refuses `count` files with.
    fn refusal(count: usize) -> String {
        let files: Vec<crate::files::SourceFile> = (1..=count)
            .map(|n| crate::files::SourceFile {
                path: format!("src/f{n}.rs").into(),
                language: crate::files::Language::Rust,
            })
            .collect();
        let refs: Vec<&crate::files::SourceFile> = files.iter().collect();
        let Err(error) = report_unanalyzed("a pass failed", &refs, Unanalyzed::Refuse) else {
            panic!("{count} file(s) passed");
        };
        error.to_string()
    }

    #[test]
    fn a_refusal_names_up_to_twenty_files() {
        let bounds = [
            NAMED_FILES.saturating_sub(1),
            NAMED_FILES,
            NAMED_FILES.saturating_add(1),
        ];
        for count in bounds {
            let message = refusal(count);
            let named = message
                .lines()
                .filter(|line| line.starts_with("  src/"))
                .count();
            assert_eq!(named, count.min(NAMED_FILES), "{message}");
            assert_eq!(
                message.contains("\n  and 1 more file(s)\na pass failed"),
                count > NAMED_FILES,
                "{message}"
            );
        }
    }

    #[test]
    fn a_refusal_ends_on_its_reason_not_on_a_path() {
        let message = refusal(2);
        assert!(message.ends_with("\na pass failed."), "{message}");
        assert!(
            message.lines().any(|line| line == "  src/f2.rs"),
            "{message}"
        );
    }

    // Each reason follows its own files.
    #[test]
    fn a_refusal_names_each_file_under_its_reason() {
        let gaps = vec![
            ("src/a.rs".into(), "first reason".to_owned()),
            ("src/b.rs".into(), "second reason".to_owned()),
            ("src/c.rs".into(), "first reason".to_owned()),
        ];
        let Err(error) = refuse_unanalyzed(&gaps) else {
            panic!("three gaps passed");
        };
        assert_eq!(
            error.to_string(),
            "these file(s) were not analyzed:\n  src/a.rs\n  src/c.rs\nfirst reason.\n  \
             src/b.rs\nsecond reason."
        );
    }

    // The reason of a file past the cut stays named.
    #[test]
    fn a_refusal_keeps_each_reason_past_twenty_files() {
        let mut gaps: Vec<(std::path::PathBuf, String)> = (1..=NAMED_FILES)
            .map(|n| (format!("src/f{n}.rs").into(), "a pass failed".to_owned()))
            .collect();
        gaps.push(("src/late.rs".into(), "another reason".to_owned()));
        let Err(error) = refuse_unanalyzed(&gaps) else {
            panic!("the gaps passed");
        };
        let message = error.to_string();
        assert!(
            message.contains("\n  and 1 more file(s)\nanother reason"),
            "{message}"
        );
        let named = message.lines().filter(|line| line.starts_with("  src/"));
        assert_eq!(named.count(), NAMED_FILES, "{message}");
    }

    // Distinct reasons are capped too.
    #[test]
    fn a_refusal_names_twenty_reasons_at_most() {
        let count = NAMED_FILES.saturating_add(5);
        let gaps: Vec<(std::path::PathBuf, String)> = (1..=count)
            .map(|n| (format!("src/f{n:02}.rs").into(), format!("reason {n:02}")))
            .collect();
        let Err(error) = refuse_unanalyzed(&gaps) else {
            panic!("the gaps passed");
        };
        let message = error.to_string();
        let reasons = message.lines().filter(|line| line.starts_with("reason "));
        assert_eq!(reasons.count(), NAMED_FILES, "{message}");
        assert!(
            message.ends_with("\nand 5 more file(s), under 5 other reason(s)."),
            "{message}"
        );
    }

    // A full scan lists its gaps; the run refuses later.
    #[test]
    fn a_full_scan_lists_its_gaps_in_the_project() {
        let project = crate::project::ProjectCtx::default();
        let gaps = vec![("src/a.rs".into(), "a reason".to_owned())];
        report_gaps(gaps.clone(), Unanalyzed::Note(&project)).expect("a listed gap passes");
        assert_eq!(project.unanalyzed_snapshot(), gaps);
    }
}
