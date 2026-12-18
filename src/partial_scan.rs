//! The project a git-diff scan indexes in full, so cross-file rules compare
//! the changed files against all of it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::cli::ScanMode;
use crate::files::SourceFile;
use crate::project::walk_up_finding_within;

/// Where a partial scan's changed paths are spelled from, and the repository
/// holding them.
pub struct PartialScan {
    /// The working directory as `current_dir` returns it: the spelling every
    /// root at or below it keeps.
    cwd: PathBuf,
    /// The directory the changed paths are relative to.
    changed_base: PathBuf,
    /// The repository root: the project never extends above it.
    git_top: PathBuf,
}

impl PartialScan {
    /// `None` for a full scan.
    pub fn new(mode: &ScanMode) -> Option<Self> {
        if matches!(mode, ScanMode::All(_)) {
            return None;
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        let git_top = crate::files::git_toplevel(&cwd).unwrap_or_else(|_| cwd.clone());
        let changed_base = if crate::files::lists_repo_relative_paths(mode) {
            git_top.clone()
        } else {
            cwd.clone()
        };
        Some(Self {
            cwd,
            changed_base,
            git_top,
        })
    }

    /// The workspace roots this scan shears beyond those of its changed `.rs`
    /// files: the roots of its changed `Cargo.toml`s and of its `deleted`
    /// `.rs` files and manifests, when a full scan shears them.
    pub fn shear_roots(&self, changed: &[SourceFile], deleted: &[PathBuf]) -> BTreeSet<PathBuf> {
        let is_manifest = |path: &Path| path.file_name().is_some_and(|name| name == "Cargo.toml");
        let is_rust = |path: &Path| path.extension().is_some_and(|ext| ext == "rs");
        let paths: Vec<PathBuf> = changed
            .iter()
            .map(|file| file.path.as_path())
            .filter(|path| is_manifest(path))
            .chain(deleted.iter().map(PathBuf::as_path).filter(|path| is_manifest(path) || is_rust(path)))
            .map(|path| self.changed_base.join(path))
            .collect();
        crate::runner_helpers::shear_roots_of(&paths)
    }

    /// The changed file's nearest package, else its repository. Spelled `.`
    /// when it is the cwd, relative below the cwd, absolute above it.
    pub fn project_root(&self, first_changed: Option<&Path>) -> PathBuf {
        let start = match first_changed.and_then(Path::parent) {
            Some(parent) if !parent.as_os_str().is_empty() => self.changed_base.join(parent),
            _ => self.changed_base.clone(),
        };
        let Some(root) = walk_up_finding_within(&start, "package.json", &self.git_top)
            .or_else(|| walk_up_finding_within(&start, ".git", &self.git_top))
        else {
            return PathBuf::from(".");
        };
        match root.strip_prefix(&self.cwd) {
            Ok(rel) if rel.as_os_str().is_empty() => PathBuf::from("."),
            Ok(rel) => rel.to_path_buf(),
            Err(_) => root,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository at `<tmp>/repo` (`.git` marker dir), scanned from `cwd`.
    fn scan(repo: &Path, cwd: &Path) -> PartialScan {
        PartialScan {
            cwd: cwd.to_path_buf(),
            changed_base: cwd.to_path_buf(),
            git_top: repo.to_path_buf(),
        }
    }

    fn repo_in(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/project")).unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::create_dir_all(repo.join("packages/a/src")).unwrap();
        repo
    }

    #[test]
    fn subdirectory_cwd_indexes_the_whole_repository() {
        let sandbox = tempfile::tempdir().unwrap();
        let repo = repo_in(sandbox.path());
        let root = scan(&repo, &repo.join("src")).project_root(Some(Path::new("project/x.rs")));
        assert_eq!(root, repo);
    }

    #[test]
    fn repository_cwd_spells_the_root_as_dot() {
        let sandbox = tempfile::tempdir().unwrap();
        let repo = repo_in(sandbox.path());
        let root = scan(&repo, &repo).project_root(Some(Path::new("src/x.rs")));
        assert_eq!(root, Path::new("."));
    }

    #[test]
    fn nested_package_stays_relative_to_the_cwd() {
        let sandbox = tempfile::tempdir().unwrap();
        let repo = repo_in(sandbox.path());
        std::fs::write(repo.join("packages/a/package.json"), "{}").unwrap();
        let root = scan(&repo, &repo).project_root(Some(Path::new("packages/a/src/x.ts")));
        assert_eq!(root, Path::new("packages/a"));
    }

    #[test]
    fn package_json_above_the_repository_is_ignored() {
        let sandbox = tempfile::tempdir().unwrap();
        let repo = repo_in(sandbox.path());
        std::fs::write(sandbox.path().join("package.json"), "{}").unwrap();
        let root = scan(&repo, &repo).project_root(Some(Path::new("x.rs")));
        assert_eq!(root, Path::new("."));
    }

    #[test]
    fn root_package_above_a_subdirectory_cwd_is_absolute() {
        let sandbox = tempfile::tempdir().unwrap();
        let repo = repo_in(sandbox.path());
        std::fs::write(repo.join("package.json"), "{}").unwrap();
        let root = scan(&repo, &repo.join("sub")).project_root(Some(Path::new("x.rs")));
        assert_eq!(root, repo);
    }

    #[test]
    fn commit_paths_resolve_from_the_repository_root() {
        let sandbox = tempfile::tempdir().unwrap();
        let repo = repo_in(sandbox.path());
        std::fs::write(repo.join("packages/a/package.json"), "{}").unwrap();
        let commit = PartialScan {
            cwd: repo.join("sub"),
            changed_base: repo.clone(),
            git_top: repo.clone(),
        };
        let root = commit.project_root(Some(Path::new("packages/a/src/x.ts")));
        assert_eq!(root, repo.join("packages/a"));
    }
}
