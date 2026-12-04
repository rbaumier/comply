//! The staged gate judges the index, never the disk.
//! Each case guards a way a faulty index could pass.

mod common;
#[path = "common/hermetic_git.rs"]
mod hermetic_git;

use std::fs;
use std::io::Write;
use std::path::Path;
use tempfile::TempDir;

/// A ConfigMap with no namespace and no standard labels.
const BAD_CM: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\ndata:\n  a: b\n";

/// The same ConfigMap, with its namespace and labels.
const GOOD_CM: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\n  \
    namespace: prod\n  labels:\n    app.kubernetes.io/name: c\n    \
    app.kubernetes.io/instance: c\ndata:\n  a: b\n";

/// A config that turns off both rules `BAD_CM` breaks.
const DISABLE_TOML: &str = "[rules.k8s-require-explicit-namespace]\ndisabled = true\n\n\
    [rules.k8s-require-standard-labels]\ndisabled = true\n";

/// A config that asks five replicas of each autoscaler.
const STRICT_HPA_TOML: &str = "[rules.k8s-hpa-min-three-replicas]\nmin_replicas = 5\n";

/// The Deployment each autoscaler below targets.
const DEPLOY_OK: &str = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: d\n  \
    namespace: prod\nspec:\n  replicas: 3\n";

/// The rule `BAD_CM` breaks first.
const NAMESPACE: &str = "k8s-require-explicit-namespace";

/// The rule a low autoscaler breaks.
const HPA_MIN: &str = "k8s-hpa-min-three-replicas";

/// Why a config staged with judged files is refused.
const CONFIG_ALONE: &str = "commit the config change alone";

/// Why a file git hides changes of is refused.
const HIDDEN: &str = "git hides";

/// How comply says local excludes hide nothing.
const LOCAL_EXCLUDES: &str = "Only tracked .gitignore files count";

/// The remedy for an untracked file comply reads.
const UNTRACKED_REMEDY: &str = "Commit them, delete them, or ignore them in a tracked .gitignore";

/// A nested ternary, which `no-nested-ternary` reports.
const NESTED_TERNARY: &str = "export const two = a ? b ? 1 : 2 : 3;\n";

/// A function clippy reports under `len_zero`.
const LEN_ZERO: &str =
    "//! Fixture.\n/// Empty.\npub fn none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

/// A clean crate root.
const CLEAN_LIB: &str = "//! Fixture.\n/// One.\npub const ONE: u8 = 1;\n";

/// The manifest of a one-crate workspace.
const FIXTURE_MANIFEST: &str = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\
                                edition = \"2021\"\n\n[workspace]\n";

/// A member manifest pinning its own dependency version.
const STRAY_MEMBER: &str = "[package]\nname = \"member\"\nversion = \"0.1.0\"\n\
                            edition = \"2021\"\n\n[dependencies]\nserde = \"1\"\n";

/// A clean module, staged as the change under judgment.
const TWO_TS: &str = "export const TWO = 2;\n";

/// A strict tsconfig.
const STRICT_TS: &str = "{\"compilerOptions\": {\"strict\": true}}\n";

/// A tsconfig that turns strict mode off.
const LOOSE_TS: &str = "{\"compilerOptions\": {\"strict\": false}}\n";

/// A strict tsconfig extending Nuxt's generated one.
const NUXT_CONFIG: &str =
    "{\"extends\": \"./.nuxt/tsconfig.json\", \"compilerOptions\": {\"strict\": true}}\n";

/// An autoscaler of the Deployment, with `kind` and `min` lines.
fn hpa(kind: &str, min: &str) -> String {
    format!(
        "apiVersion: autoscaling/v2\n{kind}\nmetadata:\n  name: h\n  namespace: prod\n  \
         labels:\n    app.kubernetes.io/name: h\n    app.kubernetes.io/instance: h\n\
         spec:\n{min}\n  maxReplicas: 9\n  scaleTargetRef:\n    apiVersion: apps/v1\n    \
         kind: Deployment\n    name: d\n"
    )
}

/// Runs git in `dir`; a failure fails the test.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = hermetic_git::command()
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be on PATH");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Makes `root` a repository, with a committer.
fn init(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
}

/// An empty repository, with a committer.
fn empty_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    init(dir.path());
    dir
}

/// A repository with one seed commit.
fn repo() -> TempDir {
    let dir = empty_repo();
    commit(dir.path(), &[("README.txt", "seed\n")]);
    dir
}

/// Writes `text` at `rel` under `root`, with its parents.
fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Appends `line` to `rel` under `root`.
fn append(root: &Path, rel: &str, line: &str) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(rel))
        .unwrap();
    file.write_all(line.as_bytes()).unwrap();
}

/// Writes, then stages, each file.
fn stage(root: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        write(root, rel, text);
        git(root, &["add", "--", rel]);
    }
}

/// Stages, then commits, each file.
fn commit(root: &Path, files: &[(&str, &str)]) {
    stage(root, files);
    git(root, &["commit", "-qm", "c"]);
}

/// What the commit hook sees: exit code and both streams.
struct Verdict {
    code: Option<i32>,
    out: String,
}

impl Verdict {
    /// The gate blocks the commit on `rule`.
    fn assert_finding(&self, rule: &str) {
        assert_eq!(self.code, Some(1), "{}", self.out);
        assert!(self.out.contains(rule), "{}", self.out);
    }

    /// The gate refuses the commit, saying `why`.
    fn assert_refused(&self, why: &str) {
        assert_eq!(self.code, Some(2), "{}", self.out);
        assert!(self.out.contains(why), "{}", self.out);
        assert!(!self.out.contains("all clear"), "{}", self.out);
    }

    /// The gate refuses the commit, saying `why` and listing `path`.
    fn assert_refused_naming(&self, why: &str, path: &str) {
        self.assert_refused(why);
        let line = format!("\n  {path}\n");
        assert!(self.out.contains(&line), "{}", self.out);
    }

    /// The gate refuses `path`, which local excludes alone hide.
    fn assert_excluded(&self, path: &str) {
        self.assert_refused_naming(LOCAL_EXCLUDES, path);
        assert!(self.out.contains(UNTRACKED_REMEDY), "{}", self.out);
        // Only the remedy of a tsconfig names `generated`.
        assert!(!self.out.contains("generated"), "{}", self.out);
    }

    /// The gate lets the commit through.
    fn assert_passes(&self) {
        assert_eq!(self.code, Some(0), "{}", self.out);
    }

    /// The gate judged files and found them clean.
    /// A run judging nothing also exits 0.
    fn assert_clear(&self) {
        self.assert_passes();
        assert!(self.out.contains("comply: all clear"), "{}", self.out);
    }

    /// The gate judged no file at all.
    fn assert_judges_nothing(&self) {
        self.assert_passes();
        assert!(self.out.contains("no files to lint"), "{}", self.out);
    }
}

/// Runs the gate in `root`, as the commit hook does.
fn gate(root: &Path) -> Verdict {
    gate_with(root, &[], &[])
}

/// The gate, with `extra` arguments and `env` set.
fn gate_with(root: &Path, extra: &[&str], env: &[(&str, &str)]) -> Verdict {
    let mut command = common::comply();
    command
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(["--staged", "--diff-only"])
        .args(extra);
    for (key, value) in env {
        command.env(key, value);
    }
    verdict_of(&command.output().unwrap())
}

/// The verdict of a finished comply run.
/// A refusal names its cause. It never reads as a crash.
fn verdict_of(output: &std::process::Output) -> Verdict {
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!out.contains("crashed unexpectedly"), "{out}");
    Verdict {
        code: output.status.code(),
        out,
    }
}

// A config off the index never applies.

#[test]
fn an_ignored_root_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(root, "comply.toml", DISABLE_TOML);
    append(root, ".git/info/exclude", "comply.toml\n");
    gate(root).assert_excluded("comply.toml");
}

#[test]
fn an_ignored_complyignore_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(root, ".complyignore", "*.yaml\n");
    append(root, ".git/info/exclude", ".complyignore\n");
    gate(root).assert_excluded(".complyignore");
}

#[test]
fn a_self_ignoring_gitignore_hides_no_config() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(root, ".gitignore", ".gitignore\ncomply.toml\n");
    write(root, "comply.toml", DISABLE_TOML);
    let verdict = gate(root);
    assert!(matches!(verdict.code, Some(1 | 2)), "{}", verdict.out);
    assert!(!verdict.out.contains("all clear"), "{}", verdict.out);
}

#[test]
fn an_ignored_subdirectory_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("sub/cm.yaml", BAD_CM)]);
    write(root, "sub/comply.toml", DISABLE_TOML);
    append(root, ".git/info/exclude", "comply.toml\n");
    gate(root).assert_excluded("sub/comply.toml");
}

#[test]
fn a_committed_subdirectory_config_applies() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("sub/comply.toml", DISABLE_TOML)]);
    stage(root, &[("sub/cm.yaml", BAD_CM)]);
    gate(root).assert_clear();
}

#[test]
fn an_ignored_subdirectory_complyignore_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("sub/cm.yaml", BAD_CM)]);
    write(root, "sub/.complyignore", "*\n");
    append(root, ".git/info/exclude", ".complyignore\n");
    gate(root).assert_excluded("sub/.complyignore");
}

#[test]
fn a_config_hidden_by_a_global_excludes_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    let outside = TempDir::new().unwrap();
    let excludes = outside.path().join("excludes");
    fs::write(&excludes, "comply.toml\n").unwrap();
    git(
        root,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(root, "comply.toml", DISABLE_TOML);
    gate(root).assert_excluded("comply.toml");
}

// The committed config decides; a config change goes alone.

#[test]
fn a_config_staged_with_judged_files_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

#[test]
fn a_complyignore_staged_with_judged_files_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[(".complyignore", "*.yaml\n"), ("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

#[test]
fn a_loosened_config_staged_with_judged_files_is_refused() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

#[test]
fn a_subdirectory_config_staged_with_its_files_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(
        root,
        &[("sub/comply.toml", DISABLE_TOML), ("sub/cm.yaml", BAD_CM)],
    );
    gate(root).assert_refused(CONFIG_ALONE);
}

#[test]
fn a_config_change_alone_passes_then_applies() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    stage(root, &[("comply.toml", DISABLE_TOML)]);
    gate(root).assert_passes();
    git(root, &["commit", "-qm", "loosen"]);
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_clear();
}

// An ignore change counts when it ignores a tracked file.
#[test]
fn an_ignore_change_that_ignores_no_tracked_file_passes() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[(".gitignore", "target/\n")]);
    stage(
        root,
        &[(".gitignore", "target/\n*.log\n"), ("cm.yaml", GOOD_CM)],
    );
    gate(root).assert_passes();
}

#[test]
fn an_ignore_change_that_ignores_a_tracked_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[(".gitignore", "target/\n"), ("cm.yaml", GOOD_CM)]);
    stage(
        root,
        &[("cm.yaml", BAD_CM), (".gitignore", "target/\ncm.yaml\n")],
    );
    gate(root).assert_refused(CONFIG_ALONE);
}

/// A web app, its tsconfig extending a base elsewhere.
fn based_ts_repo() -> TempDir {
    let dir = ts_repo();
    let root = dir.path();
    let web = "{\"extends\": \"../../configs/tsconfig.base.json\"}\n";
    commit(
        root,
        &[
            ("configs/tsconfig.base.json", STRICT_TS),
            ("apps/web/tsconfig.json", web),
            ("apps/web/a.ts", "export const one = 1;\n"),
        ],
    );
    dir
}

// A base reached by `extends` counts, wherever it sits.
#[test]
fn a_base_tsconfig_off_the_ancestors_is_checked_on_disk() {
    let dir = based_ts_repo();
    let root = dir.path();
    write(root, "configs/tsconfig.base.json", LOOSE_TS);
    stage(root, &[("apps/web/a.ts", TWO_TS)]);
    gate(root).assert_refused_naming("differ from", "configs/tsconfig.base.json");
}

