//! `--backend rust`: the native backend's build and run arms (tracker F1,
//! slice S1a; `proposal/native-apps.md` §5-S1).
//!
//! The compile is the ordinary one — same analysis, same post-passes, same
//! diagnostics — and only the emitter differs (`compile_to_js`'s one seam). What
//! is left is what this module does with the Rust source that comes out: write a
//! cargo project under `dist/native/<entry>/`, build it, and (for `run`) execute
//! the binary.
//!
//! **Debug by default, and the help says so** (Order 37's R8, `native-apps.md`
//! §8 Q8). rustc is the inner loop from here on: the paper's probe took 1.15 s
//! of user time to build ~700 lines in release, and a real program is orders
//! larger. A developer asking `vilan run --backend rust` is asking to see their
//! program run, not to see it optimised.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use vilan_core::{Backend, Platform};

use crate::{CompileGoal, ExitCode, RoundOutcome, Unit, compile_unit, paint};

/// R3's measurement, recorded by the emitter and read by the differential: how
/// many bindings the last emit boxed into a counted cell because a closure
/// captures them and something writes them.
///
/// A process-global because the number belongs to the COMPILE and is wanted by a
/// test harness that drives the binary, which has no other channel to read it
/// through; `VILAN_NATIVE_REPORT_BOXED=1` is what makes it print.
static BOXED_BINDINGS: AtomicUsize = AtomicUsize::new(0);

pub fn record_boxed_bindings(count: usize) {
    BOXED_BINDINGS.store(count, Ordering::Relaxed);
}

/// F31's measurement, on the same terms: the consumed place reads the last
/// emit COPIED, and the ones it moved because the read was a last use.
/// `VILAN_NATIVE_REPORT_COPIES=1` prints them, and it prints on the `--stdout`
/// path too — the census wants the numbers, not a linked binary.
static CONSUMED_COPIES: AtomicUsize = AtomicUsize::new(0);
static CONSUMED_COPIES_ELIDED: AtomicUsize = AtomicUsize::new(0);
/// F50: the copies a closure's capture prelude takes, which no consumed read
/// counts (`vilan_rust::Emitted::capture_copies`).
static CAPTURE_COPIES: AtomicUsize = AtomicUsize::new(0);

/// M199: the pattern subjects read out of a `Shared` cell the last emit copied
/// out whole, and the ones it borrowed in place
/// (`vilan_rust::Emitted::cell_read_copies`).
static CELL_READ_COPIES: AtomicUsize = AtomicUsize::new(0);
static CELL_READ_BORROWS: AtomicUsize = AtomicUsize::new(0);

pub fn record_cell_read_census(copied: usize, borrowed: usize) {
    CELL_READ_COPIES.store(copied, Ordering::Relaxed);
    CELL_READ_BORROWS.store(borrowed, Ordering::Relaxed);
}

pub fn record_copy_census(copied: usize, elided: usize, captured: usize) {
    CONSUMED_COPIES.store(copied, Ordering::Relaxed);
    CONSUMED_COPIES_ELIDED.store(elided, Ordering::Relaxed);
    CAPTURE_COPIES.store(captured, Ordering::Relaxed);
}

/// The one line both report paths print.
fn report_copy_census() {
    if std::env::var_os("VILAN_NATIVE_REPORT_COPIES").is_some() {
        println!(
            "vilan-native: consumed-copies={} elided={} capture-copies={} cell-read-copies={} \
             cell-read-borrows={}",
            CONSUMED_COPIES.load(Ordering::Relaxed),
            CONSUMED_COPIES_ELIDED.load(Ordering::Relaxed),
            CAPTURE_COPIES.load(Ordering::Relaxed),
            CELL_READ_COPIES.load(Ordering::Relaxed),
            CELL_READ_BORROWS.load(Ordering::Relaxed)
        );
    }
}

/// The host surface the last emit reached (F18's work list), recorded on the
/// same terms and for the same reason as the boxed count above: the number
/// belongs to the COMPILE and the caller that wants it drives the binary.
static HOST_GAPS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn record_host_gaps(gaps: Vec<String>) {
    *HOST_GAPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = gaps;
}

/// The optional runtime crates the last emit reached, and so which of them the
/// cargo project written for it depends on (F18 slice 2's `vilan-rt-sqlite`,
/// F40's `vilan-rt-crypto`, F45's `vilan-rt-signal`, A173 S2's `vilan-rt-term`,
/// M185's `vilan-rt-image`, F160's `vilan-rt-poll`, F1 M2's `vilan-rt-webview`, native-ui.md P1's `vilan-rt-gfx`). Recorded on the same terms as the three above, for
/// the same reason: the fact belongs to the COMPILE and the manifest is written
/// after it.
static OPTIONAL_CRATES: std::sync::Mutex<vilan_rust::OptionalCrates> =
    std::sync::Mutex::new(vilan_rust::OptionalCrates {
        sqlite: false,
        crypto: false,
        signal: false,
        term: false,
        image: false,
        poll: false,
        window: false,
        gfx: false,
    });

pub fn record_optional_crates(reached: vilan_rust::OptionalCrates) {
    *OPTIONAL_CRATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = reached;
}

