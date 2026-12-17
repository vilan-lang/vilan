//! gfx-dev-host.md S3's exit test: `std::ui` on the dev host. Every `std::ui`
//! example is built with the JavaScript backend and RUN under node, its
//! `__gfx_*` and `__ui_*` externs drawn and laid out through the node addon
//! (`crates/vilan-rt-gfx-node`), and natively; the two must agree.
//!
//! As `gfx_node.rs`, this test alone (with that one) sets the INTERNAL switch
//! `VILAN_INTERNAL_GFX_ADDON`, which makes the build import the externs from
//! a module written here that loads the addon through its loader (slice S4
//! emits that itself).
//!
//! 1. PARITY: each example's mode that drives the tree without a window and
//!    prints what it measured — `ui`'s `--rects` (its two screens), the
//!    `--check` of `ui-counter`, `ui-icons`, `ui-list`, `ui-notes`, `ui-todo`
//!    and `ui-virtual-list` (both forms), and the counter's `--timers` — runs
//!    on both hosts, and the outputs are EQUAL, byte for byte. So are the
//!    `ui` example's offscreen goldens, drawn through the addon and natively.
//! 2. TEXT INDICES (section 5's first hazard): a text area holding text
//!    outside the Basic Multilingual Plane, combining marks and right-to-left
//!    text (`tests/ui_node/text_indices.vl`), driven with no window; every
//!    caret and selection index the kit read from the tree is the native
//!    host's.
//! 3. A WINDOW: the todo list under node in a real X window on the virtual
//!    display, driven through the X server: a click focuses the input, typed
//!    text arrives in it, Return adds the item, a click on its checkbox checks
//!    it and a click on its remove button reaches that button's handler, each
//!    change shown by a presented frame; the close ends it, exit 0.
//!
//! When it runs: as `gfx_node.rs`, on Linux with `xvfb-run`, `cargo`, `node`
//! and a software Vulkan adapter; skipped otherwise with the reason, and
//! `VILAN_REQUIRE_GFX=1` (the `gfx` leg) turns a skip into a failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

mod support;

use support::xvfb::Running;

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn required() -> bool {
    std::env::var_os("VILAN_REQUIRE_GFX").is_some_and(|value| value != "0")
}

fn may_run(reason: Option<String>) -> bool {
    match reason {
        None => true,
        Some(reason) if required() => {
            panic!(
                "VILAN_REQUIRE_GFX is set, and std::ui on the node dev host cannot run: {reason}"
            )
        }
        Some(reason) => {
            eprintln!("skipped: {reason}");
            false
        }
    }
}

fn found(tool: &str) -> Option<PathBuf> {
    let output = Command::new("sh")
        .args(["-c", &format!("command -v {tool}")])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
}

fn tools_missing() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return Some("the end-to-end run is Linux-only (a virtual X display)".to_string());
    }
    for tool in ["xvfb-run", "cargo", "node"] {
        if found(tool).is_none() {
            return Some(format!("`{tool}` is not on PATH"));
        }
    }
    None
}

/// The target directory `gfx_window.rs` and `gfx_node.rs` build the GPU stack
/// in, shared so it is compiled once (cargo's lock orders the builds).
fn shared_target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("gfx-window/target")
}

/// This test's own scratch, per test: the three tests run at once.
fn scratch(test: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-node")
        .join(test)
}

fn test_font() -> PathBuf {
    repository_root().join("crates/vilan-rt-gfx/tests/fonts/NotoMono-Regular.ttf")
}

/// `cargo build` of one of the GPU crates' targets into the shared target.
fn cargo_build(crate_directory: &str, target: &[&str]) {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .arg("build")
        .args(target)
        .arg("--manifest-path")
        .arg(repository_root().join(crate_directory).join("Cargo.toml"))
        .arg("--target-dir")
        .arg(shared_target())
        .status()
        .expect("run cargo");
    assert!(
        status.success(),
        "building {crate_directory} {target:?} failed: {status}"
    );
}