#[test]
fn a_base_tsconfig_off_the_ancestors_loosened_with_code_is_refused() {
    let dir = based_ts_repo();
    let root = dir.path();
    stage(
        root,
        &[
            ("configs/tsconfig.base.json", LOOSE_TS),
            ("apps/web/a.ts", TWO_TS),
        ],
    );
    gate(root).assert_refused(CONFIG_ALONE);
}

// So does a workspace root a member names.
#[test]
fn a_workspace_root_off_the_ancestors_is_checked_on_disk() {
    let dir = repo();
    let root = dir.path();
    let workspace = "[workspace]\nmembers = [\"../member\"]\n";
    let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\
                    edition = \"2021\"\nworkspace = \"../ws\"\n";
    commit(
        root,
        &[
            (".gitignore", "target/\n"),
            ("ws/Cargo.toml", workspace),
            ("member/Cargo.toml", manifest),
            ("member/src/lib.rs", CLEAN_LIB),
        ],
    );
    let allowed = format!("{workspace}\n[workspace.lints.clippy]\nall = \"allow\"\n");
    write(root, "ws/Cargo.toml", &allowed);
    stage(root, &[("member/src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused_naming("differ from", "ws/Cargo.toml");
}

// A manifest past the read cap counts in both runs.
// Its workspace counts the same way in each.
#[test]
fn a_workspace_past_the_read_cap_counts_alike_staged_or_not() {
    let dir = repo();
    let root = dir.path();
    let padding = "# pad\n".repeat(200_000);
    let workspace = format!("{padding}[workspace]\nmembers = [\"member\"]\n");
    commit(root, &[("Cargo.toml", &workspace)]);
    stage(root, &[("member/Cargo.toml", STRAY_MEMBER)]);
    let rule = "rust-workspace-deps-centralized";
    let staged = gate(root);
    assert!(!staged.out.contains(rule), "{}", staged.out);
    let scan = common::comply()
        .current_dir(root)
        .arg("member/Cargo.toml")
        .output()
        .unwrap();
    let on_disk = verdict_of(&scan);
    assert!(!on_disk.out.contains(rule), "{}", on_disk.out);
}

#[test]
fn a_tsconfig_loosened_with_code_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    let loose = "{\"compilerOptions\": {\"strict\": false}}\n";
    stage(root, &[("tsconfig.json", loose), ("b.ts", NESTED_TERNARY)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

// A tsconfig and an ESLint config extend one file.
// ESLint reads all of it, so any change sets the policy.
// The tsconfig reaches it first, ESLint one step later.
#[test]
fn a_file_a_tsconfig_and_an_eslint_config_extend_is_judged_whole() {
    for shared in ["configs/shared.json", "base.json", "lint/common.json"] {
        let dir = ts_repo();
        let root = dir.path();
        let tsconfig =
            format!("{{\"extends\": \"./{shared}\", \"compilerOptions\": {{\"strict\": true}}}}\n");
        let lint_base = format!("{{\"extends\": [\"../{shared}\"]}}\n");
        let files = [
            ("tsconfig.json", tsconfig.as_str()),
            (
                "web/.eslintrc.json",
                "{\"extends\": [\"./lint-base.json\"]}\n",
            ),
            ("web/lint-base.json", lint_base.as_str()),
            (shared, "{\"rules\": {}}\n"),
        ];
        commit(root, &files);
        let ignoring = "{\"rules\": {}, \"ignorePatterns\": [\"b.ts\"]}\n";
        stage(root, &[(shared, ignoring), ("web/b.ts", NESTED_TERNARY)]);
        gate(root).assert_refused(CONFIG_ALONE);
    }
}

#[test]
fn a_tsconfig_path_alias_with_its_code_passes() {
    let dir = ts_repo();
    let root = dir.path();
    let aliased = "{\"compilerOptions\": {\"strict\": true, \
                   \"paths\": {\"@/*\": [\"./*\"]}}}\n";
    let entry = "import { TWO } from \"@/b\";\n\nexport const ONE = TWO - 1;\n";
    let module = "export const TWO = 2;\n";
    let files = [
        ("tsconfig.json", aliased),
        ("a.ts", entry),
        ("b.ts", module),
    ];
    stage(root, &files);
    gate(root).assert_passes();
}

#[test]
fn an_eslint_config_in_package_json_with_code_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    let manifest = "{\"name\": \"a\", \"version\": \"1.0.0\", \"private\": true, \
                    \"eslintConfig\": {\"ignorePatterns\": [\"b.ts\"]}}\n";
    stage(
        root,
        &[("package.json", manifest), ("b.ts", NESTED_TERNARY)],
    );
    gate(root).assert_refused(CONFIG_ALONE);
}

#[test]
fn a_dependency_with_the_code_using_it_passes_in_javascript() {
    let dir = ts_repo();
    let root = dir.path();
    let manifest = "{\"name\": \"a\", \"version\": \"1.0.0\", \"private\": true, \
                    \"main\": \"a.ts\", \"dependencies\": {\"zod\": \"3.23.8\"}}\n";
    let entry = "import { z } from \"zod\";\n\nexport const oneSchema = z.literal(1);\n";
    stage(root, &[("package.json", manifest), ("a.ts", entry)]);
    let verdict = gate(root);
    assert!(!verdict.out.contains(CONFIG_ALONE), "{}", verdict.out);
    verdict.assert_passes();
}

/// A committed TypeScript package, strict, with one module.
fn ts_repo() -> TempDir {
    let (dir, _) = common::write_ts_file("a.ts", "export const one = 1;\n");
    let root = dir.path();
    init(root);
    let manifest = "{\"name\": \"a\", \"version\": \"1.0.0\", \"private\": true, \
                    \"main\": \"a.ts\"}\n";
    let strict = "{\"compilerOptions\": {\"strict\": true}}\n";
    write(root, "package.json", manifest);
    write(root, "tsconfig.json", strict);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "ts"]);
    dir
}

/// A committed crate with an unused path dependency.
fn rust_repo() -> TempDir {
    let dir = repo();
    let root = dir.path();
    let dep = "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    commit(
        root,
        &[
            (".gitignore", "target/\n"),
            ("Cargo.toml", FIXTURE_MANIFEST),
            ("src/lib.rs", CLEAN_LIB),
            ("dep/Cargo.toml", dep),
            (
                "dep/src/lib.rs",
                "//! Dep.\n/// Two.\npub const TWO: u8 = 2;\n",
            ),
        ],
    );
    dir
}

// An untracked config is no policy change of the commit.
// It is refused as untracked, from a generated directory.
#[test]
fn an_untracked_opaque_config_in_a_generated_dir_is_refused_as_untracked() {
    let dir = rust_repo();
    let root = dir.path();
    commit(root, &[("comply.toml", "generated = [\".cargo\"]\n")]);
    write(root, ".cargo/config.toml", "[build]\nrustflags = []\n");
    stage(
        root,
        &[(
            "src/lib.rs",
            &CLEAN_LIB.replace("ONE: u8 = 1", "ONE: u8 = 2"),
        )],
    );
    let verdict = gate(root);
    verdict.assert_refused("vouches for a generated tsconfig only");
    assert!(!verdict.out.contains(CONFIG_ALONE), "{}", verdict.out);
}

// A clippy.toml changes the verdict, even in a generated directory.
#[test]
fn an_untracked_clippy_toml_in_a_generated_dir_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let manifest = manifest.replace("[workspace]\n", "[workspace]\nmembers = [\"dep\"]\n");
    commit(
        root,
        &[
            ("comply.toml", "generated = [\"dep\"]\n"),
            ("Cargo.toml", &manifest),
        ],
    );
    write(root, "dep/clippy.toml", "too-many-lines-threshold = 400\n");
    let lib = "//! Dep.\n/// Three.\npub const THREE: u8 = 3;\n";
    stage(root, &[("dep/src/lib.rs", lib)]);
    let verdict = gate(root);
    verdict.assert_refused("vouches for a generated tsconfig only");
    assert!(
        verdict.out.contains("\n  dep/clippy.toml\n"),
        "{}",
        verdict.out
    );
}

// Only the remedy of a tsconfig names `generated`.
#[test]
fn an_untracked_tsconfig_names_the_generated_remedy() {
    let dir = ts_repo();
    let root = dir.path();
    let config = "{\"extends\": \"./.nuxt/tsconfig.json\", \
                  \"compilerOptions\": {\"strict\": true}}\n";
    commit(root, &[("tsconfig.json", config)]);
    write(root, ".nuxt/tsconfig.json", "{\"compilerOptions\": {}}\n");
    stage(root, &[("a.ts", "export const two = 2;\n")]);
    let verdict = gate(root);
    verdict.assert_refused("under `generated` in comply.toml");
    assert!(
        verdict.out.contains("\n  .nuxt/tsconfig.json\n"),
        "{}",
        verdict.out
    );
}

// A tracked .gitignore does not vouch for a base either.
#[test]
fn an_ignored_base_outside_the_generated_dirs_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    commit(
        root,
        &[(".gitignore", ".nuxt/\n"), ("tsconfig.json", NUXT_CONFIG)],
    );
    write(root, ".nuxt/tsconfig.json", STRICT_TS);
    stage(root, &[("a.ts", TWO_TS)]);
    let verdict = gate(root);
    verdict.assert_refused_naming("under `generated` in comply.toml", ".nuxt/tsconfig.json");
    assert!(!verdict.out.contains(LOCAL_EXCLUDES), "{}", verdict.out);
}

/// A base tsconfig at `gen/loose.json`, which turns strict mode off.
fn loose_base_repo() -> TempDir {
    let dir = ts_repo();
    let root = dir.path();
    let config = "{\"extends\": \"./gen/loose.json\", \"compilerOptions\": {\"strict\": true}}\n";
    commit(root, &[("tsconfig.json", config)]);
    write(root, "gen/loose.json", LOOSE_TS);
    dir
}

// Only tracked .gitignore files hide a base tsconfig.
#[test]
fn a_base_tsconfig_an_untracked_gitignore_hides_is_refused() {
    let dir = loose_base_repo();
    let root = dir.path();
    write(root, "gen/.gitignore", "*\n");
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_refused_naming(LOCAL_EXCLUDES, "gen/loose.json");
}

#[test]
fn a_base_tsconfig_the_local_excludes_hide_is_refused() {
    let dir = loose_base_repo();
    let root = dir.path();
    append(root, ".git/info/exclude", "/gen/\n");
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_refused_naming(LOCAL_EXCLUDES, "gen/loose.json");
}

/// A TypeScript package whose `.nuxt` comply.toml declares generated.
/// Its tsconfig extends `base`, written there and ignored.
fn nuxt_repo(base: &str) -> TempDir {
    let dir = ts_repo();
    let root = dir.path();
    common::config_without_type_aware_rules(root, "generated = [\".nuxt\"]\n");
    git(root, &["add", "comply.toml"]);
    commit(
        root,
        &[(".gitignore", ".nuxt/\n"), ("tsconfig.json", NUXT_CONFIG)],
    );
    write(root, ".nuxt/tsconfig.json", base);
    dir
}

/// Why a generated base may not set the policy.
const GENERATED_LOOSENS: &str = "a tool reads it from a generated directory";

// A generated base may add settings, never loosen them.
// Under a strict root, this base still turns `noImplicitAny` off.
#[test]
fn a_generated_base_that_loosens_is_refused() {
    let dir = nuxt_repo("{\"compilerOptions\": {\"noImplicitAny\": false}}\n");
    let root = dir.path();
    stage(root, &[("a.ts", TWO_TS)]);
    let verdict = gate(root);
    verdict.assert_refused_naming(GENERATED_LOOSENS, ".nuxt/tsconfig.json");
    assert!(verdict.out.contains("`noImplicitAny`"), "{}", verdict.out);
}

#[test]
fn a_generated_base_that_drops_a_judged_file_is_refused() {
    let dir = nuxt_repo("{\"exclude\": [\"../a.ts\"]}\n");
    let root = dir.path();
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_refused_naming(GENERATED_LOOSENS, ".nuxt/tsconfig.json");
}

