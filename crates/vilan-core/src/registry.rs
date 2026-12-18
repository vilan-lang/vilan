//! The local package registry (proposal `local-registry.md`, rulings R1 to R8):
//! a directory on this machine, `~/.vilan/registry` unless `VILAN_REGISTRY`
//! names another, holding libraries by name and version.
//!
//! ```text
//! <root>/
//!   lucide/
//!     0.1.0/                 the library's own tree: vilan.toml, src/, LICENSE
//!     0.1.0.source.toml      where it came from (a directory, a git commit, the toolchain)
//!     .link                  optional: the absolute path of a directory that stands in
//! ```
//!
//! **Resolution is read-only and offline.** A manifest names a package by a
//! version PREFIX (`lucide = "0.1"`, [`Requirement`]); [`resolve`] answers a
//! directory, and from there the dependency is an ordinary path dependency
//! (`manifest::resolve_dependency_edges`). No command but `vilan registry add`
//! writes here, and only that command (from a URL) reaches the network.
//!
//! **No half entries.** Every write lands in a `.staging-…` sibling and is
//! renamed into place, as a git dependency's checkout is (`git_dep.rs`); a
//! name starting with `.` is never an entry, so a crashed write leaves nothing
//! a resolution can see, and the next writer sweeps it by age.
//!
//! **A link is a pointer file, not a symbolic link** (R3): Windows needs a
//! privilege to make one, and the case that asked for links points through a
//! UNC share (`\\wsl.localhost\…`). The file holds the directory's absolute
//! path as text.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use crate::manifest::{Manifest, WorkspaceError};

/// The pointer file a `vilan registry link` writes in a package directory.
pub const LINK_FILE: &str = ".link";

/// The suffix of an entry's provenance record: `<version>.source.toml`.
const SOURCE_SUFFIX: &str = ".source.toml";

/// The prefix every in-flight write carries. Shared with the git-dependency
/// cache so one sweep rule covers both trees.
const STAGING_PREFIX: &str = ".staging-";

/// What `vilan registry add` tells a reader to run when a package is missing —
/// one spelling, so the miss message and the docs say the same command.
const ADD_COMMAND: &str = "vilan registry add <directory or URL>";

