//! The addon under node, in a real X window under `xvfb-run -a` on Mesa's
//! software Vulkan: the JavaScript drivers in `tests/js/`, run as a program
//! built by the JavaScript backend would run, judged by their exit codes, the
//! report line `loop.cjs` prints, and the addon's trace
//! (`VILAN_GFX_NODE_TRACE=1`).
//!
//! - `the_loop_keeps_its_requirements`: a click reaches its callback, a
//!   frame's promise continuations run before its present, no frame is
//!   built at a stale size across resizes, an idle window is
//!   not pumped (but for the measurement's own wake) and costs next to no
//!   CPU, and node ends by itself after the close.
//! - The exits (gfx-dev-host.md 3.5 rules 4 and 5): a window open at a normal
//!   exit, a throw in a frame callback, `process.exit(3)` in an event
//!   callback, an unhandled rejection in a frame callback, and a throw in a
//!   node timer with the window open.
//!
//! What Linux CANNOT show: breaking rules 4 and 5 crashed only on Windows
//! (0xC0000005 for a GPU device dropped in a thread-local's destructor,
//! 0xC000041D for node's fatal-exception path inside a window procedure).
//! Here the exit codes hold either way; the trace lines are what would go
//! red, and the Windows kit is what runs the cases where they crash.
//!
//! Linux only, with `xvfb-run` and `node` on PATH; anywhere else, or with no
//! GPU adapter, each test skips with the reason printed, and
//! `VILAN_REQUIRE_GFX=1` (the `gfx` leg) turns a skip into a failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn required() -> bool {
    std::env::var_os("VILAN_REQUIRE_GFX").is_some_and(|value| value != "0")
}

/// `true` to go on; `false` after printing why not. A required run panics.
fn may_run(reason: Option<String>) -> bool {
    match reason {
        None => true,
        Some(reason) if required() => {
            panic!("VILAN_REQUIRE_GFX is set, and the addon's tests cannot run: {reason}")
        }
        Some(reason) => {
            eprintln!("skipped: {reason}");
            false
        }
    }
}

fn tools_missing() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return Some(
            "the addon's window tests are Linux-only (a virtual X display); Windows has its kit"
                .to_string(),
        );
    }
    for tool in ["xvfb-run", "node"] {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !found {
            return Some(format!("`{tool}` is not on PATH"));
        }
    }
    None
}

/// Where cargo put this test's binary: the addon and the drive example are
/// built beside it, one directory up (`cargo test` builds both).
fn build_directory() -> PathBuf {
    let test = std::env::current_exe().expect("the test's own path");
    test.parent()
        .and_then(Path::parent)
        .expect("a test binary sits in <profile>/deps")
        .to_path_buf()
}

/// The addon cargo built for this test run: in `deps`, where cargo builds
/// it; the copy one directory up is refreshed only by a build that names the
/// library itself, so a `cargo test --test node` would run a stale one.
fn addon() -> PathBuf {
    build_directory()
        .join("deps")
        .join(if cfg!(target_os = "windows") {
            "vilan_rt_gfx_node.dll"
        } else if cfg!(target_os = "macos") {
            "libvilan_rt_gfx_node.dylib"
        } else {
            "libvilan_rt_gfx_node.so"
        })
}

fn drive() -> PathBuf {
    build_directory().join("examples").join("x11_drive")
}

fn driver(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/js")
        .join(name)
}