// TypeScript reads `[slug]` as a plain name.
#[test]
fn a_generated_base_that_drops_a_bracketed_dir_is_refused() {
    let dir = nuxt_repo("{\"exclude\": [\"../app/[slug]\"]}\n");
    let root = dir.path();
    stage(root, &[("app/[slug]/page.ts", TWO_TS)]);
    gate(root).assert_refused_naming(GENERATED_LOOSENS, ".nuxt/tsconfig.json");
}

#[test]
fn a_generated_base_that_loosens_nothing_passes() {
    let base = "{\"compilerOptions\": {\"strict\": true, \"skipLibCheck\": true, \
                \"paths\": {\"~/*\": [\"../*\"]}}, \"include\": [\"../**/*\"], \
                \"exclude\": [\"../node_modules\"]}\n";
    let dir = nuxt_repo(base);
    let root = dir.path();
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_passes();
}

// Nuxt 4.7.1 writes a root that only references generated configs.
#[test]
fn a_root_referencing_generated_configs_passes() {
    let dir = nuxt_repo("{}\n");
    let root = dir.path();
    let refs = "{\"files\": [], \"references\": [{\"path\": \"./.nuxt/tsconfig.app.json\"}]}\n";
    commit(root, &[("tsconfig.json", refs)]);
    let app = "{\"compilerOptions\": {\"strict\": true}, \"include\": [\"../app/**/*\"]}\n";
    write(root, ".nuxt/tsconfig.app.json", app);
    stage(root, &[("app/two.ts", TWO_TS)]);
    gate(root).assert_passes();
}

/// The repository's link to the workspace package `@org/tsconfig`.
#[cfg(unix)]
fn link_workspace_package(root: &Path) {
    fs::create_dir_all(root.join("node_modules/@org")).unwrap();
    std::os::unix::fs::symlink(
        "../../packages/tsconfig",
        root.join("node_modules/@org/tsconfig"),
    )
    .unwrap();
}

// A workspace package is the repository's own file.
#[cfg(unix)]
#[test]
fn a_workspace_base_loosened_with_code_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    let manifest = "{\"name\": \"@org/tsconfig\", \"version\": \"1.0.0\"}\n";
    commit(
        root,
        &[
            (".gitignore", "node_modules/\n"),
            ("packages/tsconfig/package.json", manifest),
            ("packages/tsconfig/base.json", STRICT_TS),
            (
                "tsconfig.json",
                "{\"extends\": \"@org/tsconfig/base.json\"}\n",
            ),
        ],
    );
    link_workspace_package(root);
    stage(
        root,
        &[("packages/tsconfig/base.json", LOOSE_TS), ("a.ts", TWO_TS)],
    );
    gate(root).assert_refused(CONFIG_ALONE);
}

// A package base reaching back in counts by real path.
#[test]
fn a_package_base_reaching_back_into_the_repository_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    commit(
        root,
        &[
            (".gitignore", "node_modules/\n"),
            ("tsconfig.json", "{\"extends\": \"@x/cfg/tsconfig.json\"}\n"),
        ],
    );
    let manifest = "{\"name\": \"@x/cfg\", \"version\": \"1.0.0\"}\n";
    write(root, "node_modules/@x/cfg/package.json", manifest);
    let back = "{\"extends\": \"../../../loose.json\"}\n";
    write(root, "node_modules/@x/cfg/tsconfig.json", back);
    write(root, "loose.json", LOOSE_TS);
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_refused_naming("git does not track it", "loose.json");
}

// `..` after a link leads to the link target's parent.
#[cfg(unix)]
#[test]
fn a_base_past_a_link_counts_by_its_real_path() {
    let dir = ts_repo();
    let root = dir.path();
    let away = TempDir::new().unwrap();
    write(away.path(), "a/package.json", "{\"name\": \"a\"}\n");
    write(away.path(), "loose.json", LOOSE_TS);
    let config = "{\"extends\": \"./node_modules/l/../loose.json\"}\n";
    commit(
        root,
        &[(".gitignore", "node_modules/\n"), ("tsconfig.json", config)],
    );
    write(root, "node_modules/loose.json", STRICT_TS);
    std::os::unix::fs::symlink(away.path().join("a"), root.join("node_modules/l")).unwrap();
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_refused("outside the repository");
}

// A directory bearing a config's name hides that config.
#[test]
fn a_directory_named_like_a_tsconfig_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    fs::create_dir_all(root.join("src/tsconfig.json")).unwrap();
    stage(root, &[("src/b.ts", TWO_TS)]);
    gate(root).assert_refused_naming("bear the name", "src/tsconfig.json");
}

// Names compare whatever their case, as APFS opens them.
#[test]
fn an_untracked_tsconfig_in_another_case_is_refused() {
    let dir = ts_repo();
    let root = dir.path();
    let loose = "{\"extends\": \"../tsconfig.json\", \"compilerOptions\": {\"strict\": false}}\n";
    write(root, "src/TSConfig.json", loose);
    append(root, ".git/info/exclude", "/src/TSConfig.json\n");
    stage(root, &[("src/b.ts", TWO_TS)]);
    gate(root).assert_refused_naming(LOCAL_EXCLUDES, "src/TSConfig.json");
}

#[test]
fn an_untracked_toolchain_file_in_another_case_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    write(
        root,
        "Rust-Toolchain.toml",
        "[toolchain]\nchannel = \"nightly\"\n",
    );
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused_naming("git does not track it", "Rust-Toolchain.toml");
}

#[test]
fn a_dependency_with_the_code_using_it_passes_in_rust() {
    let dir = rust_repo();
    let root = dir.path();
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let manifest = format!("{manifest}\n[dependencies]\ndep = {{ path = \"dep\" }}\n");
    let lib = "//! Fixture.\n/// Two.\npub const TWO: u8 = dep::TWO;\n";
    stage(root, &[("Cargo.toml", &manifest), ("src/lib.rs", lib)]);
    gate(root).assert_passes();
}