/// A library's version: three non-negative integers, compared number by number
/// (R2). No pre-release tags and no build metadata — there is nothing for them
/// to mean on one machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// `"MAJOR.MINOR.PATCH"`, each a decimal number with no leading zero (so a
    /// version has ONE spelling, and one directory name: `0.1.0` and `0.01.0`
    /// can never both sit in a package).
    pub fn parse(text: &str) -> Option<Version> {
        let numbers = version_numbers(text)?;
        match numbers.as_slice() {
            [major, minor, patch] => Some(Version {
                major: *major,
                minor: *minor,
                patch: *patch,
            }),
            _ => None,
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The dot-separated numbers of a version or a requirement, or `None` when any
/// part is not a plain decimal number (empty, signed, leading zero, too big).
fn version_numbers(text: &str) -> Option<Vec<u64>> {
    text.split('.')
        .map(|part| {
            let plain = !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && !(part.len() > 1 && part.starts_with('0'));
            if plain { part.parse().ok() } else { None }
        })
        .collect()
}

/// What a registry dependency asks for: a version PREFIX, the highest match
/// winning (R2; the paper's table in §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requirement {
    /// `"*"`: the highest version present.
    Any,
    /// `"0"`: the highest `0.x.y`.
    Major(u64),
    /// `"0.1"`: the highest `0.1.x`.
    Minor(u64, u64),
    /// `"0.1.3"`: exactly that version.
    Exact(Version),
}

impl Requirement {
    /// `"*"`, or one to three numbers. Anything else — a range, a caret, a
    /// pre-release tag — is `None`, and the manifest refuses it.
    pub fn parse(text: &str) -> Option<Requirement> {
        if text == "*" {
            return Some(Requirement::Any);
        }
        match version_numbers(text)?.as_slice() {
            [major] => Some(Requirement::Major(*major)),
            [major, minor] => Some(Requirement::Minor(*major, *minor)),
            [major, minor, patch] => Some(Requirement::Exact(Version {
                major: *major,
                minor: *minor,
                patch: *patch,
            })),
            _ => None,
        }
    }

    /// Whether `version` satisfies this prefix.
    pub fn matches(&self, version: &Version) -> bool {
        match *self {
            Requirement::Any => true,
            Requirement::Major(major) => version.major == major,
            Requirement::Minor(major, minor) => version.major == major && version.minor == minor,
            Requirement::Exact(exact) => *version == exact,
        }
    }

    /// The set of versions this names, as a miss message says it: `0.1.x`,
    /// `0.x.y`, `0.1.3` — or `None` for `*`, which names no set.
    fn versions(&self) -> Option<String> {
        match self {
            Requirement::Any => None,
            Requirement::Major(major) => Some(format!("{major}.x.y")),
            Requirement::Minor(major, minor) => Some(format!("{major}.{minor}.x")),
            Requirement::Exact(exact) => Some(exact.to_string()),
        }
    }
}

/// The directory a package's versions, records and link live in.
pub fn package_dir(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

/// The directory one version of a package occupies.
pub fn version_dir(root: &Path, name: &str, version: &Version) -> PathBuf {
    package_dir(root, name).join(version.to_string())
}

/// The provenance record beside a version directory.
fn source_record_path(root: &Path, name: &str, version: &Version) -> PathBuf {
    package_dir(root, name).join(format!("{version}{SOURCE_SUFFIX}"))
}

/// The versions present in a package directory, ascending. A candidate is a
/// DIRECTORY whose name is a version; a name starting with `.` (a link, a
/// staging write) never is, and nothing else in the directory is read.
fn installed_versions(package: &Path) -> Vec<Version> {
    let Ok(entries) = std::fs::read_dir(package) else {
        return Vec::new();
    };
    let mut versions: Vec<Version> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| Version::parse(&entry.file_name().to_string_lossy()))
        .collect();
    versions.sort();
    versions
}

/// `0.1.0, 0.2.0` — a version list as a message prints it.
fn version_list(versions: &[Version]) -> String {
    versions
        .iter()
        .map(Version::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The directory `<package>/.link` points at, `None` when there is no link.
/// The file is read as text, trimmed of surrounding whitespace (an editor's
/// trailing newline), and must hold an ABSOLUTE path: a relative one has no
/// directory it could be relative to that every reader would agree on.
fn read_link(package: &Path) -> Result<Option<PathBuf>, String> {
    let link = package.join(LINK_FILE);
    let text = match std::fs::read_to_string(&link) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read the link {}: {error}", link.display())),
    };
    let target = PathBuf::from(text.trim());
    if !is_absolute_link_target(&target) {
        return Err(format!(
            "the link {} holds `{}`, which is not an absolute path; link the directory \
             again with `vilan registry link <directory>`",
            link.display(),
            text.trim()
        ));
    }
    Ok(Some(target))
}

/// Whether a link's target is absolute on THIS platform: `/…` on unix, and on
/// Windows a drive path (`C:\…`) or a UNC share (`\\server\share\…`,
/// `\\wsl.localhost\…`) — which `Path::is_absolute` answers for each.
fn is_absolute_link_target(target: &Path) -> bool {
    !target.as_os_str().is_empty() && target.is_absolute()
}

/// What a directory is, read off its manifest, for the registry's purposes.
struct LibraryIdentity {
    name: String,
    version: Option<Version>,
}

/// Reads `directory`'s manifest and answers the library it declares, or why it
/// is not one. `described` names the directory in the messages (a path, or a
/// repository and commit for a git add).
fn read_library(directory: &Path, described: &str) -> Result<LibraryIdentity, String> {
    let manifest_path = directory.join("vilan.toml");
    let Ok(contents) = std::fs::read_to_string(&manifest_path) else {
        return Err(format!(
            "{described} has no `vilan.toml`: a registry package is a Vilan `[library]`, \
             and its manifest is what says so"
        ));
    };
    let (manifest, _warnings) = Manifest::parse(&contents)
        .map_err(|error| format!("{described} has an invalid `vilan.toml`: {error}"))?;
    let errors = manifest.validate();
    if !errors.is_empty() {
        return Err(format!(
            "{described} has an invalid `vilan.toml`:\n  - {}",
            errors.join("\n  - ")
        ));
    }
    let Some(library) = manifest.library else {
        let declared = if manifest.package.is_some() {
            "a `[package]`"
        } else {
            "a `[project]`"
        };
        return Err(format!(
            "{described} declares {declared}, not a `[library]`: only a library can be \
             depended on by version"
        ));
    };
    Ok(LibraryIdentity {
        // `validate` refuses a library without a name.
        name: library.name.unwrap_or_default(),
        // ...and one whose `version` is not three numbers.
        version: library.version.as_deref().and_then(Version::parse),
    })
}

/// [`read_library`], holding the directory to what entering the registry
/// needs: a `version` (R2).
fn registrable_library(directory: &Path, described: &str) -> Result<(String, Version), String> {
    let identity = read_library(directory, described)?;
    match identity.version {
        Some(version) => Ok((identity.name, version)),
        None => Err(format!(
            "{described} is the library `{}` but declares no `version`; add \
             `version = \"0.1.0\"` (three numbers) to its `[library]` to enter the registry",
            identity.name
        )),
    }
}

/// Resolves the registry dependency `name = "<requirement_text>"` against the
/// registry at `root` to the directory it names (§3.4). Read-only and offline.
///
/// A link whose directory states a matching version is taken ahead of the
/// copies (§3.5); one that does not match is passed over with a line through
/// `report` saying why; one whose directory is gone is an error. When more than
/// one candidate matched, `report` hears which one was taken.
pub fn resolve(
    root: &Path,
    name: &str,
    requirement_text: &str,
    requirement: &Requirement,
    report: Option<fn(&str)>,
) -> Result<PathBuf, WorkspaceError> {
    let label = format!("dependency `{name} = \"{requirement_text}\"`");
    let fail = |message: String| WorkspaceError::broken(format!("{label}: {message}"));
    let say = |message: String| {
        if let Some(report) = report {
            report(&format!("{label}: {message}"));
        }
    };
    if !is_package_name(name) {
        return Err(fail(format!(
            "`{name}` cannot name a registry package: a library's name is an identifier"
        )));
    }
    let package = package_dir(root, name);
    let link = read_link(&package).map_err(fail)?;
    let copies: Vec<Version> = installed_versions(&package);
    let matching: Vec<Version> = copies
        .iter()
        .copied()
        .filter(|version| requirement.matches(version))
        .collect();
    let mut passed_over_link = None;
    if let Some(target) = &link {
        let version = linked_version(target, name).map_err(fail)?;
        if requirement.matches(&version) {
            if !matching.is_empty() {
                say(format!(
                    "using the link to {} ({version}) ahead of the registry's copies ({})",
                    target.display(),
                    version_list(&matching)
                ));
            }
            return Ok(target.clone());
        }
        say(format!(
            "passed over the link to {}: it is at {version}, which `{requirement_text}` does \
             not match",
            target.display()
        ));
        passed_over_link = Some(version);
    }
    let Some(&chosen) = matching.last() else {
        return Err(fail(miss_message(
            root,
            name,
            requirement,
            &copies,
            passed_over_link,
        )));
    };
    if matching.len() > 1 {
        say(format!(
            "the registry has {}; using {chosen}",
            version_list(&matching)
        ));
    }
    let directory = version_dir(root, name, &chosen);
    let identity = read_library(&directory, &directory.display().to_string()).map_err(fail)?;
    if identity.name != name || identity.version != Some(chosen) {
        let stated = match identity.version {
            Some(version) => format!("`{}` {version}", identity.name),
            None => format!("`{}` with no version", identity.name),
        };
        return Err(fail(format!(
            "{} is not the library its place in the registry says: its manifest declares \
             {stated}, and the registry keeps `{name}` {chosen} there; remove it with \
             `vilan registry remove {name} {chosen}` and add the library again",
            directory.display()
        )));
    }
    Ok(directory)
}

/// The version a linked directory states NOW (a link is read at the time of
/// the build, not of the `link`), or why the link is broken.
fn linked_version(target: &Path, name: &str) -> Result<Version, String> {
    if !target.is_dir() {
        return Err(format!(
            "the registry's link for `{name}` points at {}, which is gone; link the \
             directory again with `vilan registry link <directory>`, or take the link \
             away with `vilan registry link --remove {name}`",
            target.display()
        ));
    }
    let described = format!("the linked directory {}", target.display());
    let (linked_name, version) = registrable_library(target, &described)?;
    if linked_name != name {
        return Err(format!(
            "{described} is the library `{linked_name}`, not `{name}`; take the link away \
             with `vilan registry link --remove {name}`"
        ));
    }
    Ok(version)
}

/// The one message a registry miss gives: what was asked for, the root, what
/// the registry does have, and the command that adds one (§3.4).
fn miss_message(
    root: &Path,
    name: &str,
    requirement: &Requirement,
    copies: &[Version],
    passed_over_link: Option<Version>,
) -> String {
    let mut has: Vec<String> = copies.iter().map(Version::to_string).collect();
    if let Some(version) = passed_over_link {
        has.push(format!("a link at {version}"));
    }
    let wanted = match (requirement.versions(), has.is_empty()) {
        (Some(versions), false) => format!("no version {versions} of `{name}`"),
        _ => format!("no `{name}`"),
    };
    let held = if has.is_empty() {
        String::new()
    } else {
        format!(" (it has {})", has.join(", "))
    };
    format!(
        "{wanted} in the registry at {}{held}. Add one with `{ADD_COMMAND}`",
        root.display()
    )
}

/// Where a registry entry came from (§5.4): what `list` prints, what lets an
/// `add` of the same source refresh its own entry and refuse another's, and
/// what tells an installer the entry is its to replace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Copied from a directory on this machine (its absolute path).
    Directory { directory: PathBuf },
    /// Copied out of a repository at one commit: the normalized repository URL
    /// (`git_dep::normalize_url`, so a `.git` suffix makes no second source),
    /// the commit, and the directory inside the repository (`""` for its root).
    Git {
        url: String,
        commit: String,
        dir: String,
    },
    /// Placed by a toolchain installer (S3), at that toolchain's version.
    Toolchain { toolchain: String },
}

impl Source {
    /// Whether an entry recorded as `self` may be refreshed by an add from
    /// `other`: the same directory, or the same repository and directory
    /// (whatever commit — re-adding a branch takes its new commit, §5.2).
    fn same_origin(&self, other: &Source) -> bool {
        match (self, other) {
            (Source::Directory { directory: a }, Source::Directory { directory: b }) => {
                crate::util::canonical_path(a) == crate::util::canonical_path(b)
            }
            (
                Source::Git {
                    url: a_url,
                    dir: a_dir,
                    ..
                },
                Source::Git {
                    url: b_url,
                    dir: b_dir,
                    ..
                },
            ) => {
                crate::git_dep::normalize_url(a_url) == crate::git_dep::normalize_url(b_url)
                    && a_dir == b_dir
            }
            (Source::Toolchain { .. }, Source::Toolchain { .. }) => true,
            _ => false,
        }
    }

    /// How a message and `list` say where an entry came from.
    pub fn describe(&self) -> String {
        match self {
            Source::Directory { directory } => format!("directory {}", directory.display()),
            Source::Git { url, commit, dir } if dir.is_empty() => {
                format!("git {url} at {commit}")
            }
            Source::Git { url, commit, dir } => format!("git {url} at {commit}, `{dir}`"),
            Source::Toolchain { toolchain } => format!("toolchain {toolchain}"),
        }
    }
}

/// The on-disk spelling of a [`Source`] (§5.4's `<version>.source.toml`).
#[derive(Debug, Default, Serialize, Deserialize)]
struct SourceRecord {
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    toolchain: Option<String>,
}

impl SourceRecord {
    fn of(source: &Source) -> SourceRecord {
        match source {
            Source::Directory { directory } => SourceRecord {
                kind: "directory".to_string(),
                directory: Some(directory.display().to_string()),
                ..SourceRecord::default()
            },
            Source::Git { url, commit, dir } => SourceRecord {
                kind: "git".to_string(),
                git: Some(url.clone()),
                rev: Some(commit.clone()),
                dir: Some(dir.clone()),
                ..SourceRecord::default()
            },
            Source::Toolchain { toolchain } => SourceRecord {
                kind: "toolchain".to_string(),
                toolchain: Some(toolchain.clone()),
                ..SourceRecord::default()
            },
        }
    }

    fn source(self) -> Option<Source> {
        match self.kind.as_str() {
            "directory" => Some(Source::Directory {
                directory: PathBuf::from(self.directory?),
            }),
            "git" => Some(Source::Git {
                url: self.git?,
                commit: self.rev?,
                dir: self.dir.unwrap_or_default(),
            }),
            "toolchain" => Some(Source::Toolchain {
                toolchain: self.toolchain?,
            }),
            _ => None,
        }
    }
}

/// The recorded source of one entry; `None` when there is no record or it does
/// not read (an entry nobody can vouch for, which an `add` will not replace).
fn read_source(root: &Path, name: &str, version: &Version) -> Option<Source> {
    let text = std::fs::read_to_string(source_record_path(root, name, version)).ok()?;
    toml::from_str::<SourceRecord>(&text).ok()?.source()
}

/// What an add did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddOutcome {
    /// A new entry.
    Added,
    /// The same source again: the entry was replaced by the fresh copy.
    Refreshed,
    /// Another source, but the very same tree: the entry stays as it was.
    Unchanged,
}

