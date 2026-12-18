//! Shared helpers for the external-tool subprocess runners.
//!
//! Every runner (clippy, cargo-shear, …) needs a binary probe ("is this CLI
//! tool installed?") and the cargo workspace root of its source files.
//!
//! Before this module existed each runner reimplemented all three.
//! Five runners × ~36 lines each was the dominant clone-detection
//! signal in `comply` itself, plus a real Rule of Three violation.
//!
//! The runners still own their availability `OnceLock` because each
//! tool needs its own cached probe — but the BODY of that probe is
//! now `runner_helpers::probe_binary("cargo", &["shear", "--version"])`,
//! which is one line.

use rustc_hash::FxHashMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::files::SourceFile;

/// True if running `<cmd> <args...>` succeeds. Used by every runner's
/// `is_available()` to test for the presence of the underlying CLI tool.
/// Errors (binary not on PATH, exec failure) all collapse to `false`.
#[must_use]
pub fn probe_binary(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Files grouped by cargo workspace root, see [`group_by_workspace`].
pub struct WorkspaceGroups<'a> {
    pub members: FxHashMap<PathBuf, Vec<WorkspaceMember<'a>>>,
    /// Files without a `Cargo.toml` ancestor or a resolvable path.
    pub loose: Vec<&'a SourceFile>,
}

pub struct WorkspaceMember<'a> {
    pub file: &'a SourceFile,
    /// `realpath` of `file.path`, shared by every later lookup.
    pub canonical: PathBuf,
}

/// Group `files` by cargo workspace root, probing each directory once.
///
/// The nearest `[workspace]` manifest wins, else the nearest `Cargo.toml`.
/// The textual probe ignores `workspace.exclude`.
#[must_use]
pub fn group_by_workspace<'a>(files: &[&'a SourceFile]) -> WorkspaceGroups<'a> {
    let mut roots = WorkspaceRoots::default();
    let mut groups = WorkspaceGroups {
        members: FxHashMap::default(),
        loose: Vec::new(),
    };
    for &file in files {
        let Ok(canonical) = file.path.canonicalize() else {
            groups.loose.push(file);
            continue;
        };
        match canonical.parent().and_then(|dir| roots.root_of(dir)) {
            Some(root) => groups
                .members
                .entry(root)
                .or_default()
                .push(WorkspaceMember { file, canonical }),
            None => groups.loose.push(file),
        }
    }
    groups
}

/// The workspace roots of `paths` that a full scan would shear.
///
/// `paths` are changed manifests or deleted Rust paths, which may no longer
/// exist: each maps through its nearest existing directory. A full scan shears
/// a root only when it discovers a `.rs` file belonging to that root, so a
/// root without one (a template, a fixture, a `.complyignore`d crate) is left
/// out here too.
#[must_use]
pub fn shear_roots_of(paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut roots = WorkspaceRoots::default();
    let mut candidates = BTreeSet::new();
    for path in paths {
        let Some(dir) = path.ancestors().skip(1).find(|dir| dir.is_dir()) else {
            continue;
        };
        if let Some(root) = dir.canonicalize().ok().and_then(|dir| roots.root_of(&dir)) {
            candidates.insert(root);
        }
    }
    candidates.retain(|root| {
        crate::files::any_discovered(root, |file| {
            file.extension().is_some_and(|ext| ext == "rs")
                && file
                    .parent()
                    .is_some_and(|dir| roots.root_of(dir).as_ref() == Some(root))
        })
    });
    candidates
}

/// Memo of [`ManifestAncestry`] per canonical directory.
#[derive(Default)]
struct WorkspaceRoots {
    by_dir: FxHashMap<PathBuf, ManifestAncestry>,
}

/// The manifests seen from a directory upward, that directory included.
#[derive(Clone, Default)]
struct ManifestAncestry {
    /// Nearest directory holding a `Cargo.toml`.
    nearest: Option<PathBuf>,
    /// Nearest directory whose `Cargo.toml` declares `[workspace]`.
    workspace: Option<PathBuf>,
}