/// The `__gfx_*` and `__ui_*` externs std declares, in any of its modules.
fn host_externs() -> Vec<String> {
    fn walk(directory: &Path, names: &mut Vec<String>) {
        for entry in std::fs::read_dir(directory)
            .expect("std's source")
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, names);
            } else if path.extension().is_some_and(|extension| extension == "vl") {
                let source = std::fs::read_to_string(&path).expect("a std module");
                names.extend(
                    source
                        .split("[extern(\"")
                        .skip(1)
                        .filter_map(|rest| rest.split('"').next())
                        .filter(|name| name.starts_with("__gfx_") || name.starts_with("__ui_"))
                        .map(str::to_string),
                );
            }
        }
    }
    let mut names = Vec::new();
    walk(&repository_root().join("vilan/std/src"), &mut names);
    names.sort_unstable();
    names.dedup();
    names
}

/// Builds the addon and writes the module the build imports the externs
/// from: the addon, loaded through its loader, one named export per extern.
fn addon_module(directory: &Path) -> PathBuf {
    cargo_build("crates/vilan-rt-gfx-node", &["--lib"]);
    let addon = shared_target().join("debug/libvilan_rt_gfx_node.so");
    let externs = host_externs();
    assert!(
        externs
            .iter()
            .filter(|name| name.starts_with("__ui_"))
            .count()
            >= 60,
        "std's `__ui_*` externs: {externs:?}"
    );
    let loader = repository_root()
        .join("crates/vilan-rt-gfx-node/loader.cjs")
        .canonicalize()
        .expect("the loader");
    let mut module = format!(
        "import {{ createRequire }} from \"node:module\";\n\
         const gfx = createRequire(import.meta.url)({loader:?}).load({{ addon: {addon:?} }});\n",
        loader = loader.display().to_string(),
        addon = addon.display().to_string(),
    );
    for name in externs {
        module.push_str(&format!("export const {name} = gfx.{name};\n"));
    }
    std::fs::create_dir_all(directory).expect("the scratch directory");
    let path = directory.join("std_ui.mjs");
    std::fs::write(&path, module).expect("write the addon's module");
    path
}

/// A program, staged: its source file `entry.vl` and manifest in a directory
/// of that name, and the packages it reaches by a path dependency
/// (`../../packages/<name>`) under `packages/` two levels up.
struct Staged {
    directory: PathBuf,
    entry: String,
}

/// Copies the files under `from` to `to`, directories and all.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a directory");
    for entry in std::fs::read_dir(from).expect("read a directory").flatten() {
        let path = entry.path();
        if path.is_dir() {
            copy_tree(&path, &to.join(entry.file_name()));
        } else {
            std::fs::copy(&path, to.join(entry.file_name())).expect("copy a file");
        }
    }
}

/// Stages `example` of `vilan/examples` as `entry` under `root`, with the
/// packages it takes.
fn stage_example(root: &Path, example: &str, entry: &str, packages: &[&str]) -> Staged {
    let directory = root.join("examples").join(entry);
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("stage the example");
    let source = repository_root().join("vilan/examples").join(example);
    std::fs::copy(source.join("vilan.toml"), directory.join("vilan.toml")).expect("its manifest");
    std::fs::copy(
        source.join("main.vl"),
        directory.join(format!("{entry}.vl")),
    )
    .expect("its source");
    for package in packages {
        let from = repository_root().join("vilan/packages").join(package);
        let to = root.join("packages").join(package);
        let _ = std::fs::remove_dir_all(&to);
        std::fs::create_dir_all(&to).expect("stage the package");
        std::fs::copy(from.join("vilan.toml"), to.join("vilan.toml")).expect("its manifest");
        copy_tree(&from.join("src"), &to.join("src"));
    }
    Staged {
        directory,
        entry: entry.to_string(),
    }
}