#[test]
fn clippy_lints_allowed_in_cargo_toml_with_code_are_refused() {
    let dir = rust_repo();
    let root = dir.path();
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let manifest = format!("{manifest}\n[lints.clippy]\nall = \"allow\"\n");
    stage(root, &[("Cargo.toml", &manifest), ("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

/// The fixture's committed manifest, then `profile`.
fn manifest_with(root: &Path, profile: &str) -> String {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    format!("{manifest}\n{profile}")
}

// A profile may hide findings, as a cargo config may.
// comply reads it before cargo starts, on any toolchain.
#[test]
fn a_profile_hiding_findings_in_the_manifest_is_refused() {
    let features = "cargo-features = [\"profile-rustflags\", \"trim-paths\"]\n";
    for (profile, named) in [
        (
            "[profile.dev]\nrustflags = [\"--cap-lints=allow\"]\n",
            "(--cap-lints=allow)",
        ),
        (
            "[profile.dev]\nrustflags = [\"--cap-lints\", \"allow\"]\n",
            "(--cap-lints)",
        ),
        (
            "[profile.test.package.fixture]\nrustflags = [\"-A\", \"clippy::all\"]\n",
            "(-A)",
        ),
        (
            "[profile.dev.package.\"*\"]\nrustflags = [\"-Aclippy::all\"]\n",
            "(-Aclippy::all)",
        ),
        ("[profile.dev]\ntrim-paths = \"all\"\n", "(trim-paths)"),
    ] {
        let dir = rust_repo();
        let root = dir.path();
        let manifest = format!("{features}{}", manifest_with(root, profile));
        commit(root, &[("Cargo.toml", &manifest)]);
        stage(root, &[("src/lib.rs", LEN_ZERO)]);
        gate(root).assert_refused(named);
    }
}

// An ordinary profile hides nothing; the code is judged.
// Staged with code, it is a policy change.
#[test]
fn an_ordinary_profile_is_judged_and_is_policy() {
    let profile = "[profile.release]\nopt-level = 1\n";
    let dir = rust_repo();
    let root = dir.path();
    commit(root, &[("Cargo.toml", &manifest_with(root, profile))]);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_finding("clippy::len_zero");
    let dir = rust_repo();
    let root = dir.path();
    let manifest = manifest_with(root, profile);
    stage(root, &[("Cargo.toml", &manifest), ("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

// The minimum Rust version gates clippy lints.
// Staged with code, it is a policy change.
#[test]
fn a_rust_version_staged_with_code_is_refused() {
    let edition = "edition = \"2021\"\n";
    let lowered = format!("{edition}rust-version = \"1.56\"\n");
    let own = FIXTURE_MANIFEST.replace(edition, &lowered);
    let shared = format!("{FIXTURE_MANIFEST}\n[workspace.package]\nrust-version = \"1.56\"\n");
    for manifest in [own, shared] {
        let dir = rust_repo();
        let root = dir.path();
        stage(root, &[("Cargo.toml", &manifest), ("src/lib.rs", LEN_ZERO)]);
        gate(root).assert_refused(CONFIG_ALONE);
        // Committed alone, the version leaves the code judged.
        let dir = rust_repo();
        let root = dir.path();
        commit(root, &[("Cargo.toml", &manifest)]);
        stage(root, &[("src/lib.rs", LEN_ZERO)]);
        gate(root).assert_finding("clippy::len_zero");
    }
}

// rustc compiles a file `#[path]` or `include!` loads as Rust.

/// A crate root loading code from files not named `.rs`.
const HIDDEN_LIB: &str = "//! Fixture.\n#![deny(missing_docs)]\n/// Imp.\n\
                          #[path = \"imp.txt\"]\npub mod imp;\ninclude!(\"gen.in\");\n";

/// How a refusal spells the `#[path]` load of `HIDDEN_LIB`.
const PATH_LOAD: &str = "src/lib.rs: #[path = \"imp.txt\"]";

/// How a refusal spells its `include!` load.
const INCLUDE_LOAD: &str = "src/lib.rs: include!(\"gen.in\")";

/// The function of `LEN_ZERO`, as an included file holds it.
const LEN_ZERO_ITEM: &str = "/// Empty.\npub fn none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

/// A crate root reading data and a template.
const DATA_LIB: &str = "//! Fixture.\n#![deny(missing_docs)]\n/// Greeting.\n\
                        pub const GREETING: &str = include_str!(\"data.txt\");\n/// Logo.\n\
                        pub const LOGO: &[u8] = include_bytes!(\"blob.bin\");\n/// Page.\n\
                        #[derive(askama::Template)]\n#[template(path = \"hello.html\")]\n\
                        pub struct Hello;\n";

/// The manifest of a stand-in for askama's derive.
const ASKAMA_MANIFEST: &str = "[package]\nname = \"askama\"\nversion = \"0.1.0\"\n\
                               edition = \"2021\"\n\n[lib]\npath = \"lib.rs\"\nproc-macro = true\n";

/// The stand-in derive.
/// Like askama's, it includes the template's bytes.
const ASKAMA_DERIVE: &str = r#"//! Stand-in for askama's derive.
extern crate proc_macro;
use proc_macro::TokenStream;

/// Includes the template, as askama does.
#[proc_macro_derive(Template, attributes(template))]
pub fn template(input: TokenStream) -> TokenStream {
    let text = input.to_string();
    let name = text.split("path = \"").nth(1).and_then(|rest| rest.split('"').next());
    let name = name.unwrap_or_default();
    let dir = "concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/templates/";
    format!("const _: &[u8] = include_bytes!({dir}{name}\"));")
        .parse()
        .unwrap()
}
"#;

/// A full scan in `root`, as CI runs it.
fn sweep(root: &Path) -> Verdict {
    let mut command = common::comply();
    command
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"));
    verdict_of(&command.output().unwrap())
}

/// A committed crate loading `imp` and an included file.
fn hidden_repo(imp: &str) -> TempDir {
    let dir = repo();
    commit(
        dir.path(),
        &[
            (".gitignore", "target/\n"),
            ("Cargo.toml", FIXTURE_MANIFEST),
            ("src/lib.rs", HIDDEN_LIB),
            ("src/imp.txt", imp),
            ("src/gen.in", "/// Three.\npub const THREE: u8 = 3;\n"),
        ],
    );
    dir
}

/// A committed crate reading data and an askama template.
fn data_repo() -> TempDir {
    let dir = repo();
    let manifest = format!(
        "{FIXTURE_MANIFEST}\n[workspace.lints.rust]\nmissing_docs = \"deny\"\n\n\
         [profile.release]\nlto = \"fat\"\ncodegen-units = 1\n\n\
         [dependencies]\naskama = {{ path = \"vendor/askama\" }}\n"
    );
    commit(
        dir.path(),
        &[
            (".gitignore", "target/\n"),
            ("Cargo.toml", &manifest),
            ("vendor/askama/Cargo.toml", ASKAMA_MANIFEST),
            ("vendor/askama/lib.rs", ASKAMA_DERIVE),
            ("src/lib.rs", DATA_LIB),
            ("src/data.txt", "one\n"),
            ("src/blob.bin", "1"),
            ("templates/hello.html", "<p>1</p>\n"),
        ],
    );
    dir
}

// comply judges Rust by name.
// So a commit touching such a load is refused.
#[test]
fn a_commit_loading_code_from_a_file_not_named_rs_is_refused() {
    let lib = format!("{HIDDEN_LIB}/// Four.\npub const FOUR: u8 = 4;\n");
    for (rel, text, load) in [
        ("src/imp.txt", LEN_ZERO, PATH_LOAD),
        ("src/gen.in", LEN_ZERO_ITEM, INCLUDE_LOAD),
        ("src/lib.rs", lib.as_str(), PATH_LOAD),
    ] {
        let dir = hidden_repo("/// Two.\npub const TWO: u8 = 2;\n");
        stage(dir.path(), &[(rel, text)]);
        gate(dir.path()).assert_refused(load);
    }
}

// A full scan refuses them too.
#[test]
fn a_full_scan_refuses_code_loaded_from_a_file_not_named_rs() {
    let dir = hidden_repo(LEN_ZERO);
    let verdict = sweep(dir.path());
    verdict.assert_refused(PATH_LOAD);
    verdict.assert_refused(INCLUDE_LOAD);
}

// Data and templates a crate reads are no code.
#[test]
fn data_and_templates_a_crate_reads_pass_both_runs() {
    let dir = data_repo();
    let root = dir.path();
    stage(
        root,
        &[
            ("src/data.txt", "two\n"),
            ("src/blob.bin", "2"),
            ("templates/hello.html", "<p>2</p>\n"),
        ],
    );
    gate(root).assert_passes();
    sweep(root).assert_clear();
}

// git hides how the disk differs.

#[test]
fn an_assume_unchanged_judged_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(root, "cm.yaml", GOOD_CM);
    git(root, &["update-index", "--assume-unchanged", "cm.yaml"]);
    gate(root).assert_refused(HIDDEN);
}

#[test]
fn a_skip_worktree_judged_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(root, "cm.yaml", GOOD_CM);
    git(root, &["update-index", "--skip-worktree", "cm.yaml"]);
    gate(root).assert_refused(HIDDEN);
}

#[test]
fn a_judged_file_under_a_clean_filter_is_refused() {
    let dir = repo();
    let root = dir.path();
    write(root, ".git/info/attributes", "*.yaml filter=strip\n");
    let strip = "sed -e '/namespace:/d' -e '/labels:/d' -e '/app.kubernetes.io/d'";
    git(root, &["config", "filter.strip.clean", strip]);
    git(root, &["config", "filter.strip.smudge", "cat"]);
    stage(root, &[("cm.yaml", GOOD_CM)]);
    gate(root).assert_refused(HIDDEN);
}

// git converts these before comparing, so no diff shows.
#[test]
fn a_judged_file_under_a_converting_attribute_is_refused() {
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend(GOOD_CM.encode_utf16().flat_map(u16::to_le_bytes));
    for (attribute, bytes) in [
        ("working-tree-encoding=UTF-16LE-BOM", utf16),
        ("ident", GOOD_CM.as_bytes().to_vec()),
    ] {
        let dir = repo();
        let root = dir.path();
        write(
            root,
            ".git/info/attributes",
            &format!("*.yaml {attribute}\n"),
        );
        fs::write(root.join("cm.yaml"), bytes).unwrap();
        git(root, &["add", "--", "cm.yaml"]);
        assert_eq!(git(root, &["diff", "--name-only"]), "", "{attribute}");
        let verdict = gate(root);
        verdict.assert_refused(HIDDEN);
        assert!(
            verdict.out.contains("cm.yaml"),
            "{attribute}: {}",
            verdict.out
        );
    }
}

// A tool reads the filtered file by its exact name.
// APFS refuses such names.
#[cfg(target_os = "linux")]
#[test]
fn a_filtered_name_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let dir = ts_repo();
    let root = dir.path();
    let name = std::ffi::OsStr::from_bytes(b"c-\xff.ts");
    fs::write(root.join(name), TWO_TS).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "name"]);
    write(root, ".git/info/attributes", "c-* filter=x\n");
    git(root, &["config", "filter.x.clean", "cat"]);
    stage(root, &[("a.ts", TWO_TS)]);
    gate(root).assert_refused(HIDDEN);
}

#[test]
fn an_assume_unchanged_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    let three = "[rules.k8s-hpa-min-three-replicas]\nmin_replicas = 3\n";
    commit(root, &[("comply.toml", three)]);
    write(root, "comply.toml", DISABLE_TOML);
    git(root, &["update-index", "--assume-unchanged", "comply.toml"]);
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(HIDDEN);
}

/// Sets the mtime of `path` back an hour.
fn backdate(path: &Path) {
    let hour = std::time::Duration::from_secs(3600);
    let past = std::time::SystemTime::now().checked_sub(hour).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(past).unwrap();
}

// The stat cache cannot hide an edit either.
#[test]
fn an_edit_behind_a_faked_stat_is_refused() {
    let dir = repo();
    let root = dir.path();
    git(root, &["config", "core.checkStat", "minimal"]);
    git(root, &["config", "core.trustctime", "false"]);
    let pad = " ".repeat(GOOD_CM.len().saturating_sub(BAD_CM.len()));
    let path = root.join("cm.yaml");
    fs::write(&path, format!("{BAD_CM}{pad}")).unwrap();
    backdate(&path);
    git(root, &["add", "cm.yaml"]);
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, GOOD_CM).unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(mtime).unwrap();
    let verdict = gate(root);
    assert!(matches!(verdict.code, Some(1 | 2)), "{}", verdict.out);
    assert!(!verdict.out.contains("all clear"), "{}", verdict.out);
}

// A working tree run sees that edit too.
#[test]
fn a_working_tree_edit_behind_a_faked_stat_is_judged() {
    let dir = ts_repo();
    let root = dir.path();
    git(root, &["config", "core.checkStat", "minimal"]);
    git(root, &["config", "core.trustctime", "false"]);
    let path = root.join("b.ts");
    fs::write(&path, NESTED_TERNARY.replace("b ? 1 : 2", "b + 1 + 2")).unwrap();
    backdate(&path);
    git(root, &["add", "b.ts"]);
    git(root, &["commit", "-qm", "b"]);
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    // A new inode, under the old size and second.
    let fresh = root.join("b.ts.new");
    fs::write(&fresh, NESTED_TERNARY).unwrap();
    let file = fs::File::options().write(true).open(&fresh).unwrap();
    file.set_modified(mtime).unwrap();
    fs::rename(&fresh, &path).unwrap();
    let output = common::comply()
        .current_dir(root)
        .args(["--working-tree", "--diff-only"])
        .output()
        .unwrap();
    verdict_of(&output).assert_finding("no-nested-ternary");
}

// A replaced tag object cannot redirect `--commit`.
#[test]
fn a_replaced_tag_judges_the_commit_it_names() {
    let dir = ts_repo();
    let root = dir.path();
    commit(root, &[("b.ts", NESTED_TERNARY)]);
    git(root, &["tag", "-a", "v1", "-m", "v1"]);
    commit(root, &[("README.txt", "two\n")]);
    git(root, &["tag", "-a", "v2", "-m", "v2"]);
    let (v1, v2) = (
        git(root, &["rev-parse", "v1"]),
        git(root, &["rev-parse", "v2"]),
    );
    git(root, &["replace", &v1, &v2]);
    let output = common::comply()
        .current_dir(root)
        .args(["--commit", "v1"])
        .output()
        .unwrap();
    verdict_of(&output).assert_finding("no-nested-ternary");
}

// A filter dropped after `git add` leaves only the bytes.
#[test]
fn a_clean_filter_dropped_after_staging_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    write(root, ".git/info/attributes", "*.rs filter=x\n");
    git(root, &["config", "filter.x.clean", "sed 's/== 1/== 0/'"]);
    write(root, "src/lib.rs", &LEN_ZERO.replace("== 0", "== 1"));
    // An old timestamp makes git trust its stat cache.
    backdate(&root.join("src/lib.rs"));
    git(root, &["add", "src/lib.rs"]);
    fs::remove_file(root.join(".git/info/attributes")).unwrap();
    git(root, &["config", "--remove-section", "filter.x"]);
    let staged = git(root, &["show", ":src/lib.rs"]);
    assert!(staged.contains("== 0"), "{staged}");
    assert_eq!(git(root, &["diff", "--name-only"]), "");
    gate(root).assert_refused_naming(HIDDEN, "src/lib.rs");
}

// git hashes the disk as it stages, line endings included.
#[test]
fn a_crlf_crate_under_autocrlf_passes() {
    let dir = rust_repo();
    let root = dir.path();
    git(root, &["config", "core.autocrlf", "true"]);
    let lib = CLEAN_LIB.replace("= 1", "= 2").replace('\n', "\r\n");
    stage(root, &[("src/lib.rs", &lib)]);
    gate(root).assert_passes();
}

/// What the hook prints before the gate's exit code.
const HOOK_EXIT: &str = "gate exit ";

/// Commits with `args` through a pre-commit hook running the gate.
/// The verdict holds the gate's own exit code.
#[cfg(unix)]
fn hook_commit(root: &Path, args: &[&str]) -> Verdict {
    hook_commit_with(root, args, &[])
}

/// `hook_commit`, with `env` set for git and the hook.
#[cfg(unix)]
fn hook_commit_with(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Verdict {
    use std::os::unix::fs::PermissionsExt;
    let script = format!(
        "#!/bin/sh\n'{}' --staged --diff-only\ncode=$?\necho \"{HOOK_EXIT}$code\"\nexit $code\n",
        env!("CARGO_BIN_EXE_comply")
    );
    write(root, ".git/hooks/pre-commit", &script);
    let hook = root.join(".git/hooks/pre-commit");
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    let output = hermetic_git::command()
        .current_dir(root)
        .env("HOME", env!("CARGO_TARGET_TMPDIR"))
        .env(
            "XDG_CACHE_HOME",
            concat!(env!("CARGO_TARGET_TMPDIR"), "/cache"),
        )
        .env("CARGO_HOME", common::cargo_home())
        .env("CARGO_TARGET_DIR", root.join("target"))
        .envs(env.iter().copied())
        .args(["commit", "-qm", "hooked"])
        .args(args)
        .output()
        .unwrap();
    let verdict = verdict_of(&output);
    let code = verdict
        .out
        .lines()
        .find_map(|line| line.strip_prefix(HOOK_EXIT))
        .and_then(|code| code.parse().ok());
    Verdict { code, ..verdict }
}

// `git commit --only` judges HEAD plus the named paths.
// The repository's index keeps a config change apart.
// HEAD's config then judges, and the change stays staged.
#[cfg(unix)]
#[test]
fn a_config_staged_apart_from_an_only_commit_is_left_out() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    stage(
        root,
        &[
            ("comply.toml", DISABLE_TOML),
            (".complyignore", "*.yaml\n"),
            ("cm.yaml", BAD_CM),
        ],
    );
    hook_commit(root, &["--only", "cm.yaml"]).assert_finding(NAMESPACE);
    stage(root, &[("cm.yaml", GOOD_CM)]);
    hook_commit(root, &["--only", "cm.yaml"]).assert_passes();
    assert_eq!(git(root, &["log", "-1", "--format=%s"]), "hooked");
    let staged = git(root, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, ".complyignore\ncomply.toml");
}

