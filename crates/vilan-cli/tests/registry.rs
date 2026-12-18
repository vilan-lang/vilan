//! The local package registry end to end (proposal `local-registry.md`): the
//! real `vilan` binary, a scratch registry, real `git` and real repositories
//! served from temp directories. Nothing here reaches the network, and nothing
//! here reads or writes the developer's own `~/.vilan/registry`: every run gets
//! a scratch HOME, and `VILAN_REGISTRY` points into the fixture.
//!
//! The registry's own rules (the version table, links, misses, refusals) are
//! pinned beside the code in `vilan_core::registry`; this file holds what only
//! the binary can show — that every command reads the same root, that a build
//! takes the resolved directory, what the commands print, and the adds from a
//! repository, which shell to `git`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

mod support;

/// A scratch world: a HOME, a registry root, repositories and projects.
struct Fixture {
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = support::scratch_root().join(format!(
            "vilan_registry_{tag}_{}_{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("create the scratch home");
        Fixture { root, home }
    }

    /// The registry root `VILAN_REGISTRY` names for [`Fixture::vilan`].
    fn registry(&self) -> PathBuf {
        self.root.join("registry")
    }

    /// Runs the built `vilan` with the scratch HOME and `VILAN_REGISTRY`
    /// pointing at [`Fixture::registry`].
    fn vilan(&self, args: &[&str]) -> Output {
        self.command(args)
            .env("VILAN_REGISTRY", self.registry())
            .output()
            .expect("run vilan")
    }

    /// The command with the scratch HOME and nothing else of the fixture's:
    /// no `VILAN_REGISTRY`, so the default root under HOME is the one in use.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vilan"));
        command
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env_remove("VILAN_REGISTRY")
            .env("VILAN_STD", std_dir())
            // A GitHub URL is rewritten to the fixture's repositories, through
            // git's own `insteadOf` — the user-configuration path a real add
            // takes — so the browser form runs offline.
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}/.insteadOf", file_url(&self.root.join("github"))),
            )
            .env("GIT_CONFIG_VALUE_0", "https://github.com/");
        command
    }

    /// A library tree at `<root>/<directory>`: `[library] name`, `version`
    /// (when given), and one function whose body is `marker`, so which copy a
    /// build compiled is visible in its output.
    fn library(&self, directory: &str, name: &str, version: Option<&str>, marker: &str) -> PathBuf {
        let path = self.root.join(directory);
        let version = version
            .map(|version| format!("version = \"{version}\"\n"))
            .unwrap_or_default();
        write(
            &path,
            "vilan.toml",
            &format!("[library]\nname = \"{name}\"\n{version}"),
        );
        write(
            &path,
            "src/lib.vl",
            &format!("export fun greeting(): str {{ \"{marker}\" }}\n"),
        );
        path
    }

    /// An application at `<root>/app` depending on `shapes` through
    /// `declaration`.
    fn application(&self, declaration: &str) -> PathBuf {
        let app = self.root.join("app");
        write(
            &app,
            "vilan.toml",
            &format!(
                "[package]\nname = \"app\"\n\n[package.dependencies]\nshapes = {declaration}\n"
            ),
        );
        write(
            &app,
            "src/main.vl",
            "import std::io::print;\nimport shapes::greeting;\n\nfun main() {\n\tprint(greeting())\n}\n",
        );
        app
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn std_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std")
}