/// Where the runtime crate lives (tracker F19).
///
/// THREE roots, in a fixed order, and the order is B346's one-root rule applied
/// to a second toolchain asset: **`$VILAN_RT` wins and never falls through.** A
/// variable naming a directory that holds no `Cargo.toml` is a mistake to
/// report, not a reason to silently link a different runtime than the one the
/// developer pointed at — mixing two runtimes in one build is the outcome worse
/// than refusing, exactly as mixing two std worlds is.
///
/// With nothing named: the `crates/vilan-rt` of the CHECKOUT the entry sits in,
/// so a tree editing the runtime builds against its edits rather than against
/// whatever was embedded when the compiler was last linked; else the embedded
/// copy materialized under `~/.vilan/rt-cache/<hash>/`, which is what makes
/// `--backend rust` work from an INSTALLED toolchain (before F19 it worked from
/// a source checkout and nowhere else).
///
/// The walk is `std_dir`'s, deliberately, and it asks for `vilan/std/vilan.toml`
/// beside the runtime rather than for the runtime alone: an ancestor that
/// carries both is the SAME root `std_dir` would have resolved, so the runtime
/// and the standard library can never come from two different trees. A
/// compile-time `CARGO_MANIFEST_DIR` sibling — S1a's spelling — cannot express
/// that, and worse, it is baked into a copied binary, so an "installed" one went
/// on reading whatever checkout it was built in.
fn runtime_crate(unit: &Unit) -> Result<PathBuf, String> {
    if let Some(from_env) = std::env::var_os("VILAN_RT") {
        let path = PathBuf::from(from_env);
        if path.join("Cargo.toml").is_file() {
            return Ok(path);
        }
        return Err(format!(
            "`VILAN_RT` is set to {}, which holds no `Cargo.toml`. It must name the \
             `vilan-rt` crate's own directory (`crates/vilan-rt` in a vilan checkout). \
             Unset it to use this toolchain's own embedded runtime.",
            path.display()
        ));
    }
    let entry_dir = unit
        .entry
        .canonicalize()
        .ok()
        .and_then(|file| file.parent().map(Path::to_path_buf));
    let working_dir = std::env::current_dir().ok();
    for start in [entry_dir, working_dir].into_iter().flatten() {
        let mut directory = Some(start.as_path());
        while let Some(current) = directory {
            let candidate = current.join("crates").join("vilan-rt");
            if candidate.join("Cargo.toml").is_file()
                && current
                    .join("vilan")
                    .join("std")
                    .join("vilan.toml")
                    .is_file()
            {
                return Ok(vilan_core::util::canonical_path(&candidate));
            }
            directory = current.parent();
        }
    }
    vilan_embedded::materialize_rt()
}

/// The project directory for `unit` — `dist/native/<entry-stem>/`, beside the
/// package the way every other build artifact is, so `rm -rf dist` means the
/// same thing here as everywhere else.
fn project_dir(unit: &Unit) -> PathBuf {
    let root = unit
        .package_dir
        .clone()
        .unwrap_or_else(|| crate::pkg_root_of(&unit.entry));
    let stem = unit
        .entry
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".to_string());
    root.join("dist").join("native").join(stem)
}

/// A cargo package name from the entry's stem. Cargo accepts `[A-Za-z0-9_-]`,
/// and a vilan file stem can carry a `.`; the crate name is cosmetic here (the
/// binary is found by path), so a conservative mapping is enough.
fn package_name(unit: &Unit) -> String {
    let stem = unit
        .entry
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".to_string());
    let mapped: String = stem
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    if mapped.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("p{mapped}")
    } else {
        mapped
    }
}

/// Compiles `unit` with the native emitter and writes the cargo project.
/// Answers the project directory and the package name.
fn emit_source(unit: &Unit, platform: Platform, emit_debug: bool) -> Result<String, ExitCode> {
    emit_source_and_assets(unit, platform, emit_debug).map(|(source, _)| source)
}

/// [`emit_source`] with the const channel's ASSETS beside it (F98): a native
/// build writes the CSS sidecar a `const` style mints exactly where the JS
/// build writes it, `<entry>.css` beside the canonical output, so a native
/// `run` keeps it fresh and reports it as the JS `run` does.
fn emit_source_and_assets(
    unit: &Unit,
    platform: Platform,
    emit_debug: bool,
) -> Result<(String, Vec<vilan_core::const_eval::EmittedAsset>), ExitCode> {
    let compiled = compile_unit(
        unit,
        platform,
        Backend::Rust,
        CompileGoal::Emit,
        emit_debug,
        false,
        None,
        None,
    )?;
    Ok((compiled.javascript, compiled.assets))
}

/// Writes the cargo project for `unit`, answering its directory and package
/// name.
fn write_project(
    unit: &Unit,
    platform: Platform,
    emit_debug: bool,
) -> Result<(PathBuf, String), ExitCode> {
    let (source, assets) = emit_source_and_assets(unit, platform, emit_debug)?;
    crate::write_assets(
        &unit.entry.with_extension(platform.script_extension()),
        &assets,
    );
    let runtime = match runtime_crate(unit) {
        Ok(runtime) => runtime,
        Err(reason) => {
            eprintln!(
                "{} the native backend needs the `vilan-rt` crate: {reason}",
                paint::error_prefix()
            );
            return Err(ExitCode::FAILURE);
        }
    };
    let directory = project_dir(unit);
    let name = package_name(unit);
    let source_dir = directory.join("src");
    if let Err(error) = std::fs::create_dir_all(&source_dir) {
        eprintln!(
            "{} cannot create {}: {error}",
            paint::error_prefix(),
            source_dir.display()
        );
        return Err(ExitCode::FAILURE);
    }
    let optional = *OPTIONAL_CRATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let manifest = vilan_rust::cargo_manifest(&name, &runtime.to_string_lossy(), optional);
    if let Err(error) = write_if_changed(&directory.join("Cargo.toml"), &manifest) {
        eprintln!(
            "{} cannot write the cargo manifest: {error}",
            paint::error_prefix()
        );
        return Err(ExitCode::FAILURE);
    }
    let seeded = if optional.window {
        seed_lock(&directory, vilan_embedded::RT_WEBVIEW_LOCK, "wry")
    } else if optional.gfx {
        seed_lock(&directory, vilan_embedded::RT_GFX_LOCK, "wgpu")
    } else {
        Ok(())
    };
    if let Err(error) = seeded {
        eprintln!(
            "{} cannot write the cargo lockfile: {error}",
            paint::error_prefix()
        );
        return Err(ExitCode::FAILURE);
    }
    if let Err(error) = write_if_changed(&source_dir.join("main.rs"), &source) {
        eprintln!(
            "{} cannot write the emitted Rust: {error}",
            paint::error_prefix()
        );
        return Err(ExitCode::FAILURE);
    }
    Ok((directory, name))
}