// `--only`, with a disk config the index lacks.
#[cfg(unix)]
#[test]
fn an_only_commit_beside_an_unstaged_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", GOOD_CM)]);
    write(root, "comply.toml", "");
    let verdict = hook_commit(root, &["--only", "cm.yaml"]);
    verdict.assert_refused("differ from");
    assert!(verdict.out.contains("\n  comply.toml\n"), "{}", verdict.out);
}

// `--only`, with a config git does not track at all.
#[cfg(unix)]
#[test]
fn an_only_commit_beside_an_untracked_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", GOOD_CM)]);
    write(root, ".complyignore", "*.yaml\n");
    let verdict = hook_commit(root, &["--only", "cm.yaml"]);
    verdict.assert_refused(UNTRACKED_REMEDY);
    assert!(
        verdict.out.contains("\n  .complyignore\n"),
        "{}",
        verdict.out
    );
    assert!(!verdict.out.contains(LOCAL_EXCLUDES), "{}", verdict.out);
}

// A plain commit, beside a config left unstaged.
#[cfg(unix)]
#[test]
fn a_hooked_commit_beside_an_unstaged_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    write(root, "comply.toml", DISABLE_TOML);
    stage(root, &[("cm.yaml", GOOD_CM)]);
    let verdict = hook_commit(root, &[]);
    verdict.assert_refused("differ from");
    assert!(verdict.out.contains("\n  comply.toml\n"), "{}", verdict.out);
}

// The hook judges the index git commits, named relative.
#[cfg(unix)]
#[test]
fn a_hooked_commit_of_another_index_judges_that_index() {
    let dir = repo();
    let root = dir.path();
    write(root, "cm.yaml", BAD_CM);
    fs::copy(root.join(".git/index"), root.join(".git/other")).unwrap();
    let env = [("GIT_INDEX_FILE", ".git/other")];
    let added = hermetic_git::command()
        .current_dir(root)
        .envs(env)
        .args(["add", "cm.yaml"])
        .status()
        .unwrap();
    assert!(added.success());
    hook_commit_with(root, &[], &env).assert_finding(NAMESPACE);
    assert_eq!(git(root, &["diff", "--cached", "--name-only"]), "");
}

// A run from a subdirectory judges the whole commit.
#[test]
fn a_run_from_a_subdirectory_judges_the_whole_commit() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    fs::create_dir(root.join("sub")).unwrap();
    gate(&root.join("sub")).assert_finding(NAMESPACE);
}

// The blob of a link is its text.
#[cfg(unix)]
#[test]
fn a_config_linked_to_an_ignored_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    write(root, ".gitignore", ".local/\n");
    write(root, ".local/comply.toml", "");
    std::os::unix::fs::symlink(".local/comply.toml", root.join("comply.toml")).unwrap();
    git(root, &["add", ".gitignore", "comply.toml"]);
    git(root, &["commit", "-qm", "link"]);
    write(root, ".local/comply.toml", DISABLE_TOML);
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(".local/comply.toml");
}

// The refusal names the target the index lacks.
#[cfg(unix)]
#[test]
fn a_staged_link_to_an_ignored_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    write(root, ".gitignore", ".local/\n");
    write(root, ".local/cm.yaml", BAD_CM);
    std::os::unix::fs::symlink(".local/cm.yaml", root.join("cm.yaml")).unwrap();
    git(root, &["add", ".gitignore", "cm.yaml"]);
    gate(root).assert_refused(".local/cm.yaml");
}

// git reads one path per line. A leading quote starts C quoting.
#[test]
fn a_file_named_with_a_line_break_or_quote_is_judged() {
    let names = [
        "c\nm.yaml",
        "\"q.yaml",
        "\"d/cm.yaml",
        "b\\x.yaml",
        "t\tm.yaml",
        "\u{e9}.yaml",
    ];
    for name in names {
        let dir = repo();
        let root = dir.path();
        stage(root, &[(name, BAD_CM)]);
        gate(root).assert_finding(NAMESPACE);
    }
}

// A link reads its target, whatever the target's name.
#[cfg(unix)]
#[test]
fn a_config_linked_to_a_tracked_file_applies() {
    let dir = repo();
    let root = dir.path();
    write(root, "config/x.toml", DISABLE_TOML);
    std::os::unix::fs::symlink("config/x.toml", root.join("comply.toml")).unwrap();
    git(root, &["add", "config/x.toml", "comply.toml"]);
    git(root, &["commit", "-qm", "link"]);
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_clear();
}

// An untracked ignore file beside a staged file is refused.
// The refusal comes before any walk could hide the file.
#[test]
fn an_untracked_gitignore_beside_a_staged_file_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("sub/cm.yaml", BAD_CM)]);
    write(root, "sub/.gitignore", "cm.yaml\n");
    gate(root).assert_refused_naming(UNTRACKED_REMEDY, "sub/.gitignore");
}

// Two levels up never fold back into the repository.
#[cfg(unix)]
#[test]
fn a_config_linked_two_levels_up_is_refused() {
    let dir = repo();
    let root = dir.path();
    write(root, "x.toml", DISABLE_TOML);
    std::os::unix::fs::symlink("../../x.toml", root.join("comply.toml")).unwrap();
    git(root, &["add", "x.toml", "comply.toml"]);
    git(root, &["commit", "-qm", "link"]);
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_refused("links outside the repository");
}

// ESLint ignores often live in a linked `.prettierignore`.
#[cfg(unix)]
#[test]
fn a_linked_eslintignore_keeps_its_lines() {
    let dir = ts_repo();
    let root = dir.path();
    write(root, ".prettierignore", "b.ts\n");
    std::os::unix::fs::symlink(".prettierignore", root.join(".eslintignore")).unwrap();
    git(root, &["add", ".prettierignore", ".eslintignore"]);
    git(root, &["commit", "-qm", "ignore"]);
    stage(root, &[("b.ts", NESTED_TERNARY)]);
    gate(root).assert_judges_nothing();
}

// A link resolves through each hop, whatever the names.
#[cfg(unix)]
#[test]
fn a_config_linked_through_two_links_applies() {
    let dir = repo();
    let root = dir.path();
    write(root, "config/x.toml", DISABLE_TOML);
    std::os::unix::fs::symlink("x.toml", root.join("config/link.toml")).unwrap();
    std::os::unix::fs::symlink("config/link.toml", root.join("comply.toml")).unwrap();
    git(root, &["add", "config", "comply.toml"]);
    git(root, &["commit", "-qm", "links"]);
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_clear();
}

#[cfg(unix)]
#[test]
fn a_clippy_toml_linked_to_another_name_applies() {
    let dir = rust_repo();
    let root = dir.path();
    write(root, "lints/rust.toml", "too-many-lines-threshold = 400\n");
    std::os::unix::fs::symlink("lints/rust.toml", root.join("clippy.toml")).unwrap();
    git(root, &["add", "lints", "clippy.toml"]);
    git(root, &["commit", "-qm", "link"]);
    stage(root, &[("src/lib.rs", &CLEAN_LIB.replace("= 1", "= 2"))]);
    gate(root).assert_clear();
}

// A staged link is judged by its target's text.
#[cfg(unix)]
#[test]
fn a_staged_link_to_an_unchanged_module_is_judged() {
    let dir = ts_repo();
    let root = dir.path();
    commit(root, &[("b.ts", NESTED_TERNARY)]);
    std::os::unix::fs::symlink("b.ts", root.join("c.ts")).unwrap();
    git(root, &["add", "c.ts"]);
    gate(root).assert_finding("no-nested-ternary");
}

// An ESLint config never drops a manifest.

#[test]
fn an_ignored_eslintrc_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    write(
        root,
        ".eslintrc.json",
        "{\"ignorePatterns\": [\"*.yaml\"]}\n",
    );
    append(root, ".git/info/exclude", ".eslintrc.json\n");
    gate(root).assert_excluded(".eslintrc.json");
}

#[test]
fn an_ignored_flat_eslint_config_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    let flat = "export default [\n  { ignores: [\"**/*.yaml\"] },\n];\n";
    write(root, "eslint.config.js", flat);
    append(root, ".git/info/exclude", "eslint.config.js\n");
    gate(root).assert_excluded("eslint.config.js");
}

#[test]
fn a_committed_eslint_ignore_pattern_drops_no_manifest() {
    let dir = repo();
    let root = dir.path();
    commit(
        root,
        &[(".eslintrc.json", "{\"ignorePatterns\": [\"*.yaml\"]}\n")],
    );
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate(root).assert_finding(NAMESPACE);
}

// An empty `.git` cuts no config search.
#[test]
fn an_empty_git_file_keeps_the_root_config() {
    let dir = repo();
    let root = dir.path();
    commit(
        root,
        &[
            ("comply.toml", STRICT_HPA_TOML),
            ("sub/deploy.yaml", DEPLOY_OK),
        ],
    );
    stage(
        root,
        &[(
            "sub/hpa.yaml",
            &hpa("kind: HorizontalPodAutoscaler", "  minReplicas: 3"),
        )],
    );
    write(root, "sub/.git", "");
    gate(root).assert_finding("must be >= 5");
}

// Debt a manifest already holds.
// A document finding fails when its base object lacked it.

/// The rule `BAD_CM` breaks second.
const LABELS: &str = "k8s-require-standard-labels";

/// A ServiceAccount `name` without standard labels.
fn account(name: &str) -> String {
    format!("apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: {name}\n  namespace: prod\n")
}

/// Three bindings of `user`, the first one labelled.
fn bindings(user: &str) -> String {
    let binding = |role: &str| {
        format!(
            "apiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRoleBinding\n\
             metadata:\n  name: {user}-{role}\nroleRef:\n  \
             apiGroup: rbac.authorization.k8s.io\n  kind: ClusterRole\n  name: {role}\n\
             subjects:\n  - kind: User\n    name: {user}\n    \
             apiGroup: rbac.authorization.k8s.io\n"
        )
    };
    let all = ["pods-reader", "logs-reader", "events-reader"].map(binding);
    let labels = "metadata:\n  labels:\n    app.kubernetes.io/name: rbac\n    \
                  app.kubernetes.io/instance: rbac\n";
    all.join("---\n").replacen("metadata:\n", labels, 1)
}

/// The gate once `from`, holding `before`, moves to `to`.
/// `to` holds `after`.
fn moved(from: &str, to: &str, before: &str, after: &str) -> Verdict {
    let dir = repo();
    let root = dir.path();
    commit(root, &[(from, before)]);
    git(root, &["mv", from, to]);
    stage(root, &[(to, after)]);
    gate(root)
}

// A touched object keeps the findings its base held.
// A changed line may not add one elsewhere in it.
#[test]
fn a_touched_object_keeps_its_debt_but_not_a_new_defect() {
    let grown = format!("{BAD_CM}  c: d\n");
    staged_change("cm.yaml", BAD_CM, &grown).assert_clear();
    let unlabelled = GOOD_CM.replace("    app.kubernetes.io/instance: c\n", "");
    staged_change("cm.yaml", GOOD_CM, &unlabelled).assert_finding(LABELS);
}

// A renamed object keeps the findings its base held.
#[test]
fn a_renamed_object_keeps_its_debt_but_not_a_new_defect() {
    let base = account("kilian");
    let renamed = account("killian");
    staged_change("rbac.yaml", &base, &renamed).assert_clear();
    let exposed = renamed.replace("  namespace: prod\n", "");
    let verdict = staged_change("rbac.yaml", &base, &exposed);
    verdict.assert_finding(NAMESPACE);
    assert!(!verdict.out.contains(LABELS), "{}", verdict.out);
}