/// Runs a driver under a virtual display of its own, to its end.
fn run(name: &str, arguments: &[&str]) -> Output {
    for built in [addon(), drive()] {
        assert!(
            built.exists(),
            "{} was not built beside the test",
            built.display()
        );
    }
    // `timeout`: a driver that never ends (node's loop held by a handle the
    // addon failed to release) is a failure with what it printed, not a hang.
    let mut command = Command::new("timeout");
    command
        .args([
            "120",
            "xvfb-run",
            "-a",
            "-s",
            "-screen 0 1024x768x24",
            "node",
        ])
        .arg(driver(name))
        .args(arguments)
        .env("GFX_NODE_ADDON", addon())
        .env("GFX_NODE_DRIVE", drive())
        .env("VILAN_GFX_NODE_TRACE", "1")
        // One device pixel per dp, whatever the display claims.
        .env("WINIT_X11_SCALE_FACTOR", "1")
        .stdin(Stdio::null());
    let output = command.output().expect("start xvfb-run");
    eprintln!(
        "--- {name} {arguments:?}: {}\n--- stdout\n{}--- stderr\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

/// Both streams: older `xvfb-run` scripts merge the program's stderr into
/// its stdout.
fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// `false` (after printing why, or panicking when required) when the driver
/// found no window to open: no GPU adapter.
fn opened(output: &Output) -> bool {
    let text = text(output);
    match text.lines().find(|line| line.starts_with("no window: ")) {
        None => true,
        Some(line) => may_run(Some(line.to_string())),
    }
}

#[test]
fn the_loop_keeps_its_requirements() {
    if !may_run(tools_missing()) {
        return;
    }
    let output = run("loop.cjs", &[]);
    if !opened(&output) {
        return;
    }
    let text = text(&output);
    let report = text
        .lines()
        .find_map(|line| line.strip_prefix("REPORT "))
        .unwrap_or_else(|| panic!("the driver printed no report:\n{text}"));
    assert!(
        report.contains("\"failures\":[]"),
        "the loop broke a requirement: {report}"
    );
    // The driver checked these; the report shows them checked, not skipped.
    for shown in [
        "\"clicks\":1",
        "\"continuations\":{\"checked\":",
        "\"framesChecked\":",
        "\"staleFrames\":0}",
        "\"idle\":{\"seconds\":2,",
        "\"closed\":true",
    ] {
        assert!(report.contains(shown), "the report lacks {shown}: {report}");
    }
    assert_eq!(output.status.code(), Some(0), "{text}");
}

/// One exit case: its exit code and the trace lines it must show.
fn exit_case(case: &str, code: i32, shown: &[&str], absent: &[&str]) {
    if !may_run(tools_missing()) {
        return;
    }
    let output = run("exits.cjs", &[case]);
    if !opened(&output) {
        return;
    }
    let text = text(&output);
    assert_eq!(output.status.code(), Some(code), "{case}:\n{text}");
    for line in shown {
        assert!(text.contains(line), "{case}: no {line:?} in:\n{text}");
    }
    for line in absent {
        assert!(!text.contains(line), "{case}: {line:?} in:\n{text}");
    }
}

const TORN_DOWN: &str = "vilan gfx node: torn down at exit, a window open";
const OUTSIDE: &str = "reported outside the window system's callback";
const INSIDE: &str = "INSIDE the window system's callback";

#[test]
fn a_window_open_at_a_normal_exit_is_torn_down_first() {
    exit_case("exit-open", 0, &[TORN_DOWN], &[]);
}

#[test]
fn a_throw_in_a_frame_callback_reaches_node_outside_the_window_system() {
    exit_case(
        "throw-in-frame",
        1,
        &[
            "vilan gfx node: a failure reported outside",
            "Error: thrown in a frame callback",
        ],
        &[INSIDE],
    );
}

#[test]
fn process_exit_in_an_event_callback_is_carried_out_outside_the_window_system() {
    exit_case(
        "exit-in-event",
        3,
        &["vilan gfx node: an exit reported outside"],
        &[INSIDE, "this line must not print", "DeferredExit"],
    );
}

#[test]
fn an_unhandled_rejection_in_a_frame_callback_reaches_node_outside_the_window_system() {
    exit_case(
        "reject-in-frame",
        1,
        &[
            "vilan gfx node: a failure reported outside",
            "Error: rejected in a frame callback",
        ],
        &[INSIDE],
    );
}

#[test]
fn a_throw_in_a_node_timer_with_a_window_open_tears_it_down_at_exit() {
    exit_case(
        "throw-in-timer",
        1,
        &[TORN_DOWN, "Error: thrown in a timer"],
        &[OUTSIDE, INSIDE],
    );
}