fn write(dir: &Path, relative: &str, contents: &str) {
    let path = dir.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn combined(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

/// Asserts the command succeeded, showing everything it said if not.
fn succeeded(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed: {}",
        combined(output)
    );
}

/// Runs `git` in `directory` with an identity of its own, so the fixture never
/// depends on (or disturbs) the developer's git configuration.
fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=vilan test",
            "-c",
            "user.email=test@vilan.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(directory)
        .output()
        .expect("git must be installed to run the registry tests");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A `file://` URL for a local directory, in the spelling git wants here.
fn file_url(path: &Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

/// Makes `directory` a repository with everything in it committed, on `main`.
fn commit_all(directory: &Path, message: &str) -> String {
    if !directory.join(".git").exists() {
        git(directory, &["init", "--quiet", "."]);
    }
    git(directory, &["add", "-A"]);
    git(directory, &["commit", "--quiet", "-m", message]);
    git(directory, &["rev-parse", "HEAD"])
}

// ── S1: resolution through the binary ──

#[test]
fn a_build_takes_the_highest_matching_version_from_vilan_registry() {
    let fixture = Fixture::new("build");
    for (version, marker) in [("0.1.0", "zero"), ("0.1.3", "three"), ("0.2.0", "two-oh")] {
        let tree = fixture.library(&format!("trees/{version}"), "shapes", Some(version), marker);
        succeeded(
            &fixture.vilan(&["registry", "add", tree.to_str().unwrap()]),
            "registry add",
        );
    }
    let app = fixture.application("\"0.1\"");
    let output = fixture.vilan(&["build", "--stdout", app.to_str().unwrap()]);
    succeeded(&output, "build");
    assert!(stdout(&output).contains("three"), "{}", stdout(&output));
    // The ambiguity is said once, on stderr, so `--stdout` stays pure JS.
    let note = "dependency `shapes = \"0.1\"`: the registry has 0.1.0, 0.1.3; using 0.1.3";
    assert_eq!(
        stderr(&output).matches(note).count(),
        1,
        "{}",
        stderr(&output)
    );
    assert!(!stdout(&output).contains(note));
}

#[test]
fn without_vilan_registry_the_root_is_under_home() {
    let fixture = Fixture::new("home-root");
    let tree = fixture.library("trees/shapes", "shapes", Some("1.0.0"), "from home");
    let output = fixture
        .command(&["registry", "add", tree.to_str().unwrap()])
        .output()
        .unwrap();
    succeeded(&output, "registry add");
    assert!(
        fixture
            .home
            .join(".vilan/registry/shapes/1.0.0/vilan.toml")
            .is_file(),
        "{}",
        combined(&output)
    );
    assert!(!fixture.registry().exists(), "VILAN_REGISTRY was not set");
    let app = fixture.application("\"1\"");
    let output = fixture
        .command(&["check", app.to_str().unwrap()])
        .output()
        .unwrap();
    succeeded(&output, "check");
}

#[test]
fn a_miss_names_the_root_and_the_command() {
    let fixture = Fixture::new("miss");
    let tree = fixture.library("trees/shapes", "shapes", Some("0.2.0"), "x");
    succeeded(
        &fixture.vilan(&["registry", "add", tree.to_str().unwrap()]),
        "registry add",
    );
    let app = fixture.application("{ version = \"0.1\" }");
    let output = fixture.vilan(&["check", app.to_str().unwrap()]);
    assert!(!output.status.success());
    let expected = format!(
        "dependency `shapes = \"0.1\"`: no version 0.1.x of `shapes` in the registry at {} \
         (it has 0.2.0). Add one with `vilan registry add <directory or URL>`",
        fixture.registry().display()
    );
    assert!(stderr(&output).contains(&expected), "{}", stderr(&output));
}

#[test]
fn a_linked_directory_is_built_ahead_of_the_copies_and_follows_its_edits() {
    let fixture = Fixture::new("link");
    let copy = fixture.library("trees/shapes", "shapes", Some("0.1.9"), "the copy");
    succeeded(
        &fixture.vilan(&["registry", "add", copy.to_str().unwrap()]),
        "registry add",
    );
    let working = fixture.library("work/shapes", "shapes", Some("0.1.0"), "working copy");
    let output = fixture.vilan(&["registry", "link", working.to_str().unwrap()]);
    succeeded(&output, "registry link");
    assert!(
        stdout(&output).starts_with("linked `shapes` to "),
        "{}",
        stdout(&output)
    );
    let app = fixture.application("\"0.1\"");
    let output = fixture.vilan(&["build", "--stdout", app.to_str().unwrap()]);
    succeeded(&output, "build");
    assert!(
        stdout(&output).contains("working copy"),
        "{}",
        stdout(&output)
    );
    // An edit in the linked tree is in the next build: nothing was copied.
    write(
        &working,
        "src/lib.vl",
        "export fun greeting(): str { \"edited in place\" }\n",
    );
    let output = fixture.vilan(&["build", "--stdout", app.to_str().unwrap()]);
    assert!(
        stdout(&output).contains("edited in place"),
        "{}",
        combined(&output)
    );
    // Removing the link falls back to the copy.
    let output = fixture.vilan(&["registry", "link", "--remove", "shapes"]);
    succeeded(&output, "registry link --remove");
    let output = fixture.vilan(&["build", "--stdout", app.to_str().unwrap()]);
    assert!(
        stdout(&output).contains("the copy"),
        "{}",
        combined(&output)
    );
}

#[test]
fn list_and_remove_report_what_is_there() {
    let fixture = Fixture::new("list");
    let output = fixture.vilan(&["registry", "list"]);
    succeeded(&output, "registry list");
    assert_eq!(
        stdout(&output),
        format!(
            "the registry at {} is empty\n",
            fixture.registry().display()
        )
    );
    let tree = fixture.library("trees/shapes", "shapes", Some("0.1.0"), "x");
    let output = fixture.vilan(&["registry", "add", tree.to_str().unwrap()]);
    assert_eq!(
        stdout(&output),
        format!(
            "added `shapes` 0.1.0 to the registry at {}\n",
            fixture.registry().display()
        )
    );
    let output = fixture.vilan(&["registry", "add", tree.to_str().unwrap()]);
    assert!(
        stdout(&output).starts_with("refreshed `shapes` 0.1.0"),
        "{}",
        stdout(&output)
    );
    let output = fixture.vilan(&["registry", "list"]);
    let listed = stdout(&output);
    assert!(listed.contains("\nshapes\n  0.1.0  directory "), "{listed}");
    let output = fixture.vilan(&["registry", "remove", "shapes", "0.2.0"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("there is no `shapes` 0.2.0 in the registry"),
        "{}",
        stderr(&output)
    );
    let output = fixture.vilan(&["registry", "remove", "shapes"]);
    succeeded(&output, "registry remove");
    assert_eq!(
        stdout(&output),
        "removed `shapes` (0.1.0) from the registry\n"
    );
}

#[test]
fn add_refuses_a_library_with_no_version_and_leaves_nothing() {
    let fixture = Fixture::new("refuse");
    let tree = fixture.library("trees/shapes", "shapes", None, "x");
    let output = fixture.vilan(&["registry", "add", tree.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("is the library `shapes` but declares no `version`"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.registry().join("shapes").exists());
}

// ── S2: adds from a repository ──

/// A repository at `<root>/<relative>` holding the library `shapes` at
/// `0.1.0` under `packages/shapes`, with `marker` in its body; answers the
/// commit.
fn shapes_repository(fixture: &Fixture, relative: &str, marker: &str) -> (PathBuf, String) {
    let repository = fixture.root.join(relative);
    fixture.library(
        &format!("{relative}/packages/shapes"),
        "shapes",
        Some("0.1.0"),
        marker,
    );
    write(
        &repository,
        "README.md",
        "a repository with a library in it\n",
    );
    let commit = commit_all(&repository, "first");
    (repository, commit)
}

/// The recorded source of `shapes` 0.1.0.
fn record(fixture: &Fixture) -> String {
    std::fs::read_to_string(fixture.registry().join("shapes/0.1.0.source.toml")).unwrap_or_default()
}

#[test]
fn add_with_git_and_dir_copies_the_directory_at_the_default_branch() {
    let fixture = Fixture::new("git-dir");
    let (repository, commit) = shapes_repository(&fixture, "repos/mono", "from git");
    let url = file_url(&repository);
    let output = fixture.vilan(&["registry", "add", "--git", &url, "--dir", "packages/shapes"]);
    succeeded(&output, "registry add --git");
    assert!(
        stdout(&output).contains(&format!("from {url} at {commit}, `packages/shapes`")),
        "{}",
        stdout(&output)
    );
    assert!(stderr(&output).contains("fetching"), "{}", stderr(&output));
    let entry = fixture.registry().join("shapes/0.1.0");
    assert!(entry.join("src/lib.vl").is_file());
    assert!(!entry.join(".git").exists());
    assert!(
        !entry.join("README.md").exists(),
        "only the directory is copied"
    );
    let recorded = record(&fixture);
    assert!(
        recorded.contains("kind = \"git\"")
            && recorded.contains(&format!("rev = \"{commit}\""))
            && recorded.contains("dir = \"packages/shapes\""),
        "{recorded}"
    );
    // No staging checkout is left behind.
    let leftovers: Vec<String> = std::fs::read_dir(fixture.registry())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn add_with_a_tag_copies_at_the_tag() {
    let fixture = Fixture::new("git-tag");
    let (repository, tagged) = shapes_repository(&fixture, "repos/mono", "tagged");
    git(&repository, &["tag", "v0.1.0"]);
    fixture.library(
        "repos/mono/packages/shapes",
        "shapes",
        Some("0.1.0"),
        "after the tag",
    );
    commit_all(&repository, "second");
    let output = fixture.vilan(&[
        "registry",
        "add",
        "--git",
        &file_url(&repository),
        "--tag",
        "v0.1.0",
        "--dir",
        "packages/shapes",
    ]);
    succeeded(&output, "registry add --tag");
    assert!(record(&fixture).contains(&format!("rev = \"{tagged}\"")));
    let copied =
        std::fs::read_to_string(fixture.registry().join("shapes/0.1.0/src/lib.vl")).unwrap();
    assert!(copied.contains("tagged"), "{copied}");
}

#[test]
fn the_github_form_splits_a_ref_with_a_slash_on_the_longest_ref() {
    // `release` and `release/0.58` both exist (git keeps them apart only in a
    // repository that has never had both as branches at once, so `release`
    // is a TAG here): `tree/release/0.58/packages/shapes` must take the
    // branch `release/0.58` and the directory `packages/shapes`.
    let fixture = Fixture::new("github-tree");
    let (repository, _) = shapes_repository(&fixture, "github/someone/mono", "on main");
    git(&repository, &["tag", "release"]);
    git(&repository, &["checkout", "--quiet", "-b", "release/0.58"]);
    fixture.library(
        "github/someone/mono/packages/shapes",
        "shapes",
        Some("0.1.0"),
        "on the release branch",
    );
    let release = commit_all(&repository, "release");
    git(&repository, &["checkout", "--quiet", "main"]);
    let output = fixture.vilan(&[
        "registry",
        "add",
        "https://github.com/someone/mono/tree/release/0.58/packages/shapes",
    ]);
    succeeded(&output, "registry add <github tree URL>");
    let copied =
        std::fs::read_to_string(fixture.registry().join("shapes/0.1.0/src/lib.vl")).unwrap();
    assert!(copied.contains("on the release branch"), "{copied}");
    let recorded = record(&fixture);
    assert!(
        recorded.contains("git = \"https://github.com/someone/mono\"")
            && recorded.contains(&format!("rev = \"{release}\""))
            && recorded.contains("dir = \"packages/shapes\""),
        "{recorded}"
    );
}

#[test]
fn a_github_url_with_no_tree_is_the_root_at_the_default_branch() {
    let fixture = Fixture::new("github-root");
    let repository = fixture.library("github/someone/shapes", "shapes", Some("0.1.0"), "root");
    let commit = commit_all(&repository, "first");
    let output = fixture.vilan(&["registry", "add", "https://github.com/someone/shapes"]);
    succeeded(&output, "registry add <github URL>");
    let recorded = record(&fixture);
    assert!(
        recorded.contains(&format!("rev = \"{commit}\"")) && recorded.contains("dir = \"\""),
        "{recorded}"
    );
    // R8: the same repository spelled with `.git` is the same source, so a
    // second add refreshes rather than refusing.
    let output = fixture.vilan(&["registry", "add", "https://github.com/someone/shapes.git"]);
    succeeded(&output, "registry add <github URL>.git");
    assert!(
        stdout(&output).starts_with("refreshed `shapes` 0.1.0"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn the_git_suffix_is_optional_for_git_too() {
    let fixture = Fixture::new("git-suffix");
    let repository = fixture.library("repos/shapes.git", "shapes", Some("0.1.0"), "suffixed");
    commit_all(&repository, "first");
    let with_suffix = file_url(&repository);
    let without = with_suffix.trim_end_matches(".git").to_string();
    succeeded(
        &fixture.vilan(&["registry", "add", "--git", &with_suffix]),
        "registry add --git <url>.git",
    );
    let output = fixture.vilan(&["registry", "add", "--git", &without]);
    succeeded(&output, "registry add --git <url>");
    assert!(
        stdout(&output).starts_with("refreshed `shapes` 0.1.0"),
        "{}",
        stdout(&output)
    );
    assert!(record(&fixture).contains(&format!("git = \"{without}\"")));
}

#[test]
fn a_second_add_takes_the_branchs_new_commit() {
    let fixture = Fixture::new("git-refresh");
    let (repository, first) = shapes_repository(&fixture, "repos/mono", "first commit");
    let url = file_url(&repository);
    let add = [
        "registry",
        "add",
        "--git",
        &url,
        "--branch",
        "main",
        "--dir",
        "packages/shapes",
    ];
    succeeded(&fixture.vilan(&add), "first add");
    assert!(record(&fixture).contains(&format!("rev = \"{first}\"")));
    fixture.library(
        "repos/mono/packages/shapes",
        "shapes",
        Some("0.1.0"),
        "second commit",
    );
    let second = commit_all(&repository, "second");
    let output = fixture.vilan(&add);
    succeeded(&output, "second add");
    assert!(
        stdout(&output).starts_with("refreshed `shapes` 0.1.0"),
        "{}",
        stdout(&output)
    );
    assert!(record(&fixture).contains(&format!("rev = \"{second}\"")));
    let copied =
        std::fs::read_to_string(fixture.registry().join("shapes/0.1.0/src/lib.vl")).unwrap();
    assert!(copied.contains("second commit"), "{copied}");
}

#[test]
fn a_repository_directory_that_is_not_a_library_is_refused() {
    let fixture = Fixture::new("git-not-library");
    let (repository, commit) = shapes_repository(&fixture, "repos/mono", "x");
    let output = fixture.vilan(&["registry", "add", "--git", &file_url(&repository)]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(&format!("at {commit} has no `vilan.toml`")),
        "{}",
        stderr(&output)
    );
    let output = fixture.vilan(&[
        "registry",
        "add",
        "--git",
        &file_url(&repository),
        "--dir",
        "packages/nothing",
    ]);
    assert!(
        stderr(&output).contains("is not a directory"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.registry().join("shapes").exists());
}

#[test]
fn an_option_shaped_url_or_ref_is_refused_before_git_runs() {
    let fixture = Fixture::new("git-options");
    let marker = fixture.root.join("touched");
    let output = fixture.vilan(&[
        "registry",
        "add",
        &format!("--git=--upload-pack=touch {}", marker.display()),
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("is not a repository URL"),
        "{}",
        stderr(&output)
    );
    let (repository, _) = shapes_repository(&fixture, "repos/mono", "x");
    let output = fixture.vilan(&[
        "registry",
        "add",
        "--git",
        &file_url(&repository),
        "--branch=--upload-pack=touch",
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("is not a usable branch or tag name"),
        "{}",
        stderr(&output)
    );
    let output = fixture.vilan(&[
        "registry",
        "add",
        "--git",
        &file_url(&repository),
        "--dir",
        "../outside",
    ]);
    assert!(
        stderr(&output).contains("is not a directory inside the repository"),
        "{}",
        stderr(&output)
    );
    assert!(!marker.exists(), "git ran an option it was handed");
}