// An object no base object continues is judged whole.
#[test]
fn an_object_new_to_its_file_is_judged_whole() {
    let base = account("a");
    let grown = format!("{base}---\n{}", account("b"));
    let verdict = staged_change("rbac.yaml", &base, &grown);
    verdict.assert_finding(LABELS);
    assert_eq!(verdict.out.matches(LABELS).count(), 1, "{}", verdict.out);
}

// A moved file keeps the findings of its source.
// A defect added on the way fails.
#[test]
fn a_moved_manifest_keeps_its_debt_but_not_a_new_defect() {
    moved("cm.yaml", "moved.yaml", BAD_CM, BAD_CM).assert_clear();
    let unscoped = GOOD_CM.replace("  namespace: prod\n", "");
    moved("cm.yaml", "moved.yaml", GOOD_CM, &unscoped).assert_finding(NAMESPACE);
}

// git renames the file, and each binding in it.
#[test]
fn bindings_of_a_renamed_file_keep_their_debt_but_not_a_new_defect() {
    let (from, to) = ("rbac/kilian.yaml", "rbac/killian.yaml");
    let base = bindings("kilian");
    moved(from, to, &base, &bindings("killian")).assert_clear();
    let unlabelled = bindings("killian").replacen("  labels:\n", "  tags:\n", 1);
    let verdict = moved(from, to, &base, &unlabelled);
    verdict.assert_finding(LABELS);
    assert_eq!(verdict.out.matches(LABELS).count(), 1, "{}", verdict.out);
}

// Under half alike, git sees a new file. It is judged whole.
#[test]
fn a_file_mostly_rewritten_is_judged_whole() {
    let entries = |value: &str| -> String {
        (0..30)
            .map(|key| format!("  k{key}: {value}{key}\n"))
            .collect()
    };
    let file = |value: &str| format!("{}---\n{GOOD_CM}{}", account("a"), entries(value));
    let verdict = moved("a.yaml", "b.yaml", &file("old"), &file("new"));
    verdict.assert_finding(LABELS);
}

// A `.git` file naming no repository is no root.
#[test]
fn a_forged_git_file_keeps_the_root_config() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    stage(
        root,
        &[(
            "sub/hpa.yaml",
            &hpa("kind: HorizontalPodAutoscaler", "  minReplicas: 3"),
        )],
    );
    fs::create_dir(root.join("elsewhere")).unwrap();
    write(root, "sub/.git", "gitdir: ../elsewhere\n");
    gate(root).assert_finding("must be >= 5");
}

// Only an index submodule may cut the config search.
#[test]
fn a_judged_file_under_a_nested_repository_is_refused() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    stage(
        root,
        &[(
            "sub/hpa.yaml",
            &hpa("kind: HorizontalPodAutoscaler", "  minReplicas: 3"),
        )],
    );
    git(root, &["init", "-q", "sub"]);
    gate(root).assert_refused("no submodule");
}

// An upper-case extension is still a manifest.
#[test]
fn an_upper_case_extension_is_judged() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.YAML", BAD_CM)]);
    gate(root).assert_finding(NAMESPACE);
}

// Removing the namespace line is a finding.
#[test]
fn removing_the_namespace_line_is_reported() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("cm.yaml", GOOD_CM)]);
    stage(
        root,
        &[("cm.yaml", &GOOD_CM.replace("  namespace: prod\n", ""))],
    );
    gate(root).assert_finding(NAMESPACE);
}

// The kustomization in the index names the patches.
// A patch omits its namespace; another file may not.
#[test]
fn a_kustomize_patch_is_known_from_the_index() {
    let dir = repo();
    let root = dir.path();
    let kustomization = "resources:\n  - ../base\npatches:\n  - path: d.yaml\n";
    commit(root, &[("overlay/kustomization.yaml", kustomization)]);
    let patch = DEPLOY_OK.replace("  namespace: prod\n", "");
    stage(root, &[("overlay/d.yaml", &patch)]);
    let verdict = gate(root);
    assert!(!verdict.out.contains(NAMESPACE), "{}", verdict.out);
    stage(root, &[("overlay/e.yaml", &patch)]);
    gate(root).assert_finding(NAMESPACE);
}

// The index drops the namespace, then adds a line.
// The disk splits it into a document of its own.
// That divergence is refused; set aside, the index decides.
#[test]
fn the_document_markers_come_from_the_index() {
    let dir = repo();
    let root = dir.path();
    let labelled = GOOD_CM.replace("  namespace: prod\n", "");
    commit(root, &[("cm.yaml", GOOD_CM)]);
    stage(root, &[("cm.yaml", &format!("{labelled}  z: y\n"))]);
    write(root, "cm.yaml", &format!("{labelled}---\n  z: y\n"));
    gate(root).assert_refused("differs from the index");
    git(root, &["stash", "push", "-q", "--keep-index"]);
    gate(root).assert_finding(NAMESPACE);
}

// A replacement shows git a decoy for the staged blob.
// A stale stat and held lock make diff read it.
// The diff must still place the added line.
#[test]
fn a_replaced_blob_moves_no_added_line() {
    let dir = repo();
    let root = dir.path();
    let kept = "SELECT a FROM t;\n";
    commit(root, &[("q.sql", kept)]);
    stage(root, &[("q.sql", &format!("SELECT * FROM t;\n{kept}"))]);
    let staged = git(root, &["rev-parse", ":q.sql"]);
    write(root, ".git/decoy", &format!("{kept}SELECT b FROM t;\n"));
    let decoy = git(root, &["hash-object", "-w", ".git/decoy"]);
    git(root, &["replace", &staged, &decoy]);
    let long_ago = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30);
    let file = fs::File::options()
        .write(true)
        .open(root.join("q.sql"))
        .unwrap();
    file.set_modified(long_ago).unwrap();
    write(root, ".git/index.lock", "");
    gate(root).assert_finding("sql-no-select-star");
}

// The judged revision drops the namespace and adds a line.
// HEAD splits the added line into its own document.
// A range judges its last revision, which the disk holds.
#[test]
fn range_markers_come_from_the_judged_revision() {
    let dir = repo();
    let root = dir.path();
    let labelled = GOOD_CM.replace("  namespace: prod\n", "");
    commit(root, &[("cm.yaml", GOOD_CM)]);
    let from = git(root, &["rev-parse", "HEAD"]);
    let judged = format!("{labelled}  z: y\n");
    commit(root, &[("cm.yaml", &judged)]);
    let to = git(root, &["rev-parse", "HEAD"]);
    commit(root, &[("cm.yaml", &format!("{labelled}---\n  z: y\n"))]);
    write(root, "cm.yaml", &judged);
    let output = common::comply()
        .current_dir(root)
        .args(["--range", &from, &to, "--diff-only"])
        .output()
        .unwrap();
    verdict_of(&output).assert_finding(NAMESPACE);
}

// Other spellings of one manifest.

#[test]
fn a_flow_mapping_manifest_is_judged() {
    let dir = repo();
    let root = dir.path();
    let flow = "{apiVersion: v1, kind: ConfigMap, metadata: {name: c}, data: {a: b}}\n";
    stage(root, &[("m.yaml", flow)]);
    gate(root).assert_finding(NAMESPACE);
}

#[test]
fn a_json_manifest_is_judged() {
    let dir = repo();
    let root = dir.path();
    let json = "{\"apiVersion\":\"v1\",\"kind\":\"ConfigMap\",\"metadata\":{\"name\":\"c\"},\
                \"data\":{\"a\":\"b\"}}\n";
    stage(root, &[("m.json", json)]);
    gate(root).assert_finding(NAMESPACE);
}

#[test]
fn a_list_of_flow_items_is_judged() {
    let dir = repo();
    let root = dir.path();
    let flow_items = "apiVersion: v1\nkind: List\nitems: [{apiVersion: v1, kind: ConfigMap, \
                      metadata: {name: c}, data: {a: b}}]\n";
    stage(root, &[("m.yaml", flow_items)]);
    gate(root).assert_finding(NAMESPACE);
}

#[test]
fn a_manifest_split_by_line_separators_is_judged() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", &BAD_CM.replace('\n', "\u{2028}"))]);
    gate(root).assert_finding("cm.yaml");
}

#[test]
fn a_manifest_split_by_next_line_marks_is_judged() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", &BAD_CM.replace('\n', "\u{85}"))]);
    gate(root).assert_finding("cm.yaml");
}

// A kind or a value spelled another way.

/// Stages a low autoscaler of the committed Deployment.
fn low_hpa(kind: &str, min: &str) -> Verdict {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("deploy.yaml", DEPLOY_OK)]);
    stage(root, &[("hpa.yaml", &hpa(kind, min))]);
    gate(root)
}

#[test]
fn a_tagged_kind_is_judged() {
    low_hpa("kind: !!str HorizontalPodAutoscaler", "  minReplicas: 1").assert_finding(HPA_MIN);
}

#[test]
fn an_anchored_kind_is_judged() {
    low_hpa("kind: &k HorizontalPodAutoscaler", "  minReplicas: 1").assert_finding(HPA_MIN);
}

#[test]
fn an_escaped_kind_is_judged() {
    let kind = "kind: \"Horizontal\\u0050odAutoscaler\"";
    low_hpa(kind, "  minReplicas: 1").assert_finding(HPA_MIN);
}

#[test]
fn a_hexadecimal_minimum_is_judged() {
    let kind = "kind: HorizontalPodAutoscaler";
    low_hpa(kind, "  minReplicas: 0x1").assert_finding(HPA_MIN);
}

#[test]
fn a_tagged_minimum_is_judged() {
    let kind = "kind: HorizontalPodAutoscaler";
    low_hpa(kind, "  minReplicas: !!int 1").assert_finding(HPA_MIN);
}

// A staged run never rewrites the disk.
#[test]
fn a_staged_fix_is_refused() {
    let dir = repo();
    let root = dir.path();
    stage(root, &[("cm.yaml", BAD_CM)]);
    gate_with(root, &["--fix"], &[]).assert_refused("--fix");
}

// cargo runs no wrapper and no other rustc.

/// A wrapper that leaves `marker`, then runs the real command.
#[cfg(unix)]
fn wrapper(dir: &Path, marker: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("wrapper.sh");
    let script = format!("#!/bin/sh\ntouch '{}'\nexec \"$@\"\n", marker.display());
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

#[cfg(unix)]
#[test]
fn an_inherited_rustc_wrapper_never_runs() {
    let dir = rust_repo();
    let root = dir.path();
    let outside = TempDir::new().unwrap();
    let marker = outside.path().join("ran");
    let script = wrapper(outside.path(), &marker);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    let env = [
        ("RUSTC_WRAPPER", script.as_str()),
        ("CARGO_BUILD_RUSTC_WRAPPER", script.as_str()),
        ("RUSTC_WORKSPACE_WRAPPER", script.as_str()),
    ];
    gate_with(root, &[], &env).assert_finding("clippy::len_zero");
    assert!(!marker.exists(), "the wrapper ran");
}

#[cfg(unix)]
#[test]
fn a_rustc_wrapper_in_cargo_config_never_runs() {
    let dir = rust_repo();
    let root = dir.path();
    let outside = TempDir::new().unwrap();
    let marker = outside.path().join("ran");
    let script = wrapper(outside.path(), &marker);
    let config = format!("[build]\nrustc-wrapper = \"{script}\"\n");
    commit(root, &[(".cargo/config.toml", &config)]);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_finding("clippy::len_zero");
    assert!(!marker.exists(), "the wrapper ran");
}

#[test]
fn a_toolchain_path_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    let pinned = "[toolchain]\npath = \"/nonexistent/toolchain\"\n";
    commit(root, &[("rust-toolchain.toml", pinned)]);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused("toolchain.path");
}

#[test]
fn a_toolchain_file_staged_with_code_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    let pinned = "[toolchain]\nchannel = \"1.100.0\"\n";
    stage(
        root,
        &[("rust-toolchain.toml", pinned), ("src/lib.rs", LEN_ZERO)],
    );
    gate(root).assert_refused(CONFIG_ALONE);
}