/// Writes `contents` to `path` unless the file already holds exactly them (N216).
///
/// Cargo decides whether the program's own crate is fresh by the modification
/// time of its sources, so rewriting identical bytes on every build made every
/// build a `Compiling <entry>` — a second `vilan run` with nothing changed
/// recompiled the program and said so. Leaving an unchanged file alone is what
/// lets a build with nothing to do be one quiet line.
fn write_if_changed(path: &Path, contents: &str) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|existing| existing == contents.as_bytes()) {
        return Ok(());
    }
    std::fs::write(path, contents)
}

/// F1 M2 (native-objective.md D2a) and native-ui.md P1 (R11): a program with
/// a window links `wry` + `tao` (`std::window`) or `wgpu` + `winit`
/// (`std::gfx`) and their whole platform stack, and that stack was audited and
/// licence-checked at the versions its crate's OWN lockfile holds (`lock`) —
/// so the generated project starts from that lockfile rather than resolving
/// the newest versions crates.io has today. Cargo keeps every version it finds
/// locked and adds what the program needs beyond the stack (its own package,
/// the other runtime crates), so this seeds rather than freezes.
///
/// Written when the project has no lockfile yet, or has one that holds no
/// `marker` package (`wry`, `wgpu`) — a project that built before it reached
/// the window, whose lock knows nothing of the stack. A lockfile that already
/// holds it is left as it is: it is this seed after cargo's additions, or one
/// the developer moved on purpose (`cargo update`).
fn seed_lock(directory: &Path, lock: &str, marker: &str) -> std::io::Result<()> {
    let path = directory.join("Cargo.lock");
    let holds_the_stack = std::fs::read_to_string(&path)
        .is_ok_and(|existing| existing.contains(&format!("\nname = \"{marker}\"\n")));
    if holds_the_stack {
        return Ok(());
    }
    std::fs::write(path, lock)
}

/// What a successful `cargo build` left behind.
struct Built {
    binary: PathBuf,
    /// Whether cargo had anything to do: it compiled, fetched or waited on
    /// something, rather than finding every unit fresh.
    worked: bool,
}

/// Where cargo puts what it builds for `directory`: `CARGO_TARGET_DIR` when
/// the caller set it — which is how the differential shares ONE `vilan-rt`
/// build across a hundred programs instead of paying for it a hundred times —
/// else the project's own `target/`.
fn target_dir(directory: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| directory.join("target"))
}

/// Runs `cargo build` over the written project, passing cargo's own progress
/// through to standard error as it runs (N216), and answers the binary's path.
///
/// `opening` is the CLI's line (or lines) before the build; it is printed when
/// cargo first says something that is work, so a build with nothing to do
/// prints none of it — see [`CargoRelay`].
fn cargo_build(directory: &Path, name: &str, opening: String) -> Result<Built, ExitCode> {
    let terminal = CargoTerminal::decide(
        std::io::stderr().is_terminal(),
        paint::stderr_enabled(),
        paint::stderr_columns(),
    );
    let mut command = Command::new("cargo");
    command
        .arg("build")
        .args(terminal.arguments())
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (key, value) in terminal.environment() {
        command.env(key, value);
    }
    // Cargo would otherwise try to read the surrounding workspace through the
    // directory chain; the generated manifest declares its own `[workspace]`,
    // and this keeps a stray `RUSTFLAGS`-style inheritance out of the picture.
    command.env_remove("CARGO");
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "{} the native backend needs `cargo` on PATH: {error}",
                paint::error_prefix()
            );
            return Err(ExitCode::FAILURE);
        }
    };
    let mut relay = CargoRelay::new(std::io::stderr(), terminal.redraws(), opening);
    if let Some(mut pipe) = child.stderr.take() {
        let mut buffer = [0u8; 8192];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => relay.feed(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    relay.finish();
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            eprintln!(
                "{} `cargo build` could not be waited on: {error}",
                paint::error_prefix()
            );
            return Err(ExitCode::FAILURE);
        }
    };
    if !status.success() {
        // Cargo's own account of the failure is already on the terminal: the
        // relay passed it through as it came. What is left is the reading of
        // it, from the same bytes.
        let refusal = RustcRefusal::read(&String::from_utf8_lossy(&relay.captured));
        for overflow in &refusal.overflows {
            eprintln!(
                "{} the PROGRAM overflows: rustc evaluated {} at compile time and refused it \
                 ({}). A conforming program does not overflow (spec §7.2a): the JavaScript \
                 backend would have run on past it with an out-of-range value, and a native \
                 build refuses an overflow rustc can see at compile time — so this is the \
                 program's own arithmetic, not a backend defect.",
                paint::error_prefix(),
                overflow.named(),
                overflow.reason,
            );
        }
        if refusal.other_errors > 0 || refusal.overflows.is_empty() {
            eprintln!(
                "{} `cargo build` refused the emitted Rust. That is a BACKEND defect, not a \
                 defect in the vilan program — please report it with the program and \
                 `dist/native/*/src/main.rs`.",
                paint::error_prefix()
            );
        }
        return Err(ExitCode::FAILURE);
    }
    Ok(Built {
        binary: target_dir(directory).join("debug").join(name),
        worked: relay.worked,
    })
}

