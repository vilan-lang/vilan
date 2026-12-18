//! The JavaScript dev host of GPU apps, from the command line's side
//! (gfx-dev-host.md, slice S4): where its node addon is, and how
//! `vilan run --watch` ends a GPU app and keeps its windows' places across a
//! restart.
//!
//! # The addon
//!
//! The addon is a library built from `crates/vilan-rt-gfx-node`, and a
//! toolchain ships it beside its binaries (slice S5). [`locate_addon`] looks
//! beside the running `vilan`, for the versioned name first
//! (`libvilan_rt_gfx_node-0.58.0.so`) and then the plain one cargo writes
//! (`libvilan_rt_gfx_node.so`; `.dll` without the `lib` on Windows, `.dylib`
//! on macOS). [`ADDON_OVERRIDE`] names another file, for a source checkout and
//! for the tests. Nothing here ever builds it: a missing addon is a message
//! that says how to get one.
//!
//! # The watcher's side
//!
//! A GPU app must close its windows itself when a round ends it: a process
//! killed with a window open leaves the window system to clean up after it,
//! and on Windows a process that exits with one open crashed (the paper's
//! rule 4). It must also say where its windows are, so the next round can
//! open them there. Both go over one connection on the loopback interface
//! ([`Session`]), the same on every system: Windows has no SIGTERM to ask
//! with. The program's loader connects to it when the addon loads
//! (`loader.cjs`); a program that never loads the addon never connects, and
//! is ended as any other `--watch` round's program is.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::job::ManagedChild;

/// The environment variable that names the addon to load instead of the one
/// beside `vilan`: for a source checkout, whose `cargo build` writes it into
/// a target directory, and for the tests.
pub const ADDON_OVERRIDE: &str = "VILAN_GFX_NODE_ADDON";

/// The toolchain's version, which the addon's must equal.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The addon's file name as cargo writes it, split around where a version
/// goes: `(stem, extension)`.
fn addon_name() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("vilan_rt_gfx_node", "dll")
    } else if cfg!(target_os = "macos") {
        ("libvilan_rt_gfx_node", "dylib")
    } else {
        ("libvilan_rt_gfx_node", "so")
    }
}

/// The addon this `vilan` runs GPU apps on, or why there is none: a message
/// that says what was looked for, what was found, and what to do.
pub fn locate_addon() -> Result<PathBuf, String> {
    if let Some(named) = std::env::var_os(ADDON_OVERRIDE).filter(|named| !named.is_empty()) {
        let named = PathBuf::from(named);
        return if named.is_file() {
            Ok(std::fs::canonicalize(&named).unwrap_or(named))
        } else {
            Err(format!(
                "`{ADDON_OVERRIDE}` names {}, and there is no file there: point it at the dev \
                 host's addon (`cargo build --manifest-path crates/vilan-rt-gfx-node/Cargo.toml` \
                 writes it), or unset it to use the one beside `vilan`",
                named.display()
            ))
        };
    }
    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("cannot find where this `vilan` is: {error}"))?;
    let directory = executable.parent().unwrap_or(Path::new("."));
    locate_beside(directory)
}

/// This toolchain's addon in `directory`, if it is there: the versioned name
/// first, then the plain one. What [`locate_addon`] finds beside `vilan`, and
/// what `vilan upgrade` checks before it fetches one (S5).
pub fn addon_beside(directory: &Path) -> Option<PathBuf> {
    let (stem, extension) = addon_name();
    [
        directory.join(format!("{stem}-{VERSION}.{extension}")),
        directory.join(format!("{stem}.{extension}")),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// [`locate_addon`]'s search of one directory.
fn locate_beside(directory: &Path) -> Result<PathBuf, String> {
    if let Some(found) = addon_beside(directory) {
        return Ok(found);
    }
    let (stem, extension) = addon_name();
    let versioned = directory.join(format!("{stem}-{VERSION}.{extension}"));
    let plain = directory.join(format!("{stem}.{extension}"));
    // Another toolchain's addon, by its versioned name.
    let others: Vec<String> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let version = name
                .strip_prefix(&format!("{stem}-"))?
                .strip_suffix(&format!(".{extension}"))?
                .to_string();
            Some(version)
        })
        .collect();
    if !others.is_empty() {
        return Err(format!(
            "the JavaScript dev host needs the node addon of vilan {VERSION}, and {} holds \
             the one of vilan {}: they must come from the same toolchain. Install this \
             toolchain's addon beside it as {}, or point `{ADDON_OVERRIDE}` at one",
            directory.display(),
            others.join(", "),
            versioned.display()
        ));
    }
    Err(format!(
        "the JavaScript dev host runs GPU apps through a node addon, and this toolchain has \
         none: looked for {} and {} beside `vilan`. An installed toolchain gets it from \
         `vilan upgrade` or by re-running the installer, which put it beside `vilan`. From a \
         source checkout, `scripts/install-dev.sh` installs it beside the binaries it \
         installs, or build it with `cargo build --release --manifest-path \
         crates/vilan-rt-gfx-node/Cargo.toml` and point `{ADDON_OVERRIDE}` at the library it \
         writes. Or run the app natively: `vilan run --backend rust`, without `--watch` or \
         `--inspect`",
        versioned.display(),
        plain.display()
    ))
}