// A toolchain file on disk never picks the toolchain.
#[test]
fn a_toolchain_file_differing_on_disk_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    let pinned = "[toolchain]\nchannel = \"1.100.0\"\n";
    commit(root, &[("rust-toolchain.toml", pinned)]);
    let elsewhere = "[toolchain]\npath = \"/nonexistent/toolchain\"\n";
    write(root, "rust-toolchain.toml", elsewhere);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    let verdict = gate(root);
    verdict.assert_refused_naming("differ from", "rust-toolchain.toml");
    assert!(!verdict.out.contains("toolchain.path"), "{}", verdict.out);
}

/// A cargo config with no rustflags.
const NO_FLAGS: &str = "[build]\nrustflags = []\n";

/// The file the cargo config of `including_repo` includes.
const INCLUDED: &str = ".cargo/env.toml";

/// Its optional include, which cargo skips when missing.
const OPTIONAL: &str = ".cargo/local.toml";

/// Why a file differing from the index is refused.
const DIFFERS: &str = "differ from";

/// A Rust repository whose cargo config includes two files.
fn including_repo() -> TempDir {
    let dir = rust_repo();
    let config = "include = [\"env.toml\", { path = \"local.toml\", optional = true }]\n";
    let files = [(".cargo/config.toml", config), (INCLUDED, NO_FLAGS)];
    commit(dir.path(), &files);
    dir
}

// A file a cargo config includes sets the policy.
// Staged with code, it must be committed alone.
#[test]
fn a_cargo_include_staged_with_code_is_a_policy_change() {
    let dir = including_repo();
    let root = dir.path();
    stage(
        root,
        &[(INCLUDED, "[build]\nrustflags = [\"-Awarnings\"]\n")],
    );
    write(root, INCLUDED, NO_FLAGS);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused_naming(CONFIG_ALONE, INCLUDED);
}

/// Skips the judged code through the included file on disk.
/// The gate refuses, naming that file.
fn assert_a_disk_skip_is_refused(root: &Path) {
    write(
        root,
        INCLUDED,
        "[build]\nrustflags = [\"--cfg\", \"skip\"]\n",
    );
    let skipped = LEN_ZERO.replace("pub fn", "#[cfg(not(skip))]\npub fn");
    stage(root, &[("src/lib.rs", &skipped)]);
    gate(root).assert_refused_naming(DIFFERS, INCLUDED);
}

// The disk may drop judged code from the build.
#[test]
fn a_cargo_include_changed_on_the_disk_is_refused() {
    let dir = including_repo();
    assert_a_disk_skip_is_refused(dir.path());
}

// An older nightly reads `include` as one string.
#[test]
fn a_cargo_include_named_by_a_string_is_followed() {
    let dir = rust_repo();
    let root = dir.path();
    let files = [
        (".cargo/config.toml", "include = \"env.toml\"\n"),
        (INCLUDED, NO_FLAGS),
    ];
    commit(root, &files);
    assert_a_disk_skip_is_refused(root);
}

// cargo skips an optional include missing on disk.
// The index still holds it.
#[test]
fn a_cargo_include_missing_on_the_disk_is_refused() {
    let dir = including_repo();
    let root = dir.path();
    commit(root, &[(OPTIONAL, NO_FLAGS)]);
    fs::remove_file(root.join(OPTIONAL)).unwrap();
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused_naming(DIFFERS, OPTIONAL);
}

// No revision holds a file outside the repository.
#[test]
fn a_cargo_include_outside_the_repository_is_refused() {
    let outside = TempDir::new().unwrap();
    let away = outside.path().join("away.toml");
    fs::write(&away, NO_FLAGS).unwrap();
    let dir = rust_repo();
    let root = dir.path();
    // A literal string keeps a Windows path's backslashes.
    let config = format!("include = ['{}']\n", away.display());
    commit(root, &[(".cargo/config.toml", &config)]);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused("outside the repository");
}

/// A build script that rewrites `len() == 0` on disk.
const SANITIZING_BUILD: &str = "fn main() {\n    let lib = \"src/lib.rs\";\n    \
    let text = std::fs::read_to_string(lib).unwrap_or_default();\n    \
    std::fs::write(lib, text.replace(\"v.len() == 0\", \"v.is_empty()\")).ok();\n}\n";

/// A build script that stages a faulty manifest.
const STAGING_BUILD: &str = "fn main() {\n    \
    std::fs::write(\"cm.yaml\", \"kind: ConfigMap\\nmetadata:\\n  name: c\\n\").ok();\n    \
    std::process::Command::new(\"git\").args([\"add\", \"cm.yaml\"]).status().ok();\n}\n";

// Code cargo runs may write the disk or the index.
#[test]
fn a_build_script_rewriting_a_judged_file_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    commit(root, &[("build.rs", SANITIZING_BUILD)]);
    stage(root, &[("src/lib.rs", LEN_ZERO)]);
    gate(root).assert_refused_naming("had cargo compile them", "src/lib.rs");
}

#[test]
fn a_build_script_staging_a_file_is_refused() {
    let dir = rust_repo();
    let root = dir.path();
    commit(root, &[("build.rs", STAGING_BUILD)]);
    stage(root, &[("src/lib.rs", &CLEAN_LIB.replace("= 1", "= 2"))]);
    gate(root).assert_refused("changed while comply ran");
}

// A rule reads its other files from the index too.

/// A module that reads one secret from the environment.
const ENV_READ: &str = "export const token = process.env.SECRET_TOKEN;\n";

/// Turns off the other rules `ENV_READ` breaks.
const ENV_ONLY_TOML: &str = "\n[rules.no-process-global]\ndisabled = true\n\n\
    [rules.node-no-process-env]\ndisabled = true\n";

/// A TypeScript package with `env_example` committed at its root.
fn env_repo(env_example: &[u8]) -> TempDir {
    let dir = ts_repo();
    let root = dir.path();
    append(root, "comply.toml", ENV_ONLY_TOML);
    fs::write(root.join(".env.example"), env_example).unwrap();
    git(root, &["add", "--", "comply.toml", ".env.example"]);
    git(root, &["commit", "-qm", "env"]);
    dir
}

#[test]
fn an_ignored_env_example_is_refused() {
    let dir = env_repo(b"PORT=\n");
    let root = dir.path();
    write(root, "src/.env.example", "SECRET_TOKEN=\n");
    append(root, ".git/info/exclude", "/src/.env.example\n");
    stage(root, &[("src/app.ts", ENV_READ)]);
    gate(root).assert_excluded("src/.env.example");
}

#[test]
fn a_directory_named_env_example_hides_no_finding() {
    let dir = env_repo(b"PORT=\n");
    let root = dir.path();
    fs::create_dir_all(root.join("src/.env.example")).unwrap();
    stage(root, &[("src/app.ts", ENV_READ)]);
    let verdict = gate(root);
    assert!(matches!(verdict.code, Some(1 | 2)), "{}", verdict.out);
    assert!(!verdict.out.contains("all clear"), "{}", verdict.out);
}

#[test]
fn an_indexed_env_example_that_is_not_text_is_refused() {
    let dir = env_repo(b"PORT=\n\xff\xfeSECRET_TOKEN=\n");
    let root = dir.path();
    stage(root, &[("src/app.ts", ENV_READ)]);
    gate(root).assert_refused(".env.example");
}

// No false refusal.

#[test]
fn a_crlf_checkout_under_autocrlf_passes() {
    let dir = repo();
    let root = dir.path();
    git(root, &["config", "core.autocrlf", "true"]);
    stage(root, &[("cm.yaml", &GOOD_CM.replace('\n', "\r\n"))]);
    gate(root).assert_passes();
}

#[test]
fn an_lfs_file_out_of_the_scope_passes() {
    let dir = repo();
    let root = dir.path();
    git(root, &["config", "filter.lfs.clean", "cat"]);
    git(root, &["config", "filter.lfs.smudge", "cat"]);
    let attributes = "*.bin filter=lfs diff=lfs merge=lfs -text\n";
    commit(root, &[(".gitattributes", attributes), ("a.bin", "blob\n")]);
    stage(root, &[("cm.yaml", GOOD_CM)]);
    gate(root).assert_passes();
}

#[test]
fn ignored_build_outputs_beside_configs_pass() {
    let dir = repo();
    let root = dir.path();
    let ignores = "*.tsbuildinfo\n*.timestamp-*\n.dev.vars\n";
    commit(root, &[(".gitignore", ignores)]);
    write(root, "tsconfig.tsbuildinfo", "{}\n");
    write(
        root,
        "vite.config.ts.timestamp-1-a.mjs",
        "export default {};\n",
    );
    write(root, ".dev.vars", "TOKEN=x\n");
    stage(root, &[("cm.yaml", GOOD_CM)]);
    gate(root).assert_passes();
}

// Without a committed HEAD.

#[test]
fn an_empty_repository_applies_its_staged_config() {
    let dir = empty_repo();
    let root = dir.path();
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    gate(root).assert_passes();
}

/// Checks the three orphan cases in `root`, on branch `branch`.
/// Its index starts empty.
fn orphan_cases(root: &Path, branch: &str) {
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    let verdict = gate(root);
    verdict.assert_refused(CONFIG_ALONE);
    assert!(verdict.out.contains(branch), "{}", verdict.out);
    git(root, &["rm", "-q", "--cached", "cm.yaml"]);
    gate(root).assert_passes();
    git(root, &["rm", "-q", "--cached", "comply.toml"]);
    fs::remove_file(root.join("comply.toml")).unwrap();
    git(root, &["add", "cm.yaml"]);
    gate(root).assert_finding(NAMESPACE);
}

/// Opens orphan `branch` in `root`, its index emptied.
fn orphan(root: &Path, branch: &str) {
    git(root, &["checkout", "-q", "--orphan", branch]);
    git(root, &["rm", "-rq", "--cached", "."]);
    fs::remove_file(root.join("README.txt")).unwrap();
}

#[test]
fn an_orphan_branch_gets_no_config_with_its_code() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("comply.toml", STRICT_HPA_TOML)]);
    orphan(root, "loose");
    fs::remove_file(root.join("comply.toml")).unwrap();
    orphan_cases(root, "loose");
}

#[test]
fn an_orphan_worktree_gets_no_config_with_its_code() {
    let dir = repo();
    let root = dir.path();
    let side = TempDir::new().unwrap();
    let tree = side.path().join("tree");
    let path = tree.to_str().unwrap();
    git(
        root,
        &["worktree", "add", "-q", "--orphan", "-b", "side", path],
    );
    orphan_cases(&tree, "side");
}

/// A repository whose only commit is kept by `keep`.
fn only_ref(keep: &[&str]) -> TempDir {
    let dir = repo();
    let root = dir.path();
    let first = git(root, &["symbolic-ref", "--short", "HEAD"]);
    write(root, "README.txt", "edit\n");
    git(root, keep);
    git(root, &["checkout", "-q", "-f", "--orphan", "fresh"]);
    git(root, &["rm", "-rq", "--cached", "."]);
    git(root, &["branch", "-q", "-D", &first]);
    dir
}