/// How cargo is asked to draw what it says, decided from the stream it is
/// relayed onto (N216).
///
/// Cargo writes into a PIPE here — the relay reads it, to forward it and to
/// keep it for [`RustcRefusal`] — and into a pipe cargo, left to itself,
/// draws no progress bar and no colour. So the decision cargo would make about
/// its own stream is made here about OURS and handed to it:
///
/// - Standard error is not a terminal: `--color never` and no progress bar,
///   whatever `CARGO_TERM_COLOR` says, so a log or a test reads plain lines
///   with no escape sequence and no carriage return in them.
/// - It is a terminal: the progress bar, at the terminal's width (cargo
///   refuses `when = always` without one), and colour exactly when the CLI's
///   own gate colours standard error — `NO_COLOR` turns cargo's off too.
#[derive(Debug, PartialEq, Eq)]
struct CargoTerminal {
    /// `--color`'s value.
    color: &'static str,
    /// The progress bar's width, when cargo draws one.
    progress_width: Option<usize>,
}

/// The width cargo's bar is drawn at when the terminal will not say its own.
const FALLBACK_COLUMNS: usize = 80;

impl CargoTerminal {
    fn decide(is_terminal: bool, colored: bool, columns: Option<usize>) -> CargoTerminal {
        if !is_terminal {
            return CargoTerminal {
                color: "never",
                progress_width: None,
            };
        }
        CargoTerminal {
            color: if colored { "always" } else { "never" },
            progress_width: Some(columns.unwrap_or(FALLBACK_COLUMNS)),
        }
    }

    fn arguments(&self) -> [&'static str; 2] {
        ["--color", self.color]
    }

    fn environment(&self) -> Vec<(&'static str, String)> {
        match self.progress_width {
            Some(width) => vec![
                ("CARGO_TERM_PROGRESS_WHEN", "always".to_string()),
                ("CARGO_TERM_PROGRESS_WIDTH", width.to_string()),
            ],
            None => vec![("CARGO_TERM_PROGRESS_WHEN", "never".to_string())],
        }
    }

    /// Whether cargo will redraw a line in place.
    fn redraws(&self) -> bool {
        self.progress_width.is_some()
    }
}

/// Passes cargo's standard error through to ours as it arrives, keeping every
/// byte of it for [`RustcRefusal`] (N216).
///
/// Two things are not passed through as they are:
///
/// - Cargo's closing `Finished `dev` profile … in 1.2s` line. The CLI closes
///   the build with its own line, which has the whole build's time and says
///   where the binary is; cargo's would be a second closing line, and on a
///   build with nothing to do the ONLY line — so dropping it is what makes an
///   up-to-date build one line.
/// - The `opening`: the CLI's line before the build, held until cargo first
///   says something that is not that closing line — so it is printed when
///   there is work and never when there is none.
///
/// With a progress bar (`redraws`), a line cargo has not finished yet — the
/// bar, redrawn with `\r` — goes through at once, or the bar would only ever
/// appear complete. A line that turns out to be the closing one after part of
/// it was shown is wiped from the terminal (`\r` and erase-line) instead.
/// Without one, only whole lines go through.
struct CargoRelay<W: Write> {
    out: W,
    redraws: bool,
    opening: Option<String>,
    /// Everything cargo said.
    captured: Vec<u8>,
    /// The line cargo is in the middle of.
    line: Vec<u8>,
    /// How much of `line` has been passed through already.
    shown: usize,
    worked: bool,
}