/// The result of an add: which entry, and what happened to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    pub name: String,
    pub version: Version,
    pub outcome: AddOutcome,
}

/// `vilan registry add <directory>` (§5.1): copies the library at `directory`
/// into the registry at `root` under the name and version its manifest gives.
pub fn add_directory(root: &Path, directory: &Path) -> Result<Added, String> {
    if !directory.is_dir() {
        return Err(format!("{} is not a directory", directory.display()));
    }
    let absolute = crate::util::canonical_path(directory);
    let source = Source::Directory {
        directory: absolute.clone(),
    };
    add_tree(root, &absolute, &absolute.display().to_string(), source)
}

/// Copies the library tree at `tree` (described as `described` in messages)
/// into the registry, recorded as having come from `source`.
///
/// Refuses a tree that is not a `[library]` with a `version`, and a version
/// that is already there from another source with a different tree. The copy
/// lands in a staging sibling and is renamed into place.
pub fn add_tree(
    root: &Path,
    tree: &Path,
    described: &str,
    source: Source,
) -> Result<Added, String> {
    let (name, version) = registrable_library(tree, described)?;
    let canonical_root = crate::util::canonical_path_of_unwritten(root);
    if canonical_root.starts_with(crate::util::canonical_path(tree)) {
        return Err(format!(
            "the registry at {} is inside {described}: copying the library would copy the \
             registry into itself",
            root.display()
        ));
    }
    let staging = stage(root, tree, &name, &version)?;
    commit(root, &staging, &name, &version, &source)
}

/// The first half of an add: the copy, in a staging directory beside where the
/// entry will go. Until [`commit`] renames it, nothing can see it.
fn stage(root: &Path, tree: &Path, name: &str, version: &Version) -> Result<PathBuf, String> {
    let package = package_dir(root, name);
    std::fs::create_dir_all(&package).map_err(|error| {
        format!(
            "cannot create {} in the registry: {error}",
            package.display()
        )
    })?;
    crate::git_dep::sweep_stale_staging(&package, crate::git_dep::STALE_STAGING);
    let staging = package.join(unique_staging_name(&version.to_string()));
    if let Err(error) = copy_tree(tree, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    Ok(staging)
}

/// The second half of an add: decide whether the staged copy may take the
/// version's place, record its source, and rename it in.
fn commit(
    root: &Path,
    staging: &Path,
    name: &str,
    version: &Version,
    source: &Source,
) -> Result<Added, String> {
    let entry = version_dir(root, name, version);
    let existing = entry.is_dir();
    if existing {
        let recorded = read_source(root, name, version);
        let ours = recorded
            .as_ref()
            .is_some_and(|recorded| recorded.same_origin(source));
        if !ours {
            let identical = trees_equal(staging, &entry);
            let _ = std::fs::remove_dir_all(staging);
            if identical? {
                return Ok(Added {
                    name: name.to_string(),
                    version: *version,
                    outcome: AddOutcome::Unchanged,
                });
            }
            let from = recorded
                .map(|recorded| format!("it came from {}", recorded.describe()))
                .unwrap_or_else(|| "nothing records where it came from".to_string());
            return Err(format!(
                "the registry already has `{name}` {version} with a different tree ({from}); \
                 remove it first with `vilan registry remove {name} {version}`, or give this \
                 library a new `version`"
            ));
        }
    }
    let record = toml::to_string(&SourceRecord::of(source))
        .map_err(|error| format!("cannot record where `{name}` {version} came from: {error}"))?;
    let record_path = source_record_path(root, name, version);
    if let Err(error) = write_atomically(&record_path, &record) {
        let _ = std::fs::remove_dir_all(staging);
        return Err(error);
    }
    let package = package_dir(root, name);
    let retired = package.join(unique_staging_name(&format!("retired-{version}")));
    if existing && let Err(error) = std::fs::rename(&entry, &retired) {
        let _ = std::fs::remove_dir_all(staging);
        return Err(format!("cannot replace {}: {error}", entry.display()));
    }
    if let Err(error) = std::fs::rename(staging, &entry) {
        let _ = std::fs::remove_dir_all(staging);
        return Err(format!(
            "cannot move the copy into place at {}: {error}",
            entry.display()
        ));
    }
    if existing {
        let _ = std::fs::remove_dir_all(&retired);
    }
    Ok(Added {
        name: name.to_string(),
        version: *version,
        outcome: if existing {
            AddOutcome::Refreshed
        } else {
            AddOutcome::Added
        },
    })
}

/// A staging name no other write in this process or another can be using:
/// the process id plus a per-process counter.
fn unique_staging_name(what: &str) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    format!(
        "{STAGING_PREFIX}{what}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Writes `contents` to `path` through a staging file and a rename, so a
/// reader sees the old file or the new one and never half of either.
fn write_atomically(path: &Path, contents: &str) -> Result<(), String> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let staging = parent.join(unique_staging_name("file"));
    std::fs::write(&staging, contents)
        .map_err(|error| format!("cannot write {}: {error}", staging.display()))?;
    std::fs::rename(&staging, path).map_err(|error| {
        let _ = std::fs::remove_file(&staging);
        format!("cannot write {}: {error}", path.display())
    })
}

/// Copies the tree at `from` to `to` (which must not exist). A repository's
/// own `.git` is left behind — it is the repository, not the library. A
/// symbolic link to a file is copied as the file; one to a directory is
/// refused, since a copy that follows it may never end and one that keeps it
/// would point out of the registry.
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to)
        .map_err(|error| format!("cannot create {}: {error}", to.display()))?;
    let entries = std::fs::read_dir(from)
        .map_err(|error| format!("cannot read {}: {error}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read {}: {error}", from.display()))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let source = entry.path();
        let target = to.join(entry.file_name());
        let metadata = std::fs::metadata(&source)
            .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
        let is_link = entry
            .file_type()
            .map(|file_type| file_type.is_symlink())
            .unwrap_or(false);
        if metadata.is_dir() {
            if is_link {
                return Err(format!(
                    "{} is a symbolic link to a directory; a registry entry is a copy, so \
                     replace the link with the directory itself",
                    source.display()
                ));
            }
            copy_tree(&source, &target)?;
        } else {
            std::fs::copy(&source, &target)
                .map_err(|error| format!("cannot copy {}: {error}", source.display()))?;
        }
    }
    Ok(())
}

/// Whether two trees hold the same files with the same bytes.
fn trees_equal(a: &Path, b: &Path) -> Result<bool, String> {
    Ok(tree_contents(a)? == tree_contents(b)?)
}

/// Every file under `root`, by its relative path, with its bytes.
fn tree_contents(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, String> {
    fn walk(
        root: &Path,
        directory: &Path,
        files: &mut BTreeMap<PathBuf, Vec<u8>>,
    ) -> Result<(), String> {
        let entries = std::fs::read_dir(directory)
            .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, files)?;
            } else {
                let bytes = std::fs::read(&path)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                files.insert(relative, bytes);
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files)?;
    Ok(files)
}

/// What a `vilan registry link` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linked {
    pub name: String,
    pub version: Version,
    pub target: PathBuf,
    /// The directory a link it replaced pointed at, if there was one.
    pub replaced: Option<PathBuf>,
}

/// `vilan registry link <directory>` (§3.5): points `<root>/<name>/.link` at
/// `directory`, which stays where it is. The library must have a name and a
/// version, as a copy must; the version is read again at every build.
pub fn link(root: &Path, directory: &Path) -> Result<Linked, String> {
    if !directory.is_dir() {
        return Err(format!("{} is not a directory", directory.display()));
    }
    let target = crate::util::canonical_path(directory);
    let (name, version) = registrable_library(&target, &target.display().to_string())?;
    let package = package_dir(root, &name);
    std::fs::create_dir_all(&package).map_err(|error| {
        format!(
            "cannot create {} in the registry: {error}",
            package.display()
        )
    })?;
    let replaced = read_link(&package).ok().flatten();
    write_atomically(&package.join(LINK_FILE), &format!("{}\n", target.display()))?;
    Ok(Linked {
        name,
        version,
        target,
        replaced,
    })
}

/// `vilan registry link --remove <name>`: takes the pointer away, answering
/// where it pointed. The copies are untouched.
pub fn unlink(root: &Path, name: &str) -> Result<PathBuf, String> {
    let package = package_dir(root, name);
    let link = package.join(LINK_FILE);
    if !is_package_name(name) || !link.is_file() {
        return Err(format!(
            "`{name}` has no link in the registry at {}",
            root.display()
        ));
    }
    let target = read_link(&package)
        .ok()
        .flatten()
        .unwrap_or_else(|| PathBuf::from("?"));
    std::fs::remove_file(&link)
        .map_err(|error| format!("cannot remove {}: {error}", link.display()))?;
    remove_if_empty(&package);
    Ok(target)
}

/// What a `vilan registry remove` took away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub versions: Vec<Version>,
    pub link: Option<PathBuf>,
}