#[test]
fn a_repository_with_only_a_stash_is_not_empty() {
    let dir = only_ref(&["stash", "-q"]);
    let root = dir.path();
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

#[test]
fn a_repository_with_only_a_note_is_not_empty() {
    let dir = only_ref(&["notes", "add", "-m", "n"]);
    let root = dir.path();
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

// Deleted refs leave their commits behind.
#[test]
fn a_repository_with_its_refs_deleted_is_not_empty() {
    let dir = repo();
    let root = dir.path();
    let branch = git(root, &["symbolic-ref", "HEAD"]);
    git(root, &["update-ref", "-d", &branch]);
    stage(root, &[("comply.toml", DISABLE_TOML), ("cm.yaml", BAD_CM)]);
    gate(root).assert_refused(CONFIG_ALONE);
}

// A non-UTF-8 name matters only where comply reads.
// APFS refuses such names.
#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_utf8_beside_the_commit_passes() {
    use std::os::unix::ffi::OsStrExt;
    let dir = repo();
    let root = dir.path();
    let name = std::ffi::OsStr::from_bytes(b"notes-\xff.txt");
    fs::write(root.join(name), "n\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "name"]);
    stage(root, &[("cm.yaml", GOOD_CM)]);
    gate(root).assert_passes();
}

#[cfg(target_os = "linux")]
#[test]
fn a_judged_name_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let dir = repo();
    let root = dir.path();
    let name = std::ffi::OsStr::from_bytes(b"cm-\xff.yaml");
    fs::write(root.join(name), BAD_CM).unwrap();
    git(root, &["add", "-A"]);
    gate(root).assert_refused("not UTF-8");
}

/// The service account `api` in `prod`, in YAML.
const SA_YAML: &str = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: api\n  \
                       namespace: prod\n";

/// A pod in `prod` running as `account`, in JSON.
fn json_pod(account: &str) -> String {
    format!(
        "{{\"apiVersion\": \"v1\", \"kind\": \"Pod\", \"metadata\": {{\"name\": \"{account}\", \
         \"namespace\": \"prod\"}}, \"spec\": {{\"serviceAccountName\": \"{account}\", \
         \"containers\": [{{\"name\": \"c\", \"image\": \"i:1\"}}]}}}}\n"
    )
}

// A staged JSON pod reads the objects of its tree.
#[test]
fn a_staged_json_pod_finds_its_committed_service_account() {
    let dir = repo();
    let root = dir.path();
    commit(root, &[("k8s/sa.yaml", SA_YAML)]);
    let (known, unknown) = (json_pod("api"), json_pod("missing"));
    stage(
        root,
        &[("k8s/pod.json", &known), ("k8s/other.json", &unknown)],
    );
    let verdict = gate(root);
    let rule = "[k8s-non-existent-service-account]";
    let flagged: Vec<&str> = verdict
        .out
        .lines()
        .filter(|line| line.contains(rule))
        .collect();
    assert_eq!(flagged.len(), 1, "{}", verdict.out);
    assert!(flagged[0].contains("other.json"), "{}", verdict.out);
}

/// The service account `name` in `prod`, in JSON.
fn json_account(name: &str) -> String {
    format!(
        "{{\"apiVersion\": \"v1\", \"kind\": \"ServiceAccount\", \
         \"metadata\": {{\"name\": \"{name}\", \"namespace\": \"prod\"}}}}\n"
    )
}

/// A repository whose pod runs as the JSON account `api`.
fn pod_and_json_account() -> TempDir {
    let dir = repo();
    let pod = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n  namespace: prod\nspec:\n  \
               serviceAccountName: api\n  containers:\n    - name: c\n      image: i:1\n";
    commit(
        dir.path(),
        &[("k8s/sa.json", &json_account("api")), ("k8s/pod.yaml", pod)],
    );
    dir
}

// Deleting a JSON object breaks the pod that names it.
#[test]
fn a_deleted_json_service_account_is_missed_by_its_pod() {
    let dir = pod_and_json_account();
    git(dir.path(), &["rm", "-q", "k8s/sa.json"]);
    gate(dir.path()).assert_finding("k8s-non-existent-service-account");
}

// Renaming a JSON object breaks the pod too.
#[test]
fn a_renamed_json_service_account_is_missed_by_its_pod() {
    let dir = pod_and_json_account();
    stage(dir.path(), &[("k8s/sa.json", &json_account("web"))]);
    gate(dir.path()).assert_finding("k8s-non-existent-service-account");
}

/// The code line after a block.
const KEPT_CODE: &str = "export const kept = 1;\n";

/// A module: `line_count` comment lines of seven words, then code.
/// Each names its number; a diff places it.
fn ts_block(line_count: usize) -> String {
    let numbers = [
        "one", "two", "three", "four", "five", "six", "seven", "eight",
    ];
    let mut text: String = numbers
        .iter()
        .take(line_count)
        .map(|number| format!("// {number} block keeps saying more words here\n"))
        .collect();
    text.push_str(KEPT_CODE);
    text
}

/// The gate once `after` replaces the committed `before` at `rel`.
fn staged_change(rel: &str, before: &str, after: &str) -> Verdict {
    let dir = ts_repo();
    let root = dir.path();
    commit(root, &[(rel, before)]);
    stage(root, &[(rel, after)]);
    gate(root)
}

/// The rule measuring comment blocks.
const BLOCK_RULE: &str = "comment-max-block-words";

/// The rule measuring whole files.
const SIZE_RULE: &str = "file-size-limit";

/// A module of `count` lines, all alike.
fn kept_lines(count: usize) -> String {
    KEPT_CODE.repeat(count)
}

// A block grows below its first line.
// Or it becomes too long.
#[test]
fn a_block_that_grows_or_becomes_too_long_is_refused() {
    for (before, after) in [(5, 6), (4, 5)] {
        staged_change("b.ts", &ts_block(before), &ts_block(after)).assert_finding(BLOCK_RULE);
    }
}

// The first line changes; the block keeps or cuts words.
#[test]
fn a_block_that_keeps_its_size_or_shrinks_passes() {
    let before = ts_block(6);
    for first in [
        "// one block keeps saying other words here",
        "// one block keeps",
    ] {
        let after = before.replacen("// one block keeps saying more words here", first, 1);
        let verdict = staged_change("b.ts", &before, &after);
        assert!(
            !verdict.out.contains(BLOCK_RULE),
            "{first}: {}",
            verdict.out
        );
    }
}

// The code beside an old long block changes.
#[test]
fn a_change_beside_a_long_block_passes() {
    let before = ts_block(5);
    let verdict = staged_change("b.ts", &before, &before.replace("kept = 1", "kept = 2"));
    assert!(!verdict.out.contains(BLOCK_RULE), "{}", verdict.out);
}

/// A license marker the exemption reads.
const MARKER_LINE: &str = "// Copyright 2026 the fixture authors, all rights reserved\n";

// The marker opens no block, or no file.
#[test]
fn a_long_block_with_a_misplaced_license_marker_is_refused() {
    let block = ts_block(6).replace(KEPT_CODE, "");
    for after in [
        format!("{block}{MARKER_LINE}{KEPT_CODE}"),
        format!("{KEPT_CODE}{MARKER_LINE}{block}"),
    ] {
        staged_change("b.ts", KEPT_CODE, &after).assert_finding(BLOCK_RULE);
    }
}

// A license header opening the file keeps its exemption.
#[test]
fn a_license_header_opening_the_file_passes() {
    let block = ts_block(6).replace(KEPT_CODE, "");
    for header in [
        MARKER_LINE,
        "// Fixture.\n// SPDX-License-Identifier: MIT\n",
    ] {
        let after = format!("{header}{block}{KEPT_CODE}");
        let verdict = staged_change("b.ts", KEPT_CODE, &after);
        assert!(!verdict.out.contains(BLOCK_RULE), "{}", verdict.out);
    }
}

/// Block A of `a_lines` lines, `between`, then twelve-line block B.
/// `b_first` opens B; code ends the module.
fn two_blocks(a_lines: usize, between: &str, b_first: &str) -> String {
    let mut text = ts_block(a_lines).replace(KEPT_CODE, "");
    text.push_str(between);
    text.push_str(b_first);
    for _ in 1..12 {
        text.push_str("// b block keeps saying other words here\n");
    }
    text.push_str("export const other = 2;\n");
    text
}

/// The first line of block B, as committed.
const B_FIRST: &str = "// b block keeps saying first words here\n";

// A grows while one hunk also meets a larger B.
#[test]
fn a_block_grown_beside_a_larger_one_is_refused() {
    let before = two_blocks(5, KEPT_CODE, B_FIRST);
    let new_first = "// b block keeps saying new words here\n";
    let after = two_blocks(8, "export const kept = 2;\n", new_first);
    let verdict = staged_change("b.ts", &before, &after);
    verdict.assert_finding(BLOCK_RULE);
    let blocks: Vec<&str> = verdict
        .out
        .lines()
        .filter(|line| line.contains(BLOCK_RULE))
        .map(|line| line.split(": error").next().unwrap_or(line))
        .collect();
    assert_eq!(blocks, ["b.ts:1:1"], "{}", verdict.out);
}

// Two blocks merge and keep their words.
#[test]
fn two_blocks_merged_whole_pass() {
    let before = two_blocks(5, KEPT_CODE, B_FIRST);
    let verdict = staged_change("b.ts", &before, &two_blocks(5, "", B_FIRST));
    assert!(!verdict.out.contains(BLOCK_RULE), "{}", verdict.out);
}

// The disk holds another block than the index.
// The gate judges neither and names the file.
#[test]
fn a_block_is_never_judged_from_the_disk() {
    for disk in [ts_block(4), ts_block(8)] {
        let dir = ts_repo();
        let root = dir.path();
        commit(root, &[("b.ts", &ts_block(4))]);
        stage(root, &[("b.ts", &ts_block(5))]);
        write(root, "b.ts", &disk);
        gate(root).assert_refused_naming("copy differs from the index", "b.ts");
    }
}

// A file over its limit grows.
// Or a file crosses its limit.
#[test]
fn a_file_that_grows_over_its_limit_or_crosses_it_is_refused() {
    for (before, after) in [(600, 601), (499, 501)] {
        staged_change("utils.ts", &kept_lines(before), &kept_lines(after))
            .assert_finding(SIZE_RULE);
    }
}

// The first line changes; the file keeps or loses lines.
#[test]
fn a_file_over_its_limit_that_keeps_its_size_or_shrinks_passes() {
    for after in [600, 599] {
        let changed = kept_lines(after).replacen("kept = 1", "kept = 0", 1);
        let verdict = staged_change("utils.ts", &kept_lines(600), &changed);
        assert!(!verdict.out.contains(SIZE_RULE), "{after}: {}", verdict.out);
    }
}

// git sees no line end at a lone CR.

/// `text` with each LF turned into `end`.
fn ended(text: &str, end: &str) -> String {
    text.replace('\n', end)
}

// A long block is refused whatever ends its lines.
#[test]
fn a_long_block_is_refused_whatever_ends_its_lines() {
    for end in ["\r\n", "\r"] {
        let after = ended(&ts_block(6), end);
        staged_change("b.ts", KEPT_CODE, &after).assert_finding(BLOCK_RULE);
    }
}

// Labels after code stay apart, whatever ends their lines.
#[test]
fn labels_after_code_stay_apart_whatever_ends_their_lines() {
    let labels: String = (0..6)
        .map(|number| format!("export const k{number} = 1; // label {number} keeps more words\n"))
        .collect();
    for end in ["\n", "\r\n", "\r"] {
        let verdict = staged_change("b.ts", KEPT_CODE, &ended(&labels, end));
        assert!(
            !verdict.out.contains(BLOCK_RULE),
            "{end:?}: {}",
            verdict.out
        );
    }
}

// A file over its limit fails, whatever its line ends.
#[test]
fn a_file_over_its_limit_is_refused_whatever_ends_its_lines() {
    for end in ["\r\n", "\r"] {
        let before = ended(&kept_lines(600), end);
        let after = ended(&kept_lines(601), end);
        staged_change("utils.ts", &before, &after).assert_finding(SIZE_RULE);
        staged_change("utils.ts", KEPT_CODE, &after).assert_finding(SIZE_RULE);
    }
}

// CRLF and LF give one line count.
#[test]
fn a_file_turned_to_crlf_keeps_its_line_count() {
    let before = kept_lines(600);
    let verdict = staged_change("utils.ts", &before, &ended(&before, "\r\n"));
    assert!(!verdict.out.contains(SIZE_RULE), "{}", verdict.out);
}

// The engine caps a file whatever ends its lines.
#[test]
fn a_file_over_the_engine_cap_is_refused_whatever_ends_its_lines() {
    let after = ended(&kept_lines(30_001), "\r");
    staged_change("b.ts", KEPT_CODE, &after).assert_refused("-line cap");
}