impl<W: Write> CargoRelay<W> {
    fn new(out: W, redraws: bool, opening: String) -> CargoRelay<W> {
        CargoRelay {
            out,
            redraws,
            opening: Some(opening),
            captured: Vec::new(),
            line: Vec::new(),
            shown: 0,
            worked: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.captured.extend_from_slice(chunk);
        self.line.extend_from_slice(chunk);
        while let Some(end) = self.line.iter().position(|byte| *byte == b'\n') {
            let complete: Vec<u8> = self.line.drain(..=end).collect();
            let shown = std::mem::take(&mut self.shown);
            self.complete(&complete, shown);
        }
        if self.redraws && self.worked && self.line.len() > self.shown {
            let _ = self.out.write_all(&self.line[self.shown..]);
            let _ = self.out.flush();
            self.shown = self.line.len();
        }
    }

    /// Cargo is done: a last line without its newline is still a line.
    fn finish(&mut self) {
        if self.line.is_empty() {
            return;
        }
        let mut rest = std::mem::take(&mut self.line);
        let shown = std::mem::take(&mut self.shown);
        if shown == rest.len() {
            // A bar cargo left drawn: wipe it, so the CLI's next line starts
            // at the beginning of an empty one.
            let _ = self.out.write_all(b"\r\x1b[K");
            let _ = self.out.flush();
            return;
        }
        rest.push(b'\n');
        self.complete(&rest, shown);
    }

    fn complete(&mut self, line: &[u8], shown: usize) {
        let text = String::from_utf8_lossy(line);
        if is_cargo_finished(&plain_line(text.trim_end_matches(['\n', '\r']))) {
            if shown > 0 {
                let _ = self.out.write_all(b"\r\x1b[K");
                let _ = self.out.flush();
            }
            return;
        }
        // Cargo WAITING is passed through (it is why nothing is happening) but
        // is not work: another cargo holds a lock, and a build that then has
        // nothing to do is still up to date.
        if !is_cargo_waiting(&plain_line(text.trim_end_matches(['\n', '\r']))) {
            if let Some(opening) = self.opening.take() {
                let _ = self.out.write_all(opening.as_bytes());
            }
            self.worked = true;
        }
        let _ = self.out.write_all(&line[shown..]);
        let _ = self.out.flush();
    }
}

/// Cargo's closing status line, `Finished `dev` profile [...] target(s) in
/// 0.05s`, read off its plain text.
fn is_cargo_finished(plain: &str) -> bool {
    let plain = plain.trim_start();
    plain.starts_with("Finished ") && plain.contains(" target(s) in ")
}

/// Cargo waiting on another cargo, `Blocking waiting for file lock on package
/// cache` (or `on build directory`, `on artifact directory`): two native
/// builds at once, an editor task beside a terminal. Not work of this build.
fn is_cargo_waiting(plain: &str) -> bool {
    plain
        .trim_start()
        .starts_with("Blocking waiting for file lock")
}

/// One line of cargo's output as a person would read it: what is left after
/// its last carriage return (a progress bar redrawn and then overwritten
/// leaves its text before one), without ANSI escape sequences.
fn plain_line(line: &str) -> String {
    strip_ansi(line.rsplit('\r').next().unwrap_or(line))
}

/// What rustc's refusal of the emitted Rust was made of, read off its
/// human-readable output (N120).
///
/// One class of refusal is NOT a backend defect: rustc's deny-by-default
/// `arithmetic_overflow` lint evaluates constant integer arithmetic and refuses
/// the build when it overflows — `let a: i32 = 2147483647; print(a + 1);`.
/// A conforming program does not overflow (spec §7.2a, and I5's ruling 2 for
/// `usize`: backend-defined, never memory-unsafe), the JavaScript backend runs
/// on past one, and this program did overflow — so blaming the backend for it
/// is a false accusation.
/// Everything else rustc refuses still is a backend defect: the emitter wrote
/// Rust that does not compile.
///
/// Read from the TEXT because the CLI carries no JSON reader, and the lint's
/// head (`this arithmetic operation will overflow`) and rustc's snippet layout
/// have been stable across every toolchain this backend has pinned. A refusal
/// whose text does not match is simply not recognised, and falls back to the
/// backend-defect sentence — the conservative reading.
#[derive(Debug, Default, PartialEq)]
struct RustcRefusal {
    overflows: Vec<ConstantOverflow>,
    /// rustc errors that are not `arithmetic_overflow` — cargo's own trailer
    /// (`could not compile`) and rustc's (`aborting due to`) are not counted.
    other_errors: usize,
}

/// One `arithmetic_overflow` refusal: where in the emitted Rust, the
/// expression rustc underlined there, and rustc's own reason.
#[derive(Debug, PartialEq)]
struct ConstantOverflow {
    /// `src/main.rs:LINE:COLUMN`, as rustc's `-->` line gives it.
    location: String,
    /// The underlined expression, when the span is on one line.
    expression: Option<String>,
    /// rustc's label: `attempt to compute `i32::MAX + 1_i32`, which would
    /// overflow`.
    reason: String,
}

impl ConstantOverflow {
    /// The expression and where it is, for the sentence.
    fn named(&self) -> String {
        match &self.expression {
            Some(expression) => format!("`{expression}` (the emitted Rust, {})", self.location),
            None => format!("the expression at {} in the emitted Rust", self.location),
        }
    }
}

/// The lint's message head, which names the refusal whatever else changes.
const OVERFLOW_HEAD: &str = "error: this arithmetic operation will overflow";

impl RustcRefusal {
    fn read(rustc_output: &str) -> RustcRefusal {
        let lines: Vec<String> = rustc_output.lines().map(plain_line).collect();
        let mut refusal = RustcRefusal::default();
        for (index, line) in lines.iter().enumerate() {
            if line == OVERFLOW_HEAD {
                refusal
                    .overflows
                    .push(ConstantOverflow::read(&lines[index + 1..]));
            } else if (line.starts_with("error:") || line.starts_with("error["))
                && !line.starts_with("error: could not compile")
                && !line.starts_with("error: aborting due to")
            {
                refusal.other_errors += 1;
            }
        }
        refusal
    }
}

impl ConstantOverflow {
    /// Reads the snippet after the lint's head: the `-->` location, then the
    /// first line whose gutter holds carets — the underline — and the source
    /// line above it, which the carets index by column once both gutters are
    /// cut at their `| `.
    fn read(following: &[String]) -> ConstantOverflow {
        let block: Vec<&String> = following
            .iter()
            .take_while(|line| !line.starts_with("error") && !line.starts_with("warning"))
            .collect();
        let location = block
            .iter()
            .find_map(|line| line.trim_start().strip_prefix("--> "))
            .unwrap_or("src/main.rs")
            .to_string();
        let underline = block.iter().position(|line| {
            after_gutter(line).is_some_and(|text| text.trim_start().starts_with('^'))
        });
        let (expression, reason) = match underline {
            Some(position) => {
                // Columns, counted in characters on both lines: the gutters
                // are cut, so the underline's leading spaces are the
                // expression's column in the source line above it.
                let marks = after_gutter(block[position]).unwrap_or_default();
                let start = marks.chars().take_while(|mark| *mark == ' ').count();
                let width = marks
                    .chars()
                    .skip(start)
                    .take_while(|mark| *mark == '^')
                    .count();
                let reason: String = marks.chars().skip(start + width).collect();
                let expression = position
                    .checked_sub(1)
                    .and_then(|above| after_gutter(block[above]))
                    .filter(|source| source.chars().count() >= start + width)
                    .map(|source| source.chars().skip(start).take(width).collect());
                (expression, reason.trim().to_string())
            }
            None => (None, String::new()),
        };
        ConstantOverflow {
            location,
            expression,
            reason: if reason.is_empty() {
                "the arithmetic would overflow".to_string()
            } else {
                reason
            },
        }
    }
}

/// The text after a snippet line's `| ` gutter, if the line has one.
fn after_gutter(line: &str) -> Option<&str> {
    let (gutter, text) = line.split_once('|')?;
    if !gutter
        .trim()
        .chars()
        .all(|character| character.is_ascii_digit())
    {
        return None;
    }
    Some(text.strip_prefix(' ').unwrap_or(text))
}

/// `line` without ANSI escape sequences — `CARGO_TERM_COLOR=always` colours
/// the output even into a pipe.
fn strip_ansi(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            for terminator in characters.by_ref() {
                if terminator.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(character);
        }
    }
    plain
}

