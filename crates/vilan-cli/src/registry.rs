//! `vilan registry` — the local package registry's commands (proposal
//! `local-registry.md` §5, ruling R5): `add` (from a directory, a repository
//! URL, or `--git`), `link`, `list`, `remove`.
//!
//! The registry itself — its layout, resolution, the staging-then-rename
//! writes, the provenance records — is `vilan_core::registry`; this module
//! reads the command line, picks the root (`~/.vilan/registry`, or
//! `VILAN_REGISTRY`), and prints. Only `add` from a URL reaches the network.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Subcommand;
use vilan_core::registry::{self, AddOutcome, Added, GitPoint, GitRequest, GitRequestPoint};

use crate::paint;
use crate::report_error;

#[derive(Subcommand)]
pub enum RegistryCommand {
    /// Copy a library into the registry under the name and `version` its
    /// `[library]` gives: from a directory, from a repository URL (the GitHub
    /// form `https://github.com/<owner>/<repo>/tree/<ref>/<directory>`
    /// included), or with `--git`. A URL's ref is resolved to one commit, now;
    /// running the same add again takes the ref's new commit.
    Add {
        /// A library directory, or a repository URL.
        #[arg(required_unless_present = "git", conflicts_with = "git")]
        source: Option<String>,
        /// The repository to copy from (`.git` suffix optional).
        #[arg(long, value_name = "URL")]
        git: Option<String>,
        /// The tag to copy at.
        #[arg(long, requires = "git", conflicts_with_all = ["rev", "branch"])]
        tag: Option<String>,
        /// The commit to copy at.
        #[arg(long, requires = "git", conflicts_with = "branch")]
        rev: Option<String>,
        /// The branch whose current commit to copy at. Omitted, with no
        /// `--tag` or `--rev`: the repository's default branch.
        #[arg(long, requires = "git")]
        branch: Option<String>,
        /// The library's directory inside the repository. Omitted: its root.
        #[arg(long, requires = "git", value_name = "DIRECTORY")]
        dir: Option<String>,
    },
    /// Point the registry at a library directory that stays where it is: a
    /// build takes it, at the version its manifest states then, ahead of the
    /// registry's copies.
    Link {
        /// The library directory to link.
        #[arg(required_unless_present = "remove", conflicts_with = "remove")]
        directory: Option<PathBuf>,
        /// Take a package's link away instead (its copies stay).
        #[arg(long, value_name = "NAME")]
        remove: Option<String>,
    },
    /// Print each package, its versions and where each came from, and its link.
    List,
    /// Remove one version of a package, or the whole package and its link.
    Remove {
        /// The package's name.
        name: String,
        /// The version to remove. Omitted: every version, and the link.
        version: Option<String>,
    },
}