impl WorkspaceRoots {
    fn root_of(&mut self, dir: &Path) -> Option<PathBuf> {
        let ancestry = self.ancestry(dir);
        ancestry.workspace.as_ref().or(ancestry.nearest.as_ref()).cloned()
    }

    /// Fills uncached ancestors of `dir` top-down, each from its parent.
    fn ancestry(&mut self, dir: &Path) -> &ManifestAncestry {
        let uncached: Vec<&Path> = dir
            .ancestors()
            .take_while(|d| !self.by_dir.contains_key(*d))
            .collect();
        for d in uncached.into_iter().rev() {
            let parent = d
                .parent()
                .and_then(|p| self.by_dir.get(p))
                .cloned()
                .unwrap_or_default();
            let manifest = d.join("Cargo.toml");
            let ancestry = if manifest.is_file() {
                // An unreadable manifest still counts as the nearest crate.
                let is_workspace = std::fs::read_to_string(&manifest)
                    .is_ok_and(|content| content.contains("[workspace]"));
                ManifestAncestry {
                    nearest: Some(d.to_path_buf()),
                    workspace: if is_workspace {
                        Some(d.to_path_buf())
                    } else {
                        parent.workspace
                    },
                }
            } else {
                parent
            };
            self.by_dir.insert(d.to_path_buf(), ancestry);
        }
        &self.by_dir[dir]
    }
}

/// Cargo's package selection for a clippy run over `files` in `workspace`:
/// one `-p <name>` per package owning a file, so a scoped run builds only
/// those crates. Files without a package are reported on stderr and left
/// out. `None` when no file has one: an empty selection on a virtual
/// manifest would lint every member, so the caller skips the run.
#[must_use]
pub fn cargo_package_args(workspace: &Path, members: &[WorkspaceMember]) -> Option<Vec<String>> {
    let mut names = std::collections::BTreeSet::new();
    let mut orphans = Vec::new();
    for member in members {
        match owning_package(workspace, &member.canonical) {
            Some(name) => {
                names.insert(name);
            }
            None => orphans.push(member.file.path.display().to_string()),
        }
    }
    if !orphans.is_empty() {
        eprintln!(
            "comply: clippy skipped {} file(s) — no owning package: {}",
            orphans.len(),
            orphans.join(", ")
        );
    }
    if names.is_empty() {
        return None;
    }
    Some(
        names
            .into_iter()
            .flat_map(|name| ["-p".to_owned(), name])
            .collect(),
    )
}