/// N216's backend line has been said by this process — once per command, so a
/// `build --watch` round does not repeat it.
static ANNOUNCED: AtomicBool = AtomicBool::new(false);

/// `info: building natively (<who asked>)`, once. `request` is `None` when the
/// native backend is the default (it is not today), which needs no line.
fn announce(request: Option<&str>) {
    if let Some(request) = request
        && !ANNOUNCED.swap(true, Ordering::Relaxed)
    {
        eprintln!("{} building natively ({request})", paint::info_prefix());
    }
}

/// The CLI's line before cargo builds (N216), with the first-build note after
/// it when the target directory holds no debug build yet — a cheap and true
/// sign that cargo is about to compile the runtime, and the GPU stack when the
/// program reached it, from nothing.
fn opening(unit: &Unit, directory: &Path) -> String {
    let mut opening = format!(
        "{} {} natively, with cargo in {}\n",
        paint::err(paint::Style::GREEN, "Building"),
        unit.entry.display(),
        directory.display()
    );
    if !target_dir(directory).join("debug").exists() {
        opening.push_str(&format!(
            "{} the first native build here compiles the runtime and its dependencies; \
             later builds reuse them\n",
            paint::info_prefix()
        ));
    }
    opening
}

/// A build's elapsed time as its closing line says it: `0.4s`, `12.3s`,
/// `2m 05s`.
fn elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else {
        let whole = duration.as_secs();
        format!("{}m {:02}s", whole / 60, whole % 60)
    }
}

/// Writes the project and builds it: what `build` and `run` share.
fn write_and_build(unit: &Unit, platform: Platform, emit_debug: bool) -> Result<Built, ExitCode> {
    let (directory, name) = write_project(unit, platform, emit_debug)?;
    cargo_build(&directory, &name, opening(unit, &directory))
}

/// `vilan build --backend rust` — write the project, build it, say where the
/// binary is. `request` is who asked for the native backend, for the info line.
pub fn build(
    unit: &Unit,
    platform: Platform,
    emit_debug: bool,
    stdout: bool,
    request: Option<&str>,
) -> RoundOutcome {
    if stdout {
        // `--stdout` prints the emitted source and writes NOTHING, exactly as
        // it does for JavaScript: it prints a program, not a build. It has to
        // come BEFORE the project is written, or the flag that writes nothing
        // would leave a `dist/native/` behind.
        return match emit_source(unit, platform, emit_debug) {
            Ok(source) => {
                // The host census (F18's work list) prints the list INSTEAD of
                // the source: the source a census emit produces carries
                // `unimplemented!()` where a host body belongs and is not a
                // build. See `vilan_rust::Emitted::host_gaps`.
                if std::env::var_os("VILAN_NATIVE_HOST_CENSUS").is_some() {
                    let gaps = HOST_GAPS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    println!("vilan-native: {} host gaps", gaps.len());
                    for gap in gaps.iter() {
                        println!("  {gap}");
                    }
                } else {
                    print!("{source}");
                }
                report_copy_census();
                RoundOutcome::Succeeded
            }
            Err(_) => RoundOutcome::Failed,
        };
    }
    let started = Instant::now();
    announce(request);
    let built = match write_and_build(unit, platform, emit_debug) {
        Ok(built) => built,
        Err(_) => return RoundOutcome::Failed,
    };
    // The closing line says how long; the `Compiled` line after it, on
    // standard output as it always was, says where the binary is.
    if built.worked {
        eprintln!(
            "{} natively in {}",
            paint::err(paint::Style::GREEN, "Built"),
            elapsed(started.elapsed())
        );
    } else {
        eprintln!(
            "{} natively (checked in {})",
            paint::err(paint::Style::GREEN, "Up to date"),
            elapsed(started.elapsed())
        );
    }
    println!(
        "{} {} -> {}",
        paint::out(paint::Style::GREEN, "Compiled"),
        unit.entry.display(),
        paint::out(paint::Style::BOLD, &built.binary.display().to_string())
    );
    if std::env::var_os("VILAN_NATIVE_REPORT_BOXED").is_some() {
        println!(
            "vilan-native: boxed-bindings={}",
            BOXED_BINDINGS.load(Ordering::Relaxed)
        );
    }
    report_copy_census();
    RoundOutcome::Succeeded
}