/// `vilan registry remove <name> [version]`: one version (its directory and
/// its record), or the whole package, its link included.
///
/// The directory is renamed to a staging name before it is deleted, so a
/// removal that fails half way leaves no half entry under a version's name.
pub fn remove(root: &Path, name: &str, version: Option<&str>) -> Result<Removed, String> {
    let package = package_dir(root, name);
    if !is_package_name(name) || !package.is_dir() {
        return Err(format!(
            "there is no `{name}` in the registry at {}",
            root.display()
        ));
    }
    let present = installed_versions(&package);
    let Some(text) = version else {
        let link = read_link(&package).ok().flatten();
        let retired = root.join(unique_staging_name(&format!("retired-{name}")));
        std::fs::rename(&package, &retired)
            .map_err(|error| format!("cannot remove {}: {error}", package.display()))?;
        let _ = std::fs::remove_dir_all(&retired);
        return Ok(Removed {
            versions: present,
            link,
        });
    };
    let Some(version) = Version::parse(text) else {
        return Err(format!(
            "`{text}` is not a version: a registry version is three numbers, `0.1.0`"
        ));
    };
    if !present.contains(&version) {
        let has = if present.is_empty() {
            "it has no copies".to_string()
        } else {
            format!("it has {}", version_list(&present))
        };
        return Err(format!(
            "there is no `{name}` {version} in the registry at {} ({has})",
            root.display()
        ));
    }
    let entry = version_dir(root, name, &version);
    let retired = package.join(unique_staging_name(&format!("retired-{version}")));
    std::fs::rename(&entry, &retired)
        .map_err(|error| format!("cannot remove {}: {error}", entry.display()))?;
    let _ = std::fs::remove_dir_all(&retired);
    let _ = std::fs::remove_file(source_record_path(root, name, &version));
    remove_if_empty(&package);
    Ok(Removed {
        versions: vec![version],
        link: None,
    })
}

/// Drops a package directory left with nothing in it. Best-effort: a directory
/// that is not empty stays, which is the right answer.
fn remove_if_empty(package: &Path) {
    let _ = std::fs::remove_dir(package);
}

/// Whether `name` can be a package directory: a library name is an
/// identifier, so this is that rule — and what keeps a name from climbing out
/// of the registry (`..`) or reading as a path.
pub fn is_package_name(name: &str) -> bool {
    let mut characters = name.chars();
    matches!(characters.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// One package as `vilan registry list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageListing {
    pub name: String,
    /// Each version present, ascending, with where it came from (`None`: no
    /// readable record).
    pub versions: Vec<(Version, Option<Source>)>,
    /// The link, if any: where it points, and the version found there now or
    /// why there is none.
    pub link: Option<(PathBuf, Result<Version, String>)>,
}

/// Every package in the registry at `root`, by name. A root that does not
/// exist is an empty registry.
pub fn list(root: &Path) -> Vec<PackageListing> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| is_package_name(name))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let package = package_dir(root, &name);
            let versions = installed_versions(&package)
                .into_iter()
                .map(|version| (version, read_source(root, &name, &version)))
                .collect();
            let link = match read_link(&package) {
                Ok(Some(target)) => {
                    let state = linked_version(&target, &name);
                    Some((target, state))
                }
                Ok(None) => None,
                Err(problem) => Some((package.join(LINK_FILE), Err(problem))),
            };
            PackageListing {
                name,
                versions,
                link,
            }
        })
        .filter(|listing| !listing.versions.is_empty() || listing.link.is_some())
        .collect()
}

/// Which point of a repository `vilan registry add` copies from (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitPoint {
    /// No ref given: the repository's default branch (`HEAD`).
    DefaultBranch,
    Branch(String),
    Tag(String),
    /// A commit SHA.
    Rev(String),
}

impl GitPoint {
    /// What `git fetch origin <point>` takes for this point.
    fn refspec(&self) -> String {
        match self {
            GitPoint::DefaultBranch => "HEAD".to_string(),
            GitPoint::Branch(branch) => format!("refs/heads/{branch}"),
            GitPoint::Tag(tag) => format!("refs/tags/{tag}"),
            GitPoint::Rev(rev) => rev.clone(),
        }
    }

    /// How a status line says it: ``branch `main` ``.
    pub fn describe(&self) -> String {
        match self {
            GitPoint::DefaultBranch => "the default branch".to_string(),
            GitPoint::Branch(branch) => format!("branch `{branch}`"),
            GitPoint::Tag(tag) => format!("tag `{tag}`"),
            GitPoint::Rev(rev) => format!("commit `{rev}`"),
        }
    }
}

/// An add from a repository: where, which point, and which directory in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRequest {
    pub url: String,
    pub point: GitRequestPoint,
    /// The directory inside the repository, `/`-separated; `""` for the root.
    pub dir: String,
}

/// A request's point before the repository has been asked anything: a GitHub
/// `tree/<rest>` cannot be split into a ref and a directory until the
/// repository's refs are known (a ref may contain `/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRequestPoint {
    Known(GitPoint),
    /// The `<ref>/<directory>` part of a `…/tree/<ref>/<directory>` URL.
    Tree(String),
}

/// Reads a positional `vilan registry add` argument that is a URL rather than
/// a directory (§5.2's first spelling): `None` when it does not look like one.
///
/// The GitHub browser form `https://github.com/<owner>/<repo>[/tree/<ref>/<dir>]`
/// is read into a repository, a ref and a directory; any other URL is a
/// repository's root at its default branch.
pub fn parse_url_argument(argument: &str) -> Option<Result<GitRequest, String>> {
    if !looks_like_url(argument) {
        return None;
    }
    if let Some(github) = parse_github_url(argument) {
        return Some(github);
    }
    Some(Ok(GitRequest {
        url: argument.to_string(),
        point: GitRequestPoint::Known(GitPoint::DefaultBranch),
        dir: String::new(),
    }))
}

/// Whether `argument` is a URL (a `scheme://…`, or git's scp-style
/// `user@host:path`) rather than a path on this machine.
fn looks_like_url(argument: &str) -> bool {
    if argument.contains("://") {
        return true;
    }
    // `git@github.com:owner/repo`: a user, a host, a colon, and no path
    // separator before it — which a Windows drive path (`C:\…`) never has,
    // since it has no `@`.
    match (argument.find('@'), argument.find(':')) {
        (Some(at), Some(colon)) => at < colon && !argument[..colon].contains(['/', '\\']),
        _ => false,
    }
}

/// The GitHub browser form, or `None` when `url` is not on github.com.
fn parse_github_url(url: &str) -> Option<Result<GitRequest, String>> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let (owner, repository) = match segments.as_slice() {
        [owner, repository, ..] => (*owner, repository.trim_end_matches(".git")),
        _ => {
            return Some(Err(format!(
                "`{url}` is a GitHub URL but not a repository's: it needs \
                 `https://github.com/<owner>/<repo>`"
            )));
        }
    };
    let repository_url = format!("{scheme}://{host}/{owner}/{repository}");
    let point = match &segments[2..] {
        [] => GitRequestPoint::Known(GitPoint::DefaultBranch),
        ["tree", rest @ ..] if !rest.is_empty() => GitRequestPoint::Tree(rest.join("/")),
        _ => {
            return Some(Err(format!(
                "`{url}` is a GitHub URL, but not a repository or one of its \
                 `tree/<ref>/<directory>` pages"
            )));
        }
    };
    Some(Ok(GitRequest {
        url: repository_url,
        point,
        dir: String::new(),
    }))
}

/// Splits a `tree/<rest>` into a ref and a directory against the refs the
/// repository has (`(full ref name, …)` as `git ls-remote` lists them): the
/// LONGEST prefix of `rest` that is a branch or a tag wins, a branch ahead of
/// a tag of the same name. When none is, a leading commit SHA is taken as one
/// (GitHub's `tree/<sha>/…` permalinks).
pub fn split_tree_path(rest: &str, refs: &[String]) -> Result<(GitPoint, String), String> {
    let segments: Vec<&str> = rest.split('/').collect();
    for length in (1..=segments.len()).rev() {
        let candidate = segments[..length].join("/");
        let dir = segments[length..].join("/");
        if refs.contains(&format!("refs/heads/{candidate}")) {
            return Ok((GitPoint::Branch(candidate), dir));
        }
        if refs.contains(&format!("refs/tags/{candidate}")) {
            return Ok((GitPoint::Tag(candidate), dir));
        }
    }
    if crate::git_dep::is_commit_sha(segments[0]) {
        return Ok((
            GitPoint::Rev(segments[0].to_string()),
            segments[1..].join("/"),
        ));
    }
    Err(format!(
        "`tree/{rest}`: no branch or tag of the repository starts `{rest}`, and it does \
         not start with a commit SHA"
    ))
}