/// Package name of the nearest manifest above the canonical `file`.
/// The search stops at `workspace` (canonical), inclusive.
fn owning_package(workspace: &Path, file: &Path) -> Option<String> {
    file
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(workspace))
        .find_map(|dir| {
            let manifest: toml::Value = std::fs::read_to_string(dir.join("Cargo.toml"))
                .ok()?
                .parse()
                .ok()?;
            Some(manifest.get("package")?.get("name")?.as_str()?.to_owned())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_unknown_binary_returns_false() {
        assert!(!probe_binary(
            "definitely-not-a-real-binary-xyz",
            &["--version"]
        ));
    }

    fn rust_file(path: PathBuf) -> SourceFile {
        SourceFile {
            path,
            language: crate::files::Language::Rust,
        }
    }

    /// Writes `files` (path, content) under a fresh temp dir.
    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let project = tempfile::TempDir::new().unwrap();
        for (path, content) in files {
            let full = project.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }
        project
    }

    /// Canonical `project/<rel>`, the form roots are reported in.
    fn canonical(project: &tempfile::TempDir, rel: &str) -> PathBuf {
        project.path().canonicalize().unwrap().join(rel)
    }

    /// Root of each of `paths`, in order. `None` marks a loose file.
    fn roots_of(project: &tempfile::TempDir, paths: &[&str]) -> Vec<Option<PathBuf>> {
        let files: Vec<SourceFile> = paths
            .iter()
            .map(|p| rust_file(project.path().join(p)))
            .collect();
        let refs: Vec<&SourceFile> = files.iter().collect();
        let groups = group_by_workspace(&refs);
        files
            .iter()
            .map(|f| {
                groups
                    .members
                    .iter()
                    .find(|(_, members)| members.iter().any(|m| std::ptr::eq(m.file, f)))
                    .map(|(root, _)| root.clone())
            })
            .collect()
    }

    #[test]
    fn shear_roots_map_manifests_and_deleted_paths_to_sheared_workspaces() {
        let project = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"member\"]\n"),
            ("member/Cargo.toml", "[package]\nname = \"member\"\n"),
            ("member/src/lib.rs", ""),
        ]);
        let at = |rel: &str| project.path().join(rel);
        let root = canonical(&project, "");
        let expected = BTreeSet::from([root.clone()]);

        assert_eq!(shear_roots_of(&[at("member/Cargo.toml")]), expected);
        // A deleted file maps through its nearest existing directory.
        assert_eq!(shear_roots_of(&[at("member/src/gone/deep.rs")]), expected);
        // No discovered `.rs` file belongs to a template crate.
        let template = fixture(&[("Cargo.toml", "[package]\nname = \"template\"\n")]);
        assert!(shear_roots_of(&[template.path().join("Cargo.toml")]).is_empty());
    }

    #[test]
    fn group_by_workspace_resolves_member_to_root_with_workspace_table() {
        let project = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"member\"]\n"),
            ("member/Cargo.toml", "[package]\nname = \"member\"\n"),
            ("member/src/lib.rs", ""),
        ]);
        // The workspace root wins over the member manifest.
        assert_eq!(
            roots_of(&project, &["member/src/lib.rs"]),
            [Some(canonical(&project, ""))]
        );
    }

    #[test]
    fn group_by_workspace_puts_manifestless_files_in_loose() {
        // No Cargo.toml in this branch (TempDir lives under the system temp
        // dir, which has no manifest) → neither a workspace nor a crate. A
        // path that does not resolve is loose too.
        let project = fixture(&[("loose.rs", "")]);
        assert_eq!(roots_of(&project, &["loose.rs", "missing.rs"]), [None, None]);
    }

    #[test]
    fn group_by_workspace_is_noop_for_standalone_crate() {
        let project = fixture(&[
            ("Cargo.toml", "[package]\nname = \"solo\"\n"),
            ("src/main.rs", ""),
        ]);
        // No `[workspace]` anywhere: falls back to the crate's own dir.
        assert_eq!(
            roots_of(&project, &["src/main.rs"]),
            [Some(canonical(&project, ""))]
        );
    }

    #[test]
    fn group_by_workspace_resolves_every_file_under_one_root() {
        let project = fixture(&[
            ("ws/Cargo.toml", "[workspace]\nmembers = [\"member\"]\n"),
            ("ws/member/Cargo.toml", "[package]\nname = \"member\"\n"),
            ("ws/member/src/lib.rs", ""),
            ("ws/member/src/nested/mod.rs", ""),
            ("ws/tools/x.rs", ""),
            ("solo/Cargo.toml", "[package]\nname = \"solo\"\n"),
            ("solo/src/main.rs", ""),
        ]);
        let ws = Some(canonical(&project, "ws"));
        let solo = Some(canonical(&project, "solo"));
        assert_eq!(
            roots_of(
                &project,
                &[
                    "ws/member/src/lib.rs",
                    "solo/src/main.rs",
                    "ws/member/src/nested/mod.rs",
                    "ws/tools/x.rs",
                ]
            ),
            [ws.clone(), solo, ws.clone(), ws]
        );
    }

    #[test]
    fn group_by_workspace_picks_the_nearest_of_nested_workspaces() {
        let project = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            (
                "a/inner/Cargo.toml",
                "[workspace]\n\n[package]\nname = \"inner\"\n",
            ),
            ("a/inner/src/lib.rs", ""),
        ]);
        // The outer file fills the cache first.
        // The inner file must still pick its own workspace.
        assert_eq!(
            roots_of(&project, &["a/src/lib.rs", "a/inner/src/lib.rs"]),
            [Some(canonical(&project, "")), Some(canonical(&project, "a/inner"))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn group_by_workspace_follows_a_symlinked_file_to_its_target_crate() {
        let project = fixture(&[
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
            ("b/src/real.rs", ""),
        ]);
        std::os::unix::fs::symlink(
            project.path().join("b/src/real.rs"),
            project.path().join("a/src/link.rs"),
        )
        .unwrap();
        let file = rust_file(project.path().join("a/src/link.rs"));
        let groups = group_by_workspace(&[&file]);
        let members = &groups.members[&canonical(&project, "b")];
        assert_eq!(members[0].canonical, canonical(&project, "b/src/real.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn group_by_workspace_counts_an_unreadable_manifest_as_nearest_not_workspace() {
        use std::os::unix::fs::PermissionsExt;
        // A readable `outer` workspace sits above the unreadable `inner`.
        // Nothing sits above the unreadable `solo`.
        let project = fixture(&[
            ("outer/Cargo.toml", "[workspace]\n"),
            ("outer/inner/Cargo.toml", "[workspace]\n"),
            ("outer/inner/src/lib.rs", ""),
            ("solo/Cargo.toml", "[workspace]\n"),
            ("solo/src/lib.rs", ""),
        ]);
        for manifest in ["outer/inner/Cargo.toml", "solo/Cargo.toml"] {
            let path = project.path().join(manifest);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read_to_string(&path).is_ok() {
                return; // Running as root: permissions cannot hide a file.
            }
        }
        assert_eq!(
            roots_of(&project, &["outer/inner/src/lib.rs", "solo/src/lib.rs"]),
            [Some(canonical(&project, "outer")), Some(canonical(&project, "solo"))]
        );
    }

    fn package_args_for(project: &tempfile::TempDir, paths: &[&str]) -> Option<Vec<String>> {
        let files: Vec<SourceFile> = paths
            .iter()
            .map(|p| rust_file(project.path().join(p)))
            .collect();
        let refs: Vec<&SourceFile> = files.iter().collect();
        let groups = group_by_workspace(&refs);
        assert_eq!(groups.members.len(), 1);
        let (root, members) = groups.members.iter().next().unwrap();
        cargo_package_args(root, members)
    }

    #[test]
    fn package_args_select_only_the_members_owning_the_files() {
        let project = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("a/tests/it.rs", ""),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
            ("b/src/lib.rs", ""),
        ]);
        assert_eq!(
            package_args_for(&project, &["a/src/lib.rs", "a/tests/it.rs"]).unwrap(),
            ["-p", "a"]
        );
        assert_eq!(
            package_args_for(&project, &["b/src/lib.rs", "a/src/lib.rs"]).unwrap(),
            ["-p", "a", "-p", "b"]
        );
    }

    #[test]
    fn package_args_select_a_root_package() {
        let project = fixture(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"a\"]\n\n[package]\nname = \"root\"\n",
            ),
            ("src/main.rs", ""),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
        ]);
        assert_eq!(
            package_args_for(&project, &["src/main.rs"]).unwrap(),
            ["-p", "root"]
        );
    }

    #[test]
    fn package_args_leave_out_a_file_outside_any_package() {
        let project = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("scripts/loose.rs", ""),
        ]);
        assert_eq!(
            package_args_for(&project, &["a/src/lib.rs", "scripts/loose.rs"]).unwrap(),
            ["-p", "a"]
        );
    }

    #[test]
    fn package_args_are_none_when_no_file_has_a_package() {
        let project = fixture(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("scripts/loose.rs", ""),
        ]);
        assert_eq!(package_args_for(&project, &["scripts/loose.rs"]), None);
    }
}