/// `vilan run --backend rust` — build in debug, then execute. `request` is who
/// asked for the native backend, for the info line.
pub fn run(unit: &Unit, platform: Platform, args: &[String], request: Option<&str>) -> ExitCode {
    let started = Instant::now();
    announce(request);
    let built = match write_and_build(unit, platform, false) {
        Ok(built) => built,
        Err(code) => return code,
    };
    // The build's closing line and what `run` runs, as one line on standard
    // error and the last thing the CLI says: everything after it is the
    // program's, and its standard output is the program's alone.
    let how = if built.worked {
        format!("built in {}", elapsed(started.elapsed()))
    } else {
        "up to date".to_string()
    };
    eprintln!(
        "{} {} ({how})",
        paint::err(paint::Style::GREEN, "Running"),
        built.binary.display()
    );
    let binary = built.binary;
    // E335: the binary is waited on through the same forwarding wait as the
    // node program, so a signal sent to `vilan run` reaches it.
    crate::install_interrupt_hook();
    crate::exit_code_of(crate::job::run_to_end(|| {
        Command::new(&binary)
            .args(args)
            .spawn()
            .map(crate::job::ManagedChild::adopt)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rustc's refusal of `let a: i32 = 2147483647; print(a + 1);` as `cargo
    /// build` printed it into a pipe (1.90 and 1.98.1 print it alike).
    /// A RAW string, so the diagnostics ledger's continuation gate reads it
    /// as the drawing it is rather than as a lost `\`.
    const OVERFLOW: &str = r#"   Compiling over v0.0.0 (/tmp/over/dist/native/over)
error: this arithmetic operation will overflow
  --> src/main.rs:10:22
   |
10 |     vilan_rt::print(&((a_8852 + (1i32))));
   |                      ^^^^^^^^^^^^^^^^^^^ attempt to compute `i32::MAX + 1_i32`, which would overflow
   |
   = note: `#[deny(arithmetic_overflow)]` on by default

error: could not compile `over` (bin "over") due to 1 previous error
"#;

    /// A refusal that IS the emitter's: a type mismatch.
    const MISMATCH: &str = r#"error[E0308]: mismatched types
 --> src/main.rs:4:18
  |
4 |     let a: u64 = 1i32;
  |            ---   ^^^^ expected `u64`, found `i32`
  |            |
  |            expected due to this

"#;

    #[test]
    fn an_arithmetic_overflow_refusal_is_read_as_the_programs_own() {
        let refusal = RustcRefusal::read(OVERFLOW);
        assert_eq!(
            refusal,
            RustcRefusal {
                overflows: vec![ConstantOverflow {
                    location: "src/main.rs:10:22".to_string(),
                    expression: Some("((a_8852 + (1i32)))".to_string()),
                    reason: "attempt to compute `i32::MAX + 1_i32`, which would overflow"
                        .to_string(),
                }],
                other_errors: 0,
            }
        );
    }

    #[test]
    fn any_other_rustc_error_is_still_counted_as_the_backends() {
        assert_eq!(
            RustcRefusal::read(MISMATCH),
            RustcRefusal {
                overflows: Vec::new(),
                other_errors: 1,
            }
        );
        // Mixed: the overflow is read, AND the mismatch keeps the
        // backend-defect sentence owed.
        let mixed = RustcRefusal::read(&format!("{MISMATCH}{OVERFLOW}"));
        assert_eq!(mixed.overflows.len(), 1);
        assert_eq!(mixed.other_errors, 1);
    }

    #[test]
    fn a_coloured_refusal_reads_the_same() {
        let coloured = OVERFLOW
            .replace(
                "error: this arithmetic",
                "\u{1b}[1m\u{1b}[91merror\u{1b}[0m\u{1b}[1m: this arithmetic",
            )
            .replace("   |      ", "\u{1b}[1m\u{1b}[94m   |\u{1b}[0m      ");
        assert_eq!(RustcRefusal::read(&coloured), RustcRefusal::read(OVERFLOW));
        // N216: on a terminal cargo draws its progress bar into the same
        // stream, and the line after it starts by returning over the bar and
        // erasing it. The refusal reads the same through that too.
        let redrawn = coloured.replace(
            "\u{1b}[1m\u{1b}[91merror\u{1b}[0m\u{1b}[1m: this arithmetic",
            "    Building [=====>    ] 1/2: main(bin)\r\u{1b}[K\
             \u{1b}[1m\u{1b}[91merror\u{1b}[0m\u{1b}[1m: this arithmetic",
        );
        assert_ne!(redrawn, coloured, "the bar was planted");
        assert_eq!(RustcRefusal::read(&redrawn), RustcRefusal::read(OVERFLOW));
    }

    /// N216: what cargo is told about the stream it is relayed onto. Not a
    /// terminal: plain, no bar, whatever else holds. A terminal: the bar at its
    /// width (or 80 when it will not say), and colour exactly when the CLI's
    /// own gate colours standard error — so `NO_COLOR` turns cargo's off too.
    /// The real terminal's look is NOT verified by any test: a test owns no
    /// terminal, and this is the function that decides.
    #[test]
    fn cargo_draws_for_the_stream_it_is_relayed_onto() {
        for colored in [false, true] {
            let piped = CargoTerminal::decide(false, colored, Some(120));
            assert_eq!(
                piped,
                CargoTerminal {
                    color: "never",
                    progress_width: None,
                }
            );
            assert_eq!(piped.arguments(), ["--color", "never"]);
            assert_eq!(
                piped.environment(),
                [("CARGO_TERM_PROGRESS_WHEN", "never".to_string())]
            );
            assert!(!piped.redraws());
        }
        let terminal = CargoTerminal::decide(true, true, Some(120));
        assert_eq!(terminal.arguments(), ["--color", "always"]);
        assert_eq!(
            terminal.environment(),
            [
                ("CARGO_TERM_PROGRESS_WHEN", "always".to_string()),
                ("CARGO_TERM_PROGRESS_WIDTH", "120".to_string()),
            ]
        );
        assert!(terminal.redraws());
        // `NO_COLOR` (the gate said no colour) on a terminal: the bar, no colour.
        let no_color = CargoTerminal::decide(true, false, None);
        assert_eq!(no_color.arguments(), ["--color", "never"]);
        assert_eq!(
            no_color.environment(),
            [
                ("CARGO_TERM_PROGRESS_WHEN", "always".to_string()),
                ("CARGO_TERM_PROGRESS_WIDTH", FALLBACK_COLUMNS.to_string()),
            ]
        );
    }

    #[test]
    fn a_closing_line_says_seconds_then_minutes() {
        assert_eq!(elapsed(Duration::from_millis(420)), "0.4s");
        assert_eq!(elapsed(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(elapsed(Duration::from_secs(125)), "2m 05s");
    }

    const OPENING: &str = "Building main.vl natively, with cargo in dist/native/main\n";
    const FINISHED: &str =
        "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.25s\n";

    /// Feeds `chunks` through a relay; answers what reached the stream and
    /// whether cargo worked.
    fn relayed(redraws: bool, chunks: &[&[u8]]) -> (String, bool) {
        let mut out = Vec::new();
        let worked = {
            let mut relay = CargoRelay::new(&mut out, redraws, OPENING.to_string());
            for chunk in chunks {
                relay.feed(chunk);
            }
            relay.finish();
            let all: Vec<u8> = chunks.concat();
            assert_eq!(relay.captured, all, "every byte is kept for the refusal");
            relay.worked
        };
        (String::from_utf8(out).expect("utf-8"), worked)
    }

    /// N216, piped: the opening, then cargo's lines as they are — less its
    /// closing `Finished` line, which the CLI's own closing line replaces.
    #[test]
    fn a_piped_build_relays_cargos_lines_without_its_closing_one() {
        let compiling = "   Compiling vilan-rt v0.57.0\n   Compiling main v0.0.0\n";
        let whole = format!("{compiling}{FINISHED}");
        let (out, worked) = relayed(false, &[whole.as_bytes()]);
        assert_eq!(out, format!("{OPENING}{compiling}"));
        assert!(worked);
        // Split anywhere — a pipe's reads are not lines — the same bytes.
        let bytes: Vec<&[u8]> = whole.as_bytes().chunks(3).collect();
        assert_eq!(relayed(false, &bytes), (out, true));
    }

    /// N216: a build with nothing to do — cargo says only `Finished` — relays
    /// nothing at all, opening included: the CLI's one closing line is the
    /// whole of it.
    #[test]
    fn a_build_with_nothing_to_do_relays_nothing() {
        assert_eq!(
            relayed(false, &[FINISHED.as_bytes()]),
            (String::new(), false)
        );
        assert_eq!(
            relayed(true, &[FINISHED.as_bytes()]),
            (String::new(), false)
        );
    }

    /// N216: cargo waiting on another cargo's lock is passed through, but it is
    /// not work — a build that waited and then had nothing to do is still up
    /// to date, with no opening line (the whole-set differential runs many
    /// native builds at once and saw four such lines counted as a build).
    #[test]
    fn a_wait_on_another_cargos_lock_is_relayed_but_is_not_work() {
        let waiting = "    Blocking waiting for file lock on package cache\n";
        let whole = format!("{waiting}{waiting}{FINISHED}");
        assert_eq!(
            relayed(false, &[whole.as_bytes()]),
            (format!("{waiting}{waiting}"), false)
        );
        // Followed by real work, the opening comes before the work, after the wait.
        let compiling = "   Compiling main v0.0.0\n";
        let whole = format!("{waiting}{compiling}{FINISHED}");
        assert_eq!(
            relayed(false, &[whole.as_bytes()]),
            (format!("{waiting}{OPENING}{compiling}"), true)
        );
    }

    /// N216, a terminal: the bar cargo is redrawing reaches it at once (a line
    /// with no newline yet), and when the next line turns out to be the
    /// closing one, what was shown of it is wiped rather than left drawn.
    #[test]
    fn a_terminal_sees_the_bar_and_not_the_closing_line() {
        let compiling = "   Compiling main v0.0.0\n";
        let bar = "    Building [=====>    ] 1/2: main(bin)";
        let closing = format!("\r\u{1b}[K{FINISHED}");
        let (out, worked) = relayed(
            true,
            &[compiling.as_bytes(), bar.as_bytes(), closing.as_bytes()],
        );
        assert_eq!(out, format!("{OPENING}{compiling}{bar}\r\u{1b}[K"));
        assert!(worked);
        // Piped, a bar is never relayed part-way: only whole lines go through.
        let (piped, _) = relayed(false, &[compiling.as_bytes(), b"    Building [=>"]);
        assert_eq!(piped, format!("{OPENING}{compiling}    Building [=>\n"));
    }

    #[test]
    fn a_multi_line_span_names_its_location_without_an_expression() {
        let multi_line = r#"error: this arithmetic operation will overflow
  --> src/main.rs:10:5
   |
10 | /     vilan_rt::print(&((a_8852
11 | |         + (1i32))));
   | |___________________^ attempt to compute `i32::MAX + 1_i32`, which would overflow
"#;
        let refusal = RustcRefusal::read(multi_line);
        assert_eq!(refusal.overflows.len(), 1);
        assert_eq!(refusal.overflows[0].location, "src/main.rs:10:5");
        assert_eq!(refusal.overflows[0].expression, None);
        assert_eq!(
            refusal.overflows[0].named(),
            "the expression at src/main.rs:10:5 in the emitted Rust"
        );
    }

    /// F1 M2 (D2a), native-ui.md P1 (R11): a window program's project starts
    /// from its stack's audited lockfile — when it has no lockfile, and when
    /// the one it has knows nothing of the stack (it built before the program
    /// reached a window) — and a lockfile that already holds the stack is the
    /// developer's. Both stacks, each by its own marker package.
    #[test]
    fn a_window_stacks_lockfile_seeds_a_project_that_does_not_hold_the_stack() {
        for (lock, marker) in [
            (vilan_embedded::RT_WEBVIEW_LOCK, "wry"),
            (vilan_embedded::RT_GFX_LOCK, "wgpu"),
        ] {
            let directory = std::env::temp_dir().join(format!(
                "vilan-seed-lock-{marker}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).expect("scratch");
            let path = directory.join("Cargo.lock");

            seed_lock(&directory, lock, marker).expect("seed a missing lockfile");
            assert_eq!(std::fs::read_to_string(&path).expect("seeded"), lock);

            let without_the_stack =
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.0.0\"\n";
            std::fs::write(&path, without_the_stack).expect("write");
            seed_lock(&directory, lock, marker).expect("seed over a lockfile without the stack");
            assert_eq!(std::fs::read_to_string(&path).expect("seeded"), lock);

            let moved_on = format!("{lock}\n# the developer's\n");
            std::fs::write(&path, &moved_on).expect("write");
            seed_lock(&directory, lock, marker).expect("keep a lockfile that holds the stack");
            assert_eq!(std::fs::read_to_string(&path).expect("kept"), moved_on);
            let _ = std::fs::remove_dir_all(&directory);
        }
    }
}