/// Stages one of this test's own programs (`tests/ui_node/<name>.vl`).
fn stage_fixture(root: &Path, name: &str) -> Staged {
    let directory = root.join("fixtures").join(name);
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("stage the fixture");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/ui_node")
            .join(format!("{name}.vl")),
        directory.join(format!("{name}.vl")),
    )
    .expect("its source");
    std::fs::write(
        directory.join("vilan.toml"),
        format!("[package]\nname = \"{name}\"\nroot = \".\"\n"),
    )
    .expect("its manifest");
    Staged {
        directory,
        entry: name.to_string(),
    }
}

fn built(what: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{what} did not build:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The program built with the JavaScript backend, its externs imported from
/// `module`; answers the bundle.
fn build_javascript(staged: &Staged, module: &Path) -> PathBuf {
    let output = Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(["build", "--backend", "js", &format!("{}.vl", staged.entry)])
        .current_dir(&staged.directory)
        .env(
            "VILAN_INTERNAL_GFX_ADDON",
            format!("file://{}", module.display()),
        )
        .output()
        .expect("run vilan");
    built(&format!("{} for node", staged.entry), &output);
    let bundle = staged.directory.join(format!("{}.mjs", staged.entry));
    assert!(bundle.is_file(), "no bundle at {}", bundle.display());
    bundle
}

/// The program built natively into the shared target, named `ui_node_<entry>`
/// so it shares no binary path with another test's; answers the binary.
fn build_native(staged: &Staged) -> PathBuf {
    let native = format!("ui_node_{}", staged.entry);
    std::fs::copy(
        staged.directory.join(format!("{}.vl", staged.entry)),
        staged.directory.join(format!("{native}.vl")),
    )
    .expect("the native entry");
    let output = Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(["build", "--backend", "rust", &format!("{native}.vl")])
        .current_dir(&staged.directory)
        .env("VILAN_RT", repository_root().join("crates/vilan-rt"))
        .env("CARGO_TARGET_DIR", shared_target())
        .output()
        .expect("run vilan");
    built(&format!("{} natively", staged.entry), &output);
    let binary = shared_target().join("debug").join(native);
    assert!(binary.is_file(), "no binary at {}", binary.display());
    binary
}

/// A program on both hosts: the native binary, and node with the bundle.
struct BothHosts {
    native: PathBuf,
    node: PathBuf,
    bundle: PathBuf,
}

impl BothHosts {
    fn build(staged: &Staged, module: &Path) -> BothHosts {
        BothHosts {
            native: build_native(staged),
            node: found("node").expect("node"),
            bundle: build_javascript(staged, module),
        }
    }

    /// Runs one mode on each host with no display; answers both outputs.
    fn run(&self, arguments: &[&str]) -> (Output, Output) {
        let run = |command: &mut Command| {
            command
                .args(arguments)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .stdin(Stdio::null())
                .output()
                .expect("run a windowless mode")
        };
        let native = run(&mut Command::new(&self.native));
        let node = run(Command::new(&self.node).arg(&self.bundle));
        (native, node)
    }

    /// Runs one mode on each host; both succeed, and print the same.
    fn agree(&self, what: &str, arguments: &[&str]) -> String {
        let (native, node) = self.run(arguments);
        let said = |output: &Output| {
            format!(
                "exit {:?}\n--- stdout\n{}--- stderr\n{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        };
        assert!(
            native.status.success(),
            "{what} natively:\n{}",
            said(&native)
        );
        assert!(node.status.success(), "{what} under node:\n{}", said(&node));
        let (native_text, node_text) = (
            String::from_utf8_lossy(&native.stdout).to_string(),
            String::from_utf8_lossy(&node.stdout).to_string(),
        );
        if native_text != node_text {
            let first = native_text
                .lines()
                .zip(node_text.lines())
                .position(|(left, right)| left != right)
                .unwrap_or(native_text.lines().count().min(node_text.lines().count()));
            panic!(
                "{what}: the hosts differ, first at line {}:\n--- native\n{}\n--- node\n{}\n\
                 --- native in full\n{native_text}--- node in full\n{node_text}",
                first + 1,
                native_text.lines().nth(first).unwrap_or("(end)"),
                node_text.lines().nth(first).unwrap_or("(end)"),
            );
        }
        assert!(!native_text.trim().is_empty(), "{what} printed nothing");
        native_text
    }
}

fn font_argument() -> String {
    test_font().display().to_string()
}

#[test]
fn every_ui_examples_windowless_mode_prints_the_same_on_both_hosts() {
    if !may_run(tools_missing()) {
        return;
    }
    let root = scratch("parity");
    let module = addon_module(&root);
    let font = font_argument();
    let check = ["--check", "--font", font.as_str()];

    // The counter: its check, and its element timers on the owned loop.
    let counter = BothHosts::build(&stage_example(&root, "ui-counter", "counter", &[]), &module);
    let listed = counter.agree("ui-counter --check", &check);
    assert!(listed.starts_with("spellings agree=true"), "{listed}");
    let timers = counter.agree("ui-counter --timers", &["--timers"]);
    assert!(timers.ends_with("done\n"), "{timers}");

    for (example, entry, packages, forms) in [
        ("ui-icons", "icons", &["lucide"][..], &[&[][..]][..]),
        ("ui-list", "list", &[], &[&[]]),
        ("ui-notes", "notes", &[], &[&[]]),
        ("ui-todo", "todo", &[], &[&[]]),
        (
            "ui-virtual-list",
            "virtual_list",
            &[],
            &[&[], &["--varied"]],
        ),
    ] {
        let hosts = BothHosts::build(&stage_example(&root, example, entry, packages), &module);
        for form in forms {
            let arguments: Vec<&str> = form.iter().chain(check.iter()).copied().collect();
            hosts.agree(&format!("{example} {}", arguments.join(" ")), &arguments);
        }
    }

    // The page: its boxes at two sizes and two scales, and the icon screen's.
    let page = BothHosts::build(&stage_example(&root, "ui", "page", &[]), &module);
    for (width, height, scale) in [
        ("960", "640", "1"),
        ("960", "640", "1.5"),
        ("720", "900", "1"),
        ("720", "900", "1.5"),
    ] {
        page.agree(
            &format!("ui --rects {width} {height} {scale}"),
            &["--rects", width, height, scale, "--font", &font],
        );
    }
    page.agree(
        "ui --rects --icons",
        &["--rects", "--icons", "--font", &font],
    );

    // Its offscreen goldens: the bytes the addon draws are the native
    // build's.
    let pictures = root.join("pictures");
    let _ = std::fs::remove_dir_all(&pictures);
    std::fs::create_dir_all(&pictures).expect("a directory for the pictures");
    for (screen, extra) in [("screen", &[][..]), ("icons", &["--icons"][..])] {
        for (host, prefix) in [("native", "native"), ("node", "node")] {
            let golden = pictures.join(format!("{prefix}-{screen}"));
            let golden = golden.display().to_string();
            let mut arguments = vec!["--golden", golden.as_str()];
            arguments.extend_from_slice(extra);
            arguments.extend_from_slice(&["--font", &font]);
            let mut command = if host == "native" {
                Command::new(&page.native)
            } else {
                let mut command = Command::new(&page.node);
                command.arg(&page.bundle);
                command
            };
            let output = command
                .args(&arguments)
                .env("VILAN_REGENERATE_GFX_GOLDENS", "1")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .output()
                .expect("run the golden mode");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if said.contains("no GPU adapter is available")
                && !may_run(Some(format!("no software GPU adapter: {said}")))
            {
                return;
            }
            assert!(
                output.status.success(),
                "the {screen} golden mode failed on the {host} host:\n{said}"
            );
        }
        for scale in ["100", "150"] {
            let read = |prefix: &str| {
                let path = pictures.join(format!("{prefix}-{screen}-{scale}.png"));
                std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            };
            assert!(
                read("node") == read("native"),
                "the {screen} screen at {scale}% drawn through the addon is not the native \
                 build's, byte for byte"
            );
        }
    }
}

#[test]
fn text_indices_cross_the_boundary_as_the_native_host_answers_them() {
    if !may_run(tools_missing()) {
        return;
    }
    let root = scratch("text-indices");
    let module = addon_module(&root);
    let hosts = BothHosts::build(&stage_fixture(&root, "text_indices"), &module);
    let font = font_argument();
    let listed = hosts.agree("text_indices", &["--font", &font]);
    // The listing reached every kind of index: past the astral characters
    // (two units each), inside the Hebrew, and a word selected by a double
    // click on each line.
    for shown in [
        "right 1: caret=3 ",
        "shift right 2: caret=9 anchor=5",
        "word right 1:",
        "down:",
        "double click line 2:",
    ] {
        assert!(listed.contains(shown), "no {shown:?} in:\n{listed}");
    }
}

/// The centre of `box <name> x y width height`, in device pixels at 100%.
fn centre(line: &str) -> (String, String) {
    let numbers: Vec<f64> = line
        .split_whitespace()
        .skip(2)
        .take(4)
        .map(|word| word.parse().expect("a number"))
        .collect();
    (
        ((numbers[0] + numbers[2] / 2.0).round() as i64).to_string(),
        ((numbers[1] + numbers[3] / 2.0).round() as i64).to_string(),
    )
}

#[test]
fn the_todo_list_runs_under_node_in_a_window() {
    if !may_run(tools_missing()) {
        return;
    }
    let root = scratch("window");
    let module = addon_module(&root);
    cargo_build("crates/vilan-rt-gfx", &["--example", "x11_input"]);
    let injector = shared_target().join("debug/examples/x11_input");
    let staged = stage_example(&root, "ui-todo", "todo", &[]);
    let bundle = build_javascript(&staged, &module);
    let node = found("node").expect("node");

    let started = Instant::now();
    let bundle_argument = bundle.display().to_string();
    let mut running = Running::start(&node, &[&bundle_argument, "--smoke"], "vilan ui todo");
    let first = running.wait_for("frame 1 ", started);
    if first.starts_with("no window: ") && !may_run(Some(first.clone())) {
        return;
    }
    let input = running.wait_for("box new-item ", started);
    // A click focuses the input: a frame shows it.
    let (x, y) = centre(&input);
    running.inject(&injector, &["move", &x, &y, "press", "release"]);
    running.wait_for("focus=input", started);
    // Typed text arrives in it, through the window system's text input.
    running.inject(&injector, &["key", "m", "key", "i", "key", "l", "key", "k"]);
    running.wait_for("draft=milk items=[] focus=input selection=4..4", started);
    running.inject(&injector, &["key", "Return"]);
    running.wait_for("draft= items=[[ ] milk]", started);
    let check = running.wait_for("box check-milk ", started);
    let remove = running.wait_for("box remove-milk ", started);
    let (x, y) = centre(&check);
    running.inject(&injector, &["move", &x, &y, "press", "release"]);
    running.wait_for("items=[[x] milk]", started);
    // A click on the remove button reaches its handler, and the frame after
    // shows the list empty.
    let (x, y) = centre(&remove);
    running.inject(&injector, &["move", &x, &y, "press", "release"]);
    running.wait_for("items=[] ", started);
    running.inject(&injector, &["close"]);
    let (code, seen, stderr) = running.exit(started);
    let report = format!("{}\n--- stderr\n{stderr}", seen.join("\n"));
    for (line, what) in [
        ("add milk", "Return in the input adding the item"),
        ("remove milk", "the click on the remove button"),
    ] {
        assert!(
            seen.iter().any(|seen| seen == line),
            "{what} never ran:\n{report}"
        );
    }
    assert!(
        seen.iter().any(|line| line.starts_with("close requested")),
        "the close request never reached the program:\n{report}"
    );
    assert_eq!(
        code,
        Some(0),
        "closing the todo list under node ended it with {code:?}:\n{report}"
    );
}
