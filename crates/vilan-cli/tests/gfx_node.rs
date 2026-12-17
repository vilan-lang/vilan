//! gfx-dev-host.md S2's end-to-end proof: `vilan/examples/gfx` built with the
//! JavaScript backend and RUN under node, its `std::gfx` drawn through the
//! dev host's node addon (`crates/vilan-rt-gfx-node`), in a real X window
//! under `xvfb-run -a` on Mesa's software Vulkan.
//!
//! The compiler does not emit for `std::gfx` under the JavaScript backend yet
//! (slice S4): it refuses the program as native-only. This test alone sets
//! the INTERNAL switch `VILAN_INTERNAL_GFX_ADDON` (`transformer.rs`'s
//! `gfx_addon_module`), which makes the build import the `__gfx_*` externs
//! from a module instead; the module is written here, and does what S4's
//! output will: loads the addon through its loader.
//!
//! What it proves:
//!
//! 1. the example's scene drawn offscreen through the addon (`--golden`) is
//!    BYTE FOR BYTE the PNG the native build writes, at 100% and 150%, and
//!    matches the committed goldens;
//! 2. the window under node: the same pointer sequence as the native proof
//!    (`gfx_window.rs`: hover, press, click, leave, idle, close), the same
//!    five frame states drawn on change only, no frame in an idle second, and
//!    the close message ending it, exit 0.
//!
//! When it runs: as `gfx_window.rs`, on Linux with `xvfb-run`, `cargo`,
//! `node` and a software Vulkan adapter; skipped otherwise with the reason,
//! and `VILAN_REQUIRE_GFX=1` turns a skip into a failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

mod support;

use support::xvfb::Running;

const TITLE: &str = "vilan gfx";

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
            panic!("VILAN_REQUIRE_GFX is set, and the node dev host's proof cannot run: {reason}")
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

/// The target directory `gfx_window.rs` builds the GPU stack in, shared so
/// it is compiled once for both proofs (cargo's lock orders two builds).
fn shared_target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("gfx-window/target")
}

fn scratch() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("gfx-node")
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

/// Stages the example's tracked sources as `entry`.vl in a directory of
/// that name. The native build is named apart from `gfx_window.rs`'s, which
/// shares the target directory: one binary path each.
fn stage_example(entry: &str) -> PathBuf {
    let staged = scratch().join(entry);
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&staged).expect("stage the example");
    let example = repository_root().join("vilan/examples/gfx");
    std::fs::copy(example.join("vilan.toml"), staged.join("vilan.toml")).expect("its manifest");
    std::fs::copy(example.join("main.vl"), staged.join(format!("{entry}.vl"))).expect("its source");
    staged
}