/// Checks a point's ref text and a directory before git ever sees them: no
/// ref that reads as an option (§5.2's guards, the same as a git
/// dependency's), and no directory that climbs out of the checkout.
pub fn check_request(point: &GitPoint, dir: &str) -> Result<(), String> {
    match point {
        GitPoint::DefaultBranch => {}
        GitPoint::Branch(name) | GitPoint::Tag(name) => {
            if !crate::git_dep::is_usable_tag(name) {
                return Err(format!(
                    "`{name}` is not a usable branch or tag name (no leading `-`, no \
                     whitespace, none of `~^:?*[\\`)"
                ));
            }
        }
        GitPoint::Rev(rev) => {
            if !crate::git_dep::is_commit_sha(rev) {
                return Err(format!(
                    "`{rev}` is not a commit SHA (7 to 40 hexadecimal digits); a branch \
                     goes in `--branch` and a tag in `--tag`"
                ));
            }
        }
    }
    let climbs = Path::new(dir)
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir));
    if climbs || dir.contains('\\') {
        return Err(format!(
            "`{dir}` is not a directory inside the repository: give a relative path with \
             `/` separators and no `..`"
        ));
    }
    Ok(())
}

/// What an add from a repository copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedFromGit {
    pub added: Added,
    /// The normalized repository URL recorded as the source.
    pub url: String,
    /// The commit the point resolved to.
    pub commit: String,
    /// The directory inside the repository it copied (`""`: the root).
    pub dir: String,
}