/// The connection `--watch` keeps with the GPU apps it runs, for a session.
pub struct Session {
    listener: TcpListener,
    token: String,
    /// Each linked program's connection, by its process id.
    links: Vec<(u32, BufReader<TcpStream>)>,
    /// The places the last ended program's windows had, for the next.
    places: Option<String>,
}

/// How long a stopped program has to answer and end before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

impl Session {
    /// Listens on the loopback interface, on a port the system picks.
    pub fn start() -> std::io::Result<Session> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        Ok(Session {
            listener,
            token: token(port),
            links: Vec::new(),
            places: None,
        })
    }

    /// The environment of the next program: the connection, and the places
    /// it is to open its windows at (taken: they serve one round).
    pub fn environment(&mut self) -> Vec<(&'static str, String)> {
        let mut environment = Vec::new();
        if let Ok(address) = self.listener.local_addr() {
            environment.push((
                "VILAN_DEV_HOST_CONTROL",
                format!("{} {}", address.port(), self.token),
            ));
        }
        if let Some(places) = self.places.take() {
            environment.push(("VILAN_DEV_HOST_PLACES", places));
        }
        environment
    }

    /// Whether `child` is a GPU app on the dev host: alive, and linked.
    pub fn linked(&mut self, child: &mut ManagedChild) -> bool {
        self.accept_waiting();
        let pid = child.id();
        if !matches!(child.try_wait(), Ok(None)) {
            // It ended by itself (its last window closed by hand): its link
            // has nothing more to say.
            self.links.retain(|(linked, _)| *linked != pid);
            return false;
        }
        self.links.iter().any(|(linked, _)| *linked == pid)
    }

    /// Takes every connection waiting, keeping those that say this
    /// session's token.
    fn accept_waiting(&mut self) {
        while let Ok((stream, _)) = self.listener.accept() {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream);
            let mut hello = String::new();
            if reader.read_line(&mut hello).is_err() {
                continue;
            }
            let mut words = hello.split_whitespace();
            if words.next() != Some("hello") || words.next() != Some(self.token.as_str()) {
                continue;
            }
            if let Some(pid) = words.next().and_then(|pid| pid.parse().ok()) {
                self.links.push((pid, reader));
            }
        }
    }

    /// Ends a linked program: asks it to stop, keeps the places it answers
    /// for the next round, and waits for it to end, killing it only when it
    /// has not within [`STOP_GRACE`]. Answers whether it had to be killed.
    pub fn stop(&mut self, child: &mut ManagedChild) -> bool {
        self.accept_waiting();
        let pid = child.id();
        let link = self
            .links
            .iter()
            .position(|(linked, _)| *linked == pid)
            .map(|at| self.links.remove(at));
        let deadline = Instant::now() + STOP_GRACE;
        if let Some((_, mut reader)) = link {
            let _ = reader.get_mut().write_all(b"stop\n");
            let _ = reader.get_mut().set_read_timeout(Some(STOP_GRACE));
            let mut places = String::new();
            let mut line = String::new();
            let answered = loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break false,
                    Ok(_) if line.trim_end() == "end" => break true,
                    Ok(_) => places.push_str(&line),
                }
            };
            if answered && !places.is_empty() {
                self.places = Some(places);
            }
        }
        // Linked programs that ended by themselves have nothing to answer.
        self.links.retain(|(linked, _)| *linked != pid);
        loop {
            if !matches!(child.try_wait(), Ok(None)) {
                return false;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A token the program must say back, so a stray connection to the port is
/// not taken for it: not a secret against this machine's own users, who can
/// read the program's environment.
fn token(port: u16) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(port.to_le_bytes());
    if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.update(now.as_nanos().to_le_bytes());
    }
    hasher
        .finalize()
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("vilan-dev-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        directory
    }

    #[test]
    fn the_versioned_addon_wins_over_the_plain_one() {
        let directory = scratch("versioned");
        let (stem, extension) = addon_name();
        let plain = directory.join(format!("{stem}.{extension}"));
        std::fs::write(&plain, b"").expect("write");
        assert_eq!(locate_beside(&directory), Ok(plain));
        let versioned = directory.join(format!("{stem}-{VERSION}.{extension}"));
        std::fs::write(&versioned, b"").expect("write");
        assert_eq!(locate_beside(&directory), Ok(versioned));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn another_versions_addon_is_named_with_both_versions() {
        let directory = scratch("other");
        let (stem, extension) = addon_name();
        std::fs::write(directory.join(format!("{stem}-0.1.0.{extension}")), b"").expect("write");
        let message = locate_beside(&directory).expect_err("refused");
        assert!(
            message.contains(&format!("needs the node addon of vilan {VERSION}"))
                && message.contains("holds the one of vilan 0.1.0"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_missing_addon_says_where_it_looked_and_what_to_do() {
        let directory = scratch("missing");
        let message = locate_beside(&directory).expect_err("refused");
        assert!(
            message.contains("this toolchain has none: looked for")
                && message.contains(ADDON_OVERRIDE)
                && message.contains("`vilan upgrade` or by re-running the installer")
                && message.contains("`scripts/install-dev.sh` installs it")
                && message.contains("`vilan run --backend rust`"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}