/// The module the build imports the externs from: the addon, loaded through
/// its loader, one named export per `__gfx_*` extern std declares.
fn write_addon_module(directory: &Path, addon: &Path) -> PathBuf {
    let source = std::fs::read_to_string(repository_root().join("vilan/std/src/gfx.vl"))
        .expect("std's gfx.vl");
    let externs: Vec<&str> = source
        .split("[extern(\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|name| name.starts_with("__gfx_"))
        .collect();
    assert!(externs.len() > 30, "std's `__gfx_*` externs: {externs:?}");
    let loader = repository_root().join("crates/vilan-rt-gfx-node/loader.cjs");
    let mut module = format!(
        "import {{ createRequire }} from \"node:module\";\n\
         const gfx = createRequire(import.meta.url)({loader:?}).load({{ addon: {addon:?} }});\n",
        loader = loader
            .canonicalize()
            .expect("the loader")
            .display()
            .to_string(),
        addon = addon.display().to_string(),
    );
    for name in externs {
        module.push_str(&format!("export const {name} = gfx.{name};\n"));
    }
    let path = directory.join("std_gfx.mjs");
    std::fs::write(&path, module).expect("write the addon's module");
    path
}

/// Builds the staged example with the JavaScript backend, its `__gfx_*`
/// externs imported from `module`; answers the bundle.
fn build_javascript(staged: &Path, module: &Path) -> PathBuf {
    let built = Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(["build", "--backend", "js", "gfx_node.vl"])
        .current_dir(staged)
        .env(
            "VILAN_INTERNAL_GFX_ADDON",
            format!("file://{}", module.display()),
        )
        .output()
        .expect("run vilan");
    assert!(
        built.status.success(),
        "the example did not build for node:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let bundle = staged.join("gfx_node.mjs");
    assert!(bundle.is_file(), "no bundle at {}", bundle.display());
    bundle
}

/// Builds the staged example natively, as `gfx_window.rs` does; answers the
/// binary.
fn build_native(staged: &Path) -> PathBuf {
    let built = Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(["build", "--backend", "rust", "gfx_node_native.vl"])
        .current_dir(staged)
        .env("VILAN_RT", repository_root().join("crates/vilan-rt"))
        .env("CARGO_TARGET_DIR", shared_target())
        .output()
        .expect("run vilan");
    assert!(
        built.status.success(),
        "the example did not build natively:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    shared_target().join("debug/gfx_node_native")
}

/// Runs the golden mode, writing the PNGs under `prefix` (regenerating).
fn regenerate(program: &mut Command, prefix: &Path) -> String {
    let output = program
        .arg("--golden")
        .arg(prefix)
        .arg("--font")
        .arg(repository_root().join("crates/vilan-rt-gfx/tests/fonts/NotoMono-Regular.ttf"))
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
    assert!(output.status.success(), "the golden mode failed:\n{said}");
    said
}

/// `(count, hover, pressed)` of every frame line, in order.
fn frame_states(seen: &[String]) -> Vec<(u32, bool, bool)> {
    seen.iter()
        .filter(|line| line.starts_with("frame "))
        .map(|line| {
            let field = |name: &str| {
                line.split_whitespace()
                    .find_map(|word| word.strip_prefix(name))
                    .unwrap_or_else(|| panic!("{line:?} has no {name}"))
                    .to_string()
            };
            (
                field("count=").parse().expect("a count"),
                field("hover=") == "true",
                field("pressed=") == "true",
            )
        })
        .collect()
}

#[test]
fn the_gfx_example_runs_under_node_through_the_addon_as_it_does_natively() {
    if !may_run(tools_missing()) {
        return;
    }
    let node = found("node").expect("node");
    cargo_build("crates/vilan-rt-gfx-node", &["--lib"]);
    cargo_build("crates/vilan-rt-gfx", &["--example", "x11_input"]);
    let addon = shared_target().join("debug/libvilan_rt_gfx_node.so");
    let injector = shared_target().join("debug/examples/x11_input");

    let staged = stage_example("gfx_node");
    let module = write_addon_module(&staged, &addon);
    let bundle = build_javascript(&staged, &module);

    // 1. The goldens: the node build's bytes are the native build's.
    let native = build_native(&stage_example("gfx_node_native"));
    let pictures = scratch().join("pictures");
    let _ = std::fs::remove_dir_all(&pictures);
    std::fs::create_dir_all(&pictures).expect("a directory for the pictures");
    let said = regenerate(Command::new(&node).arg(&bundle), &pictures.join("node"));
    if said.contains("no GPU adapter is available")
        && !may_run(Some(format!("no software GPU adapter: {said}")))
    {
        return;
    }
    regenerate(&mut Command::new(&native), &pictures.join("native"));
    for scale in ["100", "150"] {
        let read = |name: &str| {
            std::fs::read(pictures.join(format!("{name}-{scale}.png")))
                .unwrap_or_else(|error| panic!("{name}-{scale}.png: {error}"))
        };
        assert!(
            read("node") == read("native"),
            "the scene at {scale}% drawn through the addon is not the native build's, byte for byte"
        );
    }
    let compared = Command::new(&node)
        .arg(&bundle)
        .arg("--golden")
        .arg(repository_root().join("crates/vilan-cli/tests/gfx/counter"))
        .arg("--font")
        .arg(repository_root().join("crates/vilan-rt-gfx/tests/fonts/NotoMono-Regular.ttf"))
        .env_remove("VILAN_REGENERATE_GFX_GOLDENS")
        .env_remove("DISPLAY")
        .output()
        .expect("run the golden mode");
    let said = String::from_utf8_lossy(&compared.stdout).to_string();
    assert!(
        compared.status.success() && said.matches(" matches").count() == 2,
        "the scene drawn through the addon does not match the committed goldens:\n{said}"
    );

    // 2. The window, through the X server, as the native proof drives it.
    let started = Instant::now();
    let bundle_argument = bundle.display().to_string();
    let mut running = Running::start(&node, &[&bundle_argument, "--smoke"], TITLE);
    running.wait_for("frame 1 ", started);
    running.inject(&injector, &["move", "180", "164"]);
    running.wait_for("hover=true", started);
    running.inject(&injector, &["move", "186", "170"]);
    running.wait_for("moved over=true", started);
    running.inject(&injector, &["press"]);
    running.wait_for("pressed=true", started);
    running.inject(&injector, &["release"]);
    running.wait_for("count=1", started);
    running.inject(&injector, &["move", "10", "10"]);
    running.wait_for("idle frames=", started);
    running.inject(&injector, &["close"]);
    let (code, seen, stderr) = running.exit(started);
    let report = format!("{}\n--- stderr\n{stderr}", seen.join("\n"));
    assert!(
        seen.iter().any(|line| line == "idle frames=0"),
        "an idle second drew frames:\n{report}"
    );
    assert!(
        seen.iter().any(|line| line.starts_with("close requested")),
        "the close request never reached the program:\n{report}"
    );
    // Frames on change only: the first state may repeat (an expose), and
    // the states are the five the input produces, as natively.
    let states = frame_states(&seen);
    let first = *states
        .first()
        .unwrap_or_else(|| panic!("no frame drawn:\n{report}"));
    let mut distinct = vec![first];
    for state in states.iter().copied().skip_while(|state| *state == first) {
        assert_ne!(
            Some(&state),
            distinct.last(),
            "a frame drew what the frame before it showed:\n{report}"
        );
        distinct.push(state);
    }
    assert_eq!(
        distinct,
        vec![
            (0, false, false),
            (0, true, false),
            (0, true, true),
            (1, true, false),
            (1, false, false),
        ],
        "the frames are not the five states the input produces:\n{report}"
    );
    assert_eq!(
        code,
        Some(0),
        "closing the window ended it with {code:?}:\n{report}"
    );
}