/// `vilan registry add <URL>` / `--git` (§5.2): resolves `request` to one
/// commit, fetches that commit shallowly into a staging checkout, and adds
/// the directory it names as [`add_tree`] adds any tree. `report` hears one
/// status line before the network is reached.
pub fn add_from_git(
    root: &Path,
    request: &GitRequest,
    report: Option<fn(&str)>,
) -> Result<AddedFromGit, String> {
    if !crate::git_dep::is_usable_url(&request.url) {
        return Err(format!(
            "`{}` is not a repository URL (it cannot be empty or start with `-`)",
            request.url
        ));
    }
    let (point, dir) = match &request.point {
        GitRequestPoint::Known(point) => (point.clone(), request.dir.clone()),
        GitRequestPoint::Tree(rest) => {
            let refs = crate::git_dep::remote_refs(&request.url)?;
            split_tree_path(rest, &refs).map_err(|error| format!("{}: {error}", request.url))?
        }
    };
    let dir = dir.trim_matches('/').to_string();
    check_request(&point, &dir)?;
    if let Some(report) = report {
        report(&format!("fetching {} ({})", request.url, point.describe()));
    }
    std::fs::create_dir_all(root)
        .map_err(|error| format!("cannot create the registry at {}: {error}", root.display()))?;
    crate::git_dep::sweep_stale_staging(root, crate::git_dep::STALE_STAGING);
    let checkout = root.join(unique_staging_name("git"));
    let result = (|| {
        let commit = crate::git_dep::fetch_point(&request.url, &point.refspec(), &checkout)
            .map_err(|error| {
                format!(
                    "cannot fetch {} of {}: {error}",
                    point.describe(),
                    request.url
                )
            })?;
        let tree = dir
            .split('/')
            .filter(|segment| !segment.is_empty())
            .fold(checkout.clone(), |path, segment| path.join(segment));
        let described = if dir.is_empty() {
            format!("{} at {commit}", request.url)
        } else {
            format!("`{dir}` of {} at {commit}", request.url)
        };
        if !tree.is_dir() {
            return Err(format!("{described} is not a directory"));
        }
        let url = crate::git_dep::normalize_url(&request.url);
        let source = Source::Git {
            url: url.clone(),
            commit: commit.clone(),
            dir: dir.clone(),
        };
        let added = add_tree(root, &tree, &described, source)?;
        Ok(AddedFromGit {
            added,
            url,
            commit,
            dir,
        })
    })();
    let _ = std::fs::remove_dir_all(&checkout);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch registry root and a place for library trees, unique to this
    /// test: never the real `~/.vilan/registry`.
    struct Scratch {
        base: PathBuf,
    }

    impl Scratch {
        fn new(label: &str) -> Scratch {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let base = std::env::temp_dir().join(format!(
                "vilan-registry-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            Scratch { base }
        }

        fn root(&self) -> PathBuf {
            self.base.join("registry")
        }

        /// A library tree at `<base>/<directory>` named `name`, at `version`
        /// (or none), whose `lib.vl` carries `marker`.
        fn library(
            &self,
            directory: &str,
            name: &str,
            version: Option<&str>,
            marker: &str,
        ) -> PathBuf {
            let path = self.base.join(directory);
            std::fs::create_dir_all(path.join("src")).unwrap();
            let version = version
                .map(|version| format!("version = \"{version}\"\n"))
                .unwrap_or_default();
            std::fs::write(
                path.join("vilan.toml"),
                format!("[library]\nname = \"{name}\"\n{version}"),
            )
            .unwrap();
            std::fs::write(
                path.join("src/lib.vl"),
                format!("export fun marker(): str {{ \"{marker}\" }}\n"),
            )
            .unwrap();
            path
        }

        /// Adds a fresh library `name` at `version` to the registry.
        fn add(&self, name: &str, version: &str) -> PathBuf {
            let tree = self.library(
                &format!("trees/{name}-{version}"),
                name,
                Some(version),
                version,
            );
            add_directory(&self.root(), &tree).unwrap();
            version_dir(&self.root(), name, &Version::parse(version).unwrap())
        }

        fn resolve(&self, name: &str, requirement: &str) -> Result<PathBuf, WorkspaceError> {
            resolve(
                &self.root(),
                name,
                requirement,
                &Requirement::parse(requirement).unwrap(),
                None,
            )
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn resolved_version(path: &Path) -> String {
        path.file_name().unwrap().to_string_lossy().into_owned()
    }

    // ── versions and requirements ──

    #[test]
    fn a_version_is_three_plain_numbers() {
        assert_eq!(
            Version::parse("0.1.0"),
            Some(Version {
                major: 0,
                minor: 1,
                patch: 0
            })
        );
        assert_eq!(Version::parse("10.20.30").unwrap().to_string(), "10.20.30");
        for refused in [
            "",
            "0.1",
            "0.1.0.0",
            "v0.1.0",
            "0.1.0-beta",
            "0.01.0",
            "0.1.-1",
            "0..1",
            " 0.1.0",
        ] {
            assert_eq!(
                Version::parse(refused),
                None,
                "`{refused}` is not a version"
            );
        }
    }

    #[test]
    fn versions_compare_number_by_number_not_as_text() {
        let older = Version::parse("0.9.0").unwrap();
        let newer = Version::parse("0.10.0").unwrap();
        assert!(newer > older, "0.10.0 is newer than 0.9.0");
    }

    #[test]
    fn a_requirement_is_a_prefix_or_a_star() {
        assert_eq!(Requirement::parse("*"), Some(Requirement::Any));
        assert_eq!(Requirement::parse("0"), Some(Requirement::Major(0)));
        assert_eq!(Requirement::parse("0.1"), Some(Requirement::Minor(0, 1)));
        assert_eq!(
            Requirement::parse("0.1.3"),
            Some(Requirement::Exact(Version::parse("0.1.3").unwrap()))
        );
        for refused in [
            "", "^0.1", "~0.1", ">=0.1", "0.1.*", "0.1.3.4", "latest", "0.x",
        ] {
            assert_eq!(
                Requirement::parse(refused),
                None,
                "`{refused}` is not a prefix"
            );
        }
    }

    // ── resolution: every row of §3.3's table, with two and three versions ──

    #[test]
    fn an_exact_requirement_takes_exactly_that_version() {
        let scratch = Scratch::new("exact");
        scratch.add("shapes", "0.1.0");
        scratch.add("shapes", "0.1.3");
        scratch.add("shapes", "0.2.0");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0.1.0").unwrap()),
            "0.1.0"
        );
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0.1.3").unwrap()),
            "0.1.3"
        );
    }

    #[test]
    fn a_minor_prefix_takes_the_highest_patch() {
        let scratch = Scratch::new("minor");
        scratch.add("shapes", "0.1.0");
        scratch.add("shapes", "0.1.3");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0.1").unwrap()),
            "0.1.3"
        );
        scratch.add("shapes", "0.2.0");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0.1").unwrap()),
            "0.1.3",
            "a newer minor is outside the prefix"
        );
    }

    #[test]
    fn a_major_prefix_takes_the_highest_minor_and_patch() {
        let scratch = Scratch::new("major");
        scratch.add("shapes", "0.1.3");
        scratch.add("shapes", "0.2.0");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0").unwrap()),
            "0.2.0"
        );
        scratch.add("shapes", "1.0.0");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0").unwrap()),
            "0.2.0",
            "a newer major is outside the prefix"
        );
    }

    #[test]
    fn a_star_takes_the_highest_present() {
        let scratch = Scratch::new("star");
        scratch.add("shapes", "0.9.0");
        scratch.add("shapes", "0.10.0");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "*").unwrap()),
            "0.10.0"
        );
        scratch.add("shapes", "1.0.0");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "*").unwrap()),
            "1.0.0"
        );
    }

    #[test]
    fn a_note_names_the_version_taken_when_several_matched() {
        static HEARD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn hear(line: &str) {
            HEARD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line.to_string());
        }
        let scratch = Scratch::new("note");
        scratch.add("shapes", "0.1.0");
        scratch.add("shapes", "0.1.3");
        let requirement = Requirement::parse("0.1").unwrap();
        resolve(&scratch.root(), "shapes", "0.1", &requirement, Some(hear)).unwrap();
        resolve(
            &scratch.root(),
            "shapes",
            "0.1.0",
            &Requirement::parse("0.1.0").unwrap(),
            Some(hear),
        )
        .unwrap();
        let heard = HEARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            heard,
            vec![
                "dependency `shapes = \"0.1\"`: the registry has 0.1.0, 0.1.3; using 0.1.3"
                    .to_string()
            ],
            "one line for the ambiguous requirement, none for the exact one"
        );
    }

    // ── misses ──

    #[test]
    fn a_miss_with_nothing_names_the_root_and_the_command() {
        let scratch = Scratch::new("miss-empty");
        let error = scratch.resolve("lucide", "0.1").unwrap_err();
        assert_eq!(
            error.message(),
            format!(
                "dependency `lucide = \"0.1\"`: no `lucide` in the registry at {}. Add one with \
                 `vilan registry add <directory or URL>`",
                scratch.root().display()
            )
        );
        assert!(!error.is_unfetched(), "a miss is broken, not unfetched");
    }

    #[test]
    fn a_miss_with_only_other_versions_lists_them() {
        let scratch = Scratch::new("miss-other");
        scratch.add("lucide", "0.2.0");
        scratch.add("lucide", "1.0.0");
        let error = scratch.resolve("lucide", "0.1").unwrap_err();
        assert_eq!(
            error.message(),
            format!(
                "dependency `lucide = \"0.1\"`: no version 0.1.x of `lucide` in the registry \
                 at {} (it has 0.2.0, 1.0.0). Add one with `vilan registry add <directory or URL>`",
                scratch.root().display()
            )
        );
        let exact = scratch.resolve("lucide", "0.2.1").unwrap_err();
        assert!(
            exact.message().contains("no version 0.2.1 of `lucide`"),
            "{exact}"
        );
        let major = scratch.resolve("lucide", "2").unwrap_err();
        assert!(
            major.message().contains("no version 2.x.y of `lucide`"),
            "{major}"
        );
    }

    #[test]
    fn a_directory_that_is_not_the_library_its_path_says_is_reported() {
        let scratch = Scratch::new("impostor");
        let entry = scratch.add("shapes", "0.1.0");
        // Planted by hand: the manifest says another version.
        std::fs::write(
            entry.join("vilan.toml"),
            "[library]\nname = \"shapes\"\nversion = \"0.1.1\"\n",
        )
        .unwrap();
        let error = scratch.resolve("shapes", "0.1").unwrap_err();
        assert!(
            error
                .message()
                .contains("is not the library its place in the registry says")
                && error.message().contains("declares `shapes` 0.1.1")
                && error
                    .message()
                    .contains("vilan registry remove shapes 0.1.0"),
            "{error}"
        );
        // ...and another name.
        std::fs::write(
            entry.join("vilan.toml"),
            "[library]\nname = \"circles\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let error = scratch.resolve("shapes", "0.1").unwrap_err();
        assert!(
            error.message().contains("declares `circles` 0.1.0"),
            "{error}"
        );
        // ...and not a library at all.
        std::fs::write(entry.join("vilan.toml"), "[package]\nname = \"shapes\"\n").unwrap();
        let error = scratch.resolve("shapes", "0.1").unwrap_err();
        assert!(error.message().contains("not a `[library]`"), "{error}");
    }

    #[test]
    fn a_name_that_is_not_a_version_is_not_a_candidate() {
        let scratch = Scratch::new("stray");
        scratch.add("shapes", "0.1.0");
        std::fs::create_dir_all(scratch.root().join("shapes/0.1")).unwrap();
        std::fs::create_dir_all(scratch.root().join("shapes/latest")).unwrap();
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "*").unwrap()),
            "0.1.0"
        );
    }

    // ── links ──

    #[test]
    fn a_matching_link_is_taken_ahead_of_the_copies() {
        static HEARD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn hear(line: &str) {
            HEARD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line.to_string());
        }
        let scratch = Scratch::new("link-match");
        scratch.add("shapes", "0.1.0");
        scratch.add("shapes", "0.1.5");
        let working = scratch.library("work/shapes", "shapes", Some("0.1.2"), "working copy");
        let linked = link(&scratch.root(), &working).unwrap();
        assert_eq!(linked.name, "shapes");
        let resolved = resolve(
            &scratch.root(),
            "shapes",
            "0.1",
            &Requirement::parse("0.1").unwrap(),
            Some(hear),
        )
        .unwrap();
        assert_eq!(
            crate::util::canonical_path(&resolved),
            crate::util::canonical_path(&working),
            "the link wins over the higher copy: using it is why it was linked"
        );
        let heard = HEARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].contains("using the link to"), "{heard:?}");
        assert!(heard[0].contains("(0.1.0, 0.1.5)"), "{heard:?}");
    }

    #[test]
    fn a_link_that_does_not_match_is_passed_over_with_a_line() {
        static HEARD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn hear(line: &str) {
            HEARD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line.to_string());
        }
        let scratch = Scratch::new("link-miss");
        scratch.add("shapes", "0.1.0");
        let working = scratch.library("work/shapes", "shapes", Some("0.2.0"), "working copy");
        link(&scratch.root(), &working).unwrap();
        let resolved = resolve(
            &scratch.root(),
            "shapes",
            "0.1",
            &Requirement::parse("0.1").unwrap(),
            Some(hear),
        )
        .unwrap();
        assert_eq!(resolved_version(&resolved), "0.1.0");
        let heard = HEARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(
            heard[0].contains("passed over the link to")
                && heard[0].contains("it is at 0.2.0, which `0.1` does not match"),
            "{heard:?}"
        );
        // With no copy to fall back on, the miss names the link too.
        let error = scratch.resolve("shapes", "0.3").unwrap_err();
        assert!(
            error.message().contains("(it has 0.1.0, a link at 0.2.0)"),
            "{error}"
        );
    }

    #[test]
    fn a_link_whose_directory_is_gone_is_an_error_not_a_fall_back() {
        let scratch = Scratch::new("link-gone");
        scratch.add("shapes", "0.1.0");
        let working = scratch.library("work/shapes", "shapes", Some("0.1.2"), "working copy");
        link(&scratch.root(), &working).unwrap();
        std::fs::remove_dir_all(&working).unwrap();
        let error = scratch.resolve("shapes", "0.1").unwrap_err();
        assert!(
            error.message().contains("which is gone")
                && error
                    .message()
                    .contains("vilan registry link --remove shapes"),
            "{error}"
        );
    }

    #[test]
    fn a_link_reads_the_version_at_the_time_of_the_build() {
        let scratch = Scratch::new("link-reread");
        let working = scratch.library("work/shapes", "shapes", Some("0.1.0"), "working copy");
        link(&scratch.root(), &working).unwrap();
        assert!(scratch.resolve("shapes", "0.1").is_ok());
        std::fs::write(
            working.join("vilan.toml"),
            "[library]\nname = \"shapes\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        assert!(
            scratch.resolve("shapes", "0.1").is_err(),
            "the bump moved it out"
        );
        assert!(scratch.resolve("shapes", "0.2").is_ok());
    }

    #[test]
    fn a_link_with_a_relative_path_is_refused() {
        let scratch = Scratch::new("link-relative");
        std::fs::create_dir_all(scratch.root().join("shapes")).unwrap();
        std::fs::write(scratch.root().join("shapes/.link"), "work/shapes\n").unwrap();
        let error = scratch.resolve("shapes", "0.1").unwrap_err();
        assert!(error.message().contains("not an absolute path"), "{error}");
    }

    #[test]
    fn link_remove_takes_only_the_pointer() {
        let scratch = Scratch::new("unlink");
        let copy = scratch.add("shapes", "0.1.0");
        let working = scratch.library("work/shapes", "shapes", Some("0.1.2"), "working copy");
        link(&scratch.root(), &working).unwrap();
        let target = unlink(&scratch.root(), "shapes").unwrap();
        assert_eq!(target, crate::util::canonical_path(&working));
        assert!(copy.is_dir(), "the copies stay");
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0.1").unwrap()),
            "0.1.0"
        );
        let error = unlink(&scratch.root(), "shapes").unwrap_err();
        assert!(error.contains("`shapes` has no link"), "{error}");
    }

    #[test]
    fn link_refuses_a_library_with_no_version() {
        let scratch = Scratch::new("link-unversioned");
        let working = scratch.library("work/shapes", "shapes", None, "working copy");
        let error = link(&scratch.root(), &working).unwrap_err();
        assert!(error.contains("declares no `version`"), "{error}");
    }

    /// The owner's link points through the WSL share; on Windows that is a UNC
    /// path, and a drive path is the other absolute form.
    #[cfg(windows)]
    #[test]
    fn a_unc_or_drive_link_target_is_absolute_on_windows() {
        assert!(is_absolute_link_target(Path::new(
            r"\\wsl.localhost\Ubuntu\home\someone\packages\lucide"
        )));
        assert!(is_absolute_link_target(Path::new(r"C:\packages\lucide")));
        assert!(!is_absolute_link_target(Path::new(r"\packages\lucide")));
        assert!(!is_absolute_link_target(Path::new(r"packages\lucide")));
    }

    /// A UNC link file round-trips: what `read_link` returns is the share path
    /// as written, with no verbatim prefix and no trailing newline.
    #[cfg(windows)]
    #[test]
    fn a_unc_link_file_reads_back_as_the_share_path() {
        let scratch = Scratch::new("link-unc");
        let package = scratch.root().join("lucide");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join(LINK_FILE),
            "\\\\wsl.localhost\\Ubuntu\\home\\someone\\lucide\r\n",
        )
        .unwrap();
        assert_eq!(
            read_link(&package).unwrap(),
            Some(PathBuf::from(r"\\wsl.localhost\Ubuntu\home\someone\lucide"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_link_target_must_start_at_the_root() {
        assert!(is_absolute_link_target(Path::new("/srv/packages/lucide")));
        assert!(!is_absolute_link_target(Path::new("packages/lucide")));
        assert!(!is_absolute_link_target(Path::new("")));
    }

    // ── add, remove, list ──

    #[test]
    fn add_copies_the_tree_and_records_its_source() {
        let scratch = Scratch::new("add");
        let tree = scratch.library("trees/shapes", "shapes", Some("0.1.0"), "first");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::write(tree.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let added = add_directory(&scratch.root(), &tree).unwrap();
        assert_eq!(added.outcome, AddOutcome::Added);
        let entry = version_dir(&scratch.root(), "shapes", &added.version);
        assert!(entry.join("src/lib.vl").is_file());
        assert!(
            !entry.join(".git").exists(),
            "a repository's .git is not the library"
        );
        assert_eq!(
            read_source(&scratch.root(), "shapes", &added.version),
            Some(Source::Directory {
                directory: crate::util::canonical_path(&tree)
            })
        );
        let record =
            std::fs::read_to_string(scratch.root().join("shapes/0.1.0.source.toml")).unwrap();
        assert!(record.starts_with("kind = \"directory\"\n"), "{record}");
    }

    #[test]
    fn add_refuses_what_is_not_a_versioned_library() {
        let scratch = Scratch::new("add-refuse");
        let unversioned = scratch.library("trees/plain", "plain", None, "x");
        let error = add_directory(&scratch.root(), &unversioned).unwrap_err();
        assert!(
            error.contains("is the library `plain` but declares no `version`"),
            "{error}"
        );
        let application = scratch.base.join("trees/app");
        std::fs::create_dir_all(&application).unwrap();
        std::fs::write(
            application.join("vilan.toml"),
            "[package]\nname = \"app\"\n",
        )
        .unwrap();
        let error = add_directory(&scratch.root(), &application).unwrap_err();
        assert!(
            error.contains("declares a `[package]`, not a `[library]`"),
            "{error}"
        );
        let empty = scratch.base.join("trees/empty");
        std::fs::create_dir_all(&empty).unwrap();
        let error = add_directory(&scratch.root(), &empty).unwrap_err();
        assert!(error.contains("has no `vilan.toml`"), "{error}");
        let bad_version = scratch.library("trees/bad", "bad", Some("0.1"), "x");
        let error = add_directory(&scratch.root(), &bad_version).unwrap_err();
        assert!(error.contains("has an invalid `vilan.toml`"), "{error}");
        let error = add_directory(&scratch.root(), &scratch.base.join("nowhere")).unwrap_err();
        assert!(error.contains("is not a directory"), "{error}");
        assert!(list(&scratch.root()).is_empty(), "no refusal left an entry");
    }

    #[test]
    fn a_second_add_of_the_same_directory_refreshes_it() {
        let scratch = Scratch::new("refresh");
        let tree = scratch.library("trees/shapes", "shapes", Some("0.1.0"), "first");
        add_directory(&scratch.root(), &tree).unwrap();
        std::fs::write(
            tree.join("src/lib.vl"),
            "export fun marker(): str { \"second\" }\n",
        )
        .unwrap();
        let again = add_directory(&scratch.root(), &tree).unwrap();
        assert_eq!(again.outcome, AddOutcome::Refreshed);
        let copied =
            std::fs::read_to_string(scratch.root().join("shapes/0.1.0/src/lib.vl")).unwrap();
        assert!(copied.contains("second"), "{copied}");
        let leftovers: Vec<_> = std::fs::read_dir(scratch.root().join("shapes"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(STAGING_PREFIX))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_second_add_of_a_different_directory_refuses() {
        let scratch = Scratch::new("refuse-other");
        let first = scratch.library("trees/one", "shapes", Some("0.1.0"), "one");
        let second = scratch.library("trees/two", "shapes", Some("0.1.0"), "two");
        add_directory(&scratch.root(), &first).unwrap();
        let error = add_directory(&scratch.root(), &second).unwrap_err();
        assert!(
            error.contains("already has `shapes` 0.1.0 with a different tree")
                && error.contains("it came from directory")
                && error.contains("vilan registry remove shapes 0.1.0"),
            "{error}"
        );
        let kept = std::fs::read_to_string(scratch.root().join("shapes/0.1.0/src/lib.vl")).unwrap();
        assert!(kept.contains("one"), "the first entry stays: {kept}");
    }

    #[test]
    fn a_different_directory_with_the_same_tree_changes_nothing() {
        let scratch = Scratch::new("same-tree");
        let first = scratch.library("trees/one", "shapes", Some("0.1.0"), "same");
        let second = scratch.library("trees/two", "shapes", Some("0.1.0"), "same");
        add_directory(&scratch.root(), &first).unwrap();
        let again = add_directory(&scratch.root(), &second).unwrap();
        assert_eq!(again.outcome, AddOutcome::Unchanged);
        assert_eq!(
            read_source(&scratch.root(), "shapes", &again.version),
            Some(Source::Directory {
                directory: crate::util::canonical_path(&first)
            }),
            "the record still names the first source"
        );
    }

    #[test]
    fn a_crash_between_staging_and_rename_leaves_no_entry() {
        let scratch = Scratch::new("crash");
        let tree = scratch.library("trees/shapes", "shapes", Some("0.1.0"), "first");
        let version = Version::parse("0.1.0").unwrap();
        // The first half of an add, and then nothing: the process died.
        let staging = stage(&scratch.root(), &tree, "shapes", &version).unwrap();
        assert!(
            staging.join("vilan.toml").is_file(),
            "the copy is complete in staging"
        );
        assert!(
            !version_dir(&scratch.root(), "shapes", &version).exists(),
            "no entry under the version's name"
        );
        let error = scratch.resolve("shapes", "0.1").unwrap_err();
        assert!(
            error.message().contains("no `shapes` in the registry"),
            "{error}"
        );
        assert!(
            list(&scratch.root()).is_empty(),
            "list shows no half package"
        );
        // ...and the next add completes normally beside the leftover.
        let added = add_directory(&scratch.root(), &tree).unwrap();
        assert_eq!(added.outcome, AddOutcome::Added);
        assert_eq!(
            resolved_version(&scratch.resolve("shapes", "0.1").unwrap()),
            "0.1.0"
        );
    }

    #[test]
    fn add_refuses_a_directory_that_holds_the_registry() {
        let scratch = Scratch::new("add-into-itself");
        let tree = scratch.library("trees/shapes", "shapes", Some("0.1.0"), "first");
        let error = add_directory(&tree.join("registry"), &tree).unwrap_err();
        assert!(error.contains("copy the registry into itself"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn add_refuses_a_symbolic_link_to_a_directory() {
        let scratch = Scratch::new("add-symlink");
        let tree = scratch.library("trees/shapes", "shapes", Some("0.1.0"), "first");
        std::os::unix::fs::symlink(&scratch.base, tree.join("src/outside")).unwrap();
        let error = add_directory(&scratch.root(), &tree).unwrap_err();
        assert!(
            error.contains("is a symbolic link to a directory"),
            "{error}"
        );
        assert!(list(&scratch.root()).is_empty());
    }

    #[test]
    fn remove_takes_one_version_or_the_whole_package() {
        let scratch = Scratch::new("remove");
        scratch.add("shapes", "0.1.0");
        scratch.add("shapes", "0.2.0");
        let working = scratch.library("work/shapes", "shapes", Some("0.3.0"), "working copy");
        link(&scratch.root(), &working).unwrap();
        let removed = remove(&scratch.root(), "shapes", Some("0.1.0")).unwrap();
        assert_eq!(removed.versions, vec![Version::parse("0.1.0").unwrap()]);
        assert!(!scratch.root().join("shapes/0.1.0").exists());
        assert!(!scratch.root().join("shapes/0.1.0.source.toml").exists());
        let error = remove(&scratch.root(), "shapes", Some("0.1.0")).unwrap_err();
        assert!(
            error.contains("there is no `shapes` 0.1.0") && error.contains("it has 0.2.0"),
            "{error}"
        );
        let error = remove(&scratch.root(), "shapes", Some("latest")).unwrap_err();
        assert!(error.contains("`latest` is not a version"), "{error}");
        let removed = remove(&scratch.root(), "shapes", None).unwrap();
        assert_eq!(removed.versions, vec![Version::parse("0.2.0").unwrap()]);
        assert_eq!(removed.link, Some(crate::util::canonical_path(&working)));
        assert!(!scratch.root().join("shapes").exists());
        assert!(working.is_dir(), "a linked directory is never touched");
        let error = remove(&scratch.root(), "shapes", None).unwrap_err();
        assert!(error.contains("there is no `shapes`"), "{error}");
        let error = remove(&scratch.root(), "..", None).unwrap_err();
        assert!(error.contains("there is no `..`"), "{error}");
    }

    #[test]
    fn list_shows_versions_sources_and_links() {
        let scratch = Scratch::new("list");
        scratch.add("shapes", "0.1.0");
        let working = scratch.library("work/circles", "circles", Some("1.2.3"), "x");
        link(&scratch.root(), &working).unwrap();
        let listing = list(&scratch.root());
        assert_eq!(listing.len(), 2);
        assert_eq!(listing[0].name, "circles");
        assert!(listing[0].versions.is_empty());
        let (target, state) = listing[0].link.as_ref().unwrap();
        assert_eq!(target, &crate::util::canonical_path(&working));
        assert_eq!(state, &Ok(Version::parse("1.2.3").unwrap()));
        assert_eq!(listing[1].name, "shapes");
        assert!(matches!(
            listing[1].versions.as_slice(),
            [(version, Some(Source::Directory { .. }))] if version.to_string() == "0.1.0"
        ));
        assert!(list(&scratch.base.join("no-registry-here")).is_empty());
    }

    // ── the URL forms (S2): parsing only; fetching is the CLI suite's ──

    #[test]
    fn the_github_browser_form_reads_into_a_repository_and_a_tree() {
        let request = parse_url_argument(
            "https://github.com/vilan-lang/vilan/tree/main/vilan/packages/lucide",
        )
        .unwrap()
        .unwrap();
        assert_eq!(request.url, "https://github.com/vilan-lang/vilan");
        assert_eq!(
            request.point,
            GitRequestPoint::Tree("main/vilan/packages/lucide".to_string())
        );
    }

    #[test]
    fn a_github_url_with_no_tree_is_the_root_at_the_default_branch() {
        for url in [
            "https://github.com/vilan-lang/vilan",
            "https://github.com/vilan-lang/vilan/",
            "https://github.com/vilan-lang/vilan.git",
            "https://GitHub.com/vilan-lang/vilan.git/",
        ] {
            let request = parse_url_argument(url).unwrap().unwrap();
            assert_eq!(
                crate::git_dep::normalize_url(&request.url),
                "https://github.com/vilan-lang/vilan",
                "{url}"
            );
            assert_eq!(
                request.point,
                GitRequestPoint::Known(GitPoint::DefaultBranch),
                "{url}"
            );
            assert_eq!(request.dir, "");
        }
    }

    #[test]
    fn a_github_url_that_is_not_a_repository_page_is_refused() {
        for url in [
            "https://github.com/vilan-lang",
            "https://github.com/vilan-lang/vilan/blob/main/README.md",
            "https://github.com/vilan-lang/vilan/tree",
        ] {
            assert!(parse_url_argument(url).unwrap().is_err(), "{url}");
        }
    }

    #[test]
    fn any_other_url_is_a_repository_root() {
        for url in [
            "file:///srv/repos/shapes",
            "git@example.com:org/shapes.git",
            "https://example.com/org/shapes/tree/main/x",
        ] {
            let request = parse_url_argument(url).unwrap().unwrap();
            assert_eq!(request.url, url);
            assert_eq!(
                request.point,
                GitRequestPoint::Known(GitPoint::DefaultBranch)
            );
        }
    }

    #[test]
    fn a_path_is_not_a_url() {
        for path in [
            "vilan/packages/lucide",
            "/srv/lucide",
            r"C:\packages\lucide",
            "./a@b:c",
        ] {
            assert!(parse_url_argument(path).is_none(), "{path}");
        }
    }

    #[test]
    fn a_ref_with_a_slash_is_split_on_the_longest_ref() {
        let refs = vec![
            "HEAD".to_string(),
            "refs/heads/main".to_string(),
            "refs/heads/release".to_string(),
            "refs/heads/release/0.58".to_string(),
            "refs/tags/v1.0.0".to_string(),
        ];
        assert_eq!(
            split_tree_path("release/0.58/vilan/packages/lucide", &refs).unwrap(),
            (
                GitPoint::Branch("release/0.58".to_string()),
                "vilan/packages/lucide".to_string()
            ),
            "the longer branch wins over `release`"
        );
        assert_eq!(
            split_tree_path("release/x", &refs).unwrap(),
            (GitPoint::Branch("release".to_string()), "x".to_string())
        );
        assert_eq!(
            split_tree_path("v1.0.0/lib", &refs).unwrap(),
            (GitPoint::Tag("v1.0.0".to_string()), "lib".to_string())
        );
        assert_eq!(
            split_tree_path("main", &refs).unwrap(),
            (GitPoint::Branch("main".to_string()), String::new())
        );
        assert_eq!(
            split_tree_path("0123456789abcdef/lib", &refs).unwrap(),
            (
                GitPoint::Rev("0123456789abcdef".to_string()),
                "lib".to_string()
            )
        );
        let error = split_tree_path("nope/lib", &refs).unwrap_err();
        assert!(
            error.contains("no branch or tag of the repository starts `nope/lib`"),
            "{error}"
        );
    }

    #[test]
    fn an_option_shaped_ref_or_a_climbing_directory_is_refused() {
        assert!(check_request(&GitPoint::Branch("--upload-pack=touch".to_string()), "").is_err());
        assert!(check_request(&GitPoint::Tag("-x".to_string()), "").is_err());
        assert!(check_request(&GitPoint::Rev("main".to_string()), "").is_err());
        assert!(check_request(&GitPoint::DefaultBranch, "../outside").is_err());
        assert!(check_request(&GitPoint::DefaultBranch, "/etc").is_err());
        assert!(check_request(&GitPoint::DefaultBranch, r"a\..\b").is_err());
        assert!(
            check_request(
                &GitPoint::Branch("release/0.58".to_string()),
                "vilan/packages/lucide"
            )
            .is_ok()
        );
        assert!(check_request(&GitPoint::DefaultBranch, "").is_ok());
    }

    #[test]
    fn the_same_repository_with_or_without_git_is_one_source() {
        let one = Source::Git {
            url: "https://github.com/vilan-lang/vilan".to_string(),
            commit: "a".repeat(40),
            dir: "vilan/packages/lucide".to_string(),
        };
        let suffixed = Source::Git {
            url: "https://github.com/vilan-lang/vilan.git/".to_string(),
            commit: "b".repeat(40),
            dir: "vilan/packages/lucide".to_string(),
        };
        let elsewhere = Source::Git {
            url: "https://github.com/vilan-lang/vilan".to_string(),
            commit: "a".repeat(40),
            dir: "vilan/packages/other".to_string(),
        };
        assert!(
            one.same_origin(&suffixed),
            "R8: the `.git` suffix is optional"
        );
        assert!(
            !one.same_origin(&elsewhere),
            "another directory is another source"
        );
    }

    #[test]
    fn a_source_record_round_trips() {
        for source in [
            Source::Directory {
                directory: PathBuf::from("/srv/lucide"),
            },
            Source::Git {
                url: "https://github.com/vilan-lang/vilan".to_string(),
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                dir: "vilan/packages/lucide".to_string(),
            },
            Source::Toolchain {
                toolchain: "0.59.0".to_string(),
            },
        ] {
            let text = toml::to_string(&SourceRecord::of(&source)).unwrap();
            let read: SourceRecord = toml::from_str(&text).unwrap();
            assert_eq!(read.source(), Some(source), "{text}");
        }
    }
}