/// Runs one `vilan registry` command against the registry this process
/// resolves to.
pub fn run(command: RegistryCommand) -> ExitCode {
    let root = vilan_embedded::default_registry_root();
    let outcome = match command {
        RegistryCommand::Add {
            source,
            git,
            tag,
            rev,
            branch,
            dir,
        } => match git {
            Some(url) => add_git(&root, flag_request(url, tag, rev, branch, dir)),
            None => add(
                &root,
                &source.expect("clap requires a source without `--git`"),
            ),
        },
        RegistryCommand::Link { directory, remove } => match (directory, remove) {
            (_, Some(name)) => unlink(&root, &name),
            (Some(directory), None) => link(&root, &directory),
            (None, None) => unreachable!("clap requires a directory without `--remove`"),
        },
        RegistryCommand::List => {
            list(&root);
            Ok(())
        }
        RegistryCommand::Remove { name, version } => remove(&root, &name, version.as_deref()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => report_error(&message),
    }
}

/// `--git <url> [--tag T | --rev R | --branch B] [--dir D]` as a request.
fn flag_request(
    url: String,
    tag: Option<String>,
    rev: Option<String>,
    branch: Option<String>,
    dir: Option<String>,
) -> GitRequest {
    let point = match (tag, rev, branch) {
        (Some(tag), _, _) => GitPoint::Tag(tag),
        (_, Some(rev), _) => GitPoint::Rev(rev),
        (_, _, Some(branch)) => GitPoint::Branch(branch),
        (None, None, None) => GitPoint::DefaultBranch,
    };
    GitRequest {
        url,
        point: GitRequestPoint::Known(point),
        dir: dir.unwrap_or_default(),
    }
}

/// `vilan registry add <directory or URL>`.
fn add(root: &Path, argument: &str) -> Result<(), String> {
    if let Some(request) = registry::parse_url_argument(argument) {
        return add_git(root, request?);
    }
    let added = registry::add_directory(root, Path::new(argument))?;
    println!("{}", added_line(root, &added, None));
    Ok(())
}

/// An add from a repository: the one command that reaches the network.
fn add_git(root: &Path, request: GitRequest) -> Result<(), String> {
    let added = registry::add_from_git(root, &request, Some(status_line))?;
    let from = if added.dir.is_empty() {
        format!("from {} at {}", added.url, added.commit)
    } else {
        format!("from {} at {}, `{}`", added.url, added.commit, added.dir)
    };
    println!("{}", added_line(root, &added.added, Some(&from)));
    Ok(())
}

/// The one line an add prints: what happened to which entry, and where it came
/// from when that is a commit (§6: the commit is printed at the add).
fn added_line(root: &Path, added: &Added, from: Option<&str>) -> String {
    let entry = format!("`{}` {}", added.name, added.version);
    let from = from.map(|from| format!(", {from}")).unwrap_or_default();
    match added.outcome {
        AddOutcome::Added => format!("added {entry} to the registry at {}{from}", root.display()),
        AddOutcome::Refreshed => format!(
            "refreshed {entry} in the registry at {}{from}",
            root.display()
        ),
        AddOutcome::Unchanged => format!(
            "{entry} is already in the registry at {} with this very tree, from another \
             source; nothing changed",
            root.display()
        ),
    }
}

/// The dim progress line before a fetch, as a git dependency's.
fn status_line(message: &str) {
    eprintln!("{}", paint::err(paint::Style::DIM, message));
}

/// `vilan registry link <directory>`.
fn link(root: &Path, directory: &Path) -> Result<(), String> {
    let linked = registry::link(root, directory)?;
    let replaced = linked
        .replaced
        .filter(|previous| *previous != linked.target)
        .map(|previous| format!(" (it pointed at {} before)", previous.display()))
        .unwrap_or_default();
    println!(
        "linked `{}` to {} (at {} now; a build reads its version again each time){replaced}",
        linked.name,
        linked.target.display(),
        linked.version
    );
    Ok(())
}

/// `vilan registry link --remove <name>`.
fn unlink(root: &Path, name: &str) -> Result<(), String> {
    let target = registry::unlink(root, name)?;
    println!("removed the link from `{name}` to {}", target.display());
    Ok(())
}

/// `vilan registry list`.
fn list(root: &Path) {
    let packages = registry::list(root);
    if packages.is_empty() {
        println!("the registry at {} is empty", root.display());
        return;
    }
    println!("the registry at {}:", root.display());
    for package in packages {
        println!("{}", package.name);
        for (version, source) in &package.versions {
            let source = source
                .as_ref()
                .map(registry::Source::describe)
                .unwrap_or_else(|| "no record of where it came from".to_string());
            println!("  {version}  {source}");
        }
        if let Some((target, state)) = &package.link {
            match state {
                Ok(version) => println!("  link   {} (at {version})", target.display()),
                Err(problem) => println!("  link   {} (broken: {problem})", target.display()),
            }
        }
    }
}

/// `vilan registry remove <name> [version]`.
fn remove(root: &Path, name: &str, version: Option<&str>) -> Result<(), String> {
    let removed = registry::remove(root, name, version)?;
    let versions = removed
        .versions
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let link = removed
        .link
        .map(|target| format!(" and its link to {}", target.display()))
        .unwrap_or_default();
    match (version, versions.is_empty()) {
        (Some(_), _) => println!("removed `{name}` {versions} from the registry"),
        (None, false) => println!("removed `{name}` ({versions}){link} from the registry"),
        (None, true) => println!("removed `{name}`{link} from the registry"),
    }
    Ok(())
}
