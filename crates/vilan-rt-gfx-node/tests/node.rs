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
//!   node timer with the window open; and `std::ui`'s (slice S3): a throw and
//!   `process.exit(3)` in an element's handler and in an element timer, and
//!   a throw in an element timer with no window.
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
use std::sync::atomic::{AtomicU32, Ordering};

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

/// The line the wrapper prints after the driver: its exit code, as the
/// wrapper's shell saw it.
const EXIT_MARKER: &str = "vilan-test-exit ";

/// What `xvfb-run` runs: a shell that runs the driver and then says how it
/// ended. `xvfb-run` returns the driver's exit code only when its own
/// clean-up works: when removing its temporary directory fails it exits 5
/// instead, and a driver that exited 1 was read as one that exited 5 (B793).
/// So the code is taken here, before `xvfb-run` cleans up, and [`exit_code`] reads
/// it. The line starts with a newline of its own, so it is a whole line after
/// a driver whose last one was not.
const WRAPPER: &str =
    "\"$0\" \"$@\"; code=$?; printf '\\nvilan-test-exit %s\\n' \"$code\"; exit \"$code\"";

/// The driver's exit code from the wrapper's line; `xvfb-run`'s own (or
/// `timeout`'s) when the wrapper never got to print one.
fn exit_code(output: &Output) -> Option<i32> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout
        .lines()
        .rev()
        .find(|line| line.starts_with(EXIT_MARKER))
    else {
        return output.status.code();
    };
    let code = line[EXIT_MARKER.len()..]
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("the wrapper's exit line is {line:?}"));
    if output.status.code() != Some(code) {
        // Kept visible: this is B793 happening, and its cause is unknown.
        eprintln!(
            "xvfb-run exited {:?} after the driver exited {code}",
            output.status.code()
        );
    }
    Some(code)
}

/// Runs a driver under a virtual display of its own, to its end.
fn run(name: &str, arguments: &[&str]) -> Output {
    run_with(name, arguments, &[])
}

/// [`run`], with the addon's test-only switches in `environment`.
fn run_with(name: &str, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
    for built in [addon(), drive()] {
        assert!(
            built.exists(),
            "{} was not built beside the test",
            built.display()
        );
    }
    // `timeout`: a driver that never ends (node's loop held by a handle the
    // addon failed to release) is a failure with what it printed, not a hang.
    //
    // Each run looks for a free display from a number of its own: `-a` looks
    // and then takes, so runs started at once would take the same one.
    static RUNS: AtomicU32 = AtomicU32::new(0);
    let display = 100 + std::process::id() % 400 * 50 + RUNS.fetch_add(1, Ordering::Relaxed);
    let mut command = Command::new("timeout");
    command
        .args([
            "120",
            "xvfb-run",
            "-a",
            "-n",
            &display.to_string(),
            "-s",
            "-screen 0 1024x768x24",
            "sh",
            "-c",
            WRAPPER,
            "node",
        ])
        .arg(driver(name))
        .args(arguments)
        .env("GFX_NODE_ADDON", addon())
        .env("GFX_NODE_DRIVE", drive())
        .env("VILAN_GFX_NODE_TRACE", "1")
        // One device pixel per dp, whatever the display claims.
        .env("WINIT_X11_SCALE_FACTOR", "1")
        .envs(environment.iter().copied())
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
    assert_eq!(exit_code(&output), Some(0), "{text}");
}

/// A run of `closing.cjs`: exit 0, by itself.
fn closing_case(case: &str, closed: &[&str]) {
    if !may_run(tools_missing()) {
        return;
    }
    let output = run("closing.cjs", &[case]);
    if !opened(&output) {
        return;
    }
    let text = text(&output);
    assert_eq!(exit_code(&output), Some(0), "{case}:\n{text}");
    for line in closed {
        assert!(text.contains(line), "{case}: no {line:?} in:\n{text}");
    }
}

/// The caret of a focused text input blinks on an element timer, which its
/// window's close does not stop: it held node open, and on Windows the
/// window, which nothing pumped any more, stayed on the screen.
#[test]
fn an_element_timer_left_by_the_last_window_does_not_hold_node_open() {
    closing_case("timer-left", &["vilan gfx node closing one closed"]);
}

#[test]
fn a_window_opened_after_the_last_one_closed_works_and_ends_the_same_way() {
    closing_case(
        "reopen",
        &[
            "vilan gfx node closing one closed",
            "vilan gfx node closing two closed",
        ],
    );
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
    assert_eq!(exit_code(&output), Some(code), "{case}:\n{text}");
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

// `std::ui`'s callbacks (slice S3): an element's handler and an element's
// timer fail and exit outside the window system's callback, as a window's
// own callbacks do.

#[test]
fn a_throw_in_an_element_handler_reaches_node_outside_the_window_system() {
    exit_case(
        "throw-in-handler",
        1,
        &[
            "vilan gfx node: a failure reported outside",
            "Error: thrown in an element handler",
        ],
        &[INSIDE],
    );
}

#[test]
fn process_exit_in_an_element_handler_is_carried_out_outside_the_window_system() {
    exit_case(
        "exit-in-handler",
        3,
        &["vilan gfx node: an exit reported outside"],
        &[INSIDE, "this line must not print", "DeferredExit"],
    );
}

#[test]
fn a_throw_in_an_element_timer_reaches_node_outside_the_window_system() {
    exit_case(
        "throw-in-element-timer",
        1,
        &[
            "vilan gfx node: a failure reported outside",
            "Error: thrown in an element timer",
        ],
        &[INSIDE],
    );
}

#[test]
fn process_exit_in_an_element_timer_is_carried_out_outside_the_window_system() {
    exit_case(
        "exit-in-element-timer",
        3,
        &["vilan gfx node: an exit reported outside"],
        &[INSIDE, "this line must not print", "DeferredExit"],
    );
}

#[test]
fn a_throw_in_an_element_timer_with_no_window_reaches_node() {
    exit_case(
        "throw-in-element-timer-no-window",
        1,
        &[
            "vilan gfx node: a failure reported outside",
            "Error: thrown in an element timer",
        ],
        &[INSIDE],
    );
}

/// The pacing driver's report, run with `environment`; `None` when no window
/// opened.
fn pacing_report(environment: &[(&str, &str)]) -> Option<String> {
    if !may_run(tools_missing()) {
        return None;
    }
    let output = run_with("pacing.cjs", &[], environment);
    if !opened(&output) {
        return None;
    }
    let text = text(&output);
    assert_eq!(exit_code(&output), Some(0), "{text}");
    let report = text
        .lines()
        .find_map(|line| line.strip_prefix("REPORT "))
        .unwrap_or_else(|| panic!("the driver printed no report:\n{text}"))
        .to_string();
    Some(report)
}

/// A number in the report: the first `"key":` after `"within":`.
fn reported(report: &str, within: &str, key: &str) -> f64 {
    let from = report
        .find(&format!("\"{within}\":"))
        .unwrap_or_else(|| panic!("the report has no {within}: {report}"));
    let rest = &report[from..];
    let at = rest
        .find(&format!("\"{key}\":"))
        .unwrap_or_else(|| panic!("the report has no {within}.{key}: {report}"));
    let value = &rest[at + key.len() + 3..];
    let end = value
        // A minus too: a timer's median lateness is below zero when it
        // fired a little early.
        .find(|character: char| !(character.is_ascii_digit() || matches!(character, '.' | '-')))
        .unwrap_or(value.len());
    value[..end]
        .parse()
        .unwrap_or_else(|_| panic!("{within}.{key} is not a number: {report}"))
}

/// Rule 1 (gfx-dev-host.md 3.5): an animation whose present waits for the
/// display leaves node's loop free. Unpaced, each frame was begun on node's
/// next turn and every turn waited for a refresh: at 60 Hz a local round
/// trip took 33 ms and a 10 ms timer fired 23 ms late. The bounds on the
/// rate are loose, for a loaded machine; the report shows the rate measured.
fn animation_leaves_the_loop_free(hertz: u32) {
    let rate = hertz.to_string();
    let Some(report) = pacing_report(&[("VILAN_GFX_NODE_TEST_VSYNC_HZ", &rate)]) else {
        return;
    };
    let animating = &report[report.find("\"animating\":").expect("animating")..];
    let round_trip = reported(animating, "roundTripMs", "median");
    assert!(round_trip < 2.0, "round trip {round_trip} ms: {report}");
    let lateness = reported(animating, "timerLatenessMs", "median");
    assert!(lateness < 2.0, "a 10 ms timer {lateness} ms late: {report}");
    let frames = reported(&report, "animating", "framesPerSecond");
    assert!(
        frames > f64::from(hertz) * 0.5 && frames < f64::from(hertz) * 1.1,
        "{frames} frames a second at {hertz} Hz: {report}"
    );
    assert_eq!(reported(&report, "idle", "frames"), 0.0, "{report}");
    let idle_pumps = reported(&report, "idle", "pumps");
    assert!(
        idle_pumps <= 3.0,
        "idle, {idle_pumps} pumps in 2 s: {report}"
    );
}

#[test]
fn an_animation_at_60_hz_leaves_nodes_loop_free() {
    animation_leaves_the_loop_free(60);
}

#[test]
fn an_animation_at_280_hz_leaves_nodes_loop_free() {
    animation_leaves_the_loop_free(280);
}

/// Where the window system has no descriptor (Windows, macOS; here X11
/// driven the same way), an idle window costs one pump per wake of the
/// short timer, every 4 ms. The prepare handle pumped again on each wake
/// before it learnt to skip a pump with nothing asked: 940 pumps in 2 s.
#[test]
fn without_a_descriptor_an_idle_window_is_pumped_once_per_wake() {
    let Some(report) = pacing_report(&[
        ("VILAN_GFX_NODE_TEST_NO_DESCRIPTOR", "1"),
        ("VILAN_GFX_NODE_TEST_VSYNC_HZ", "60"),
    ]) else {
        return;
    };
    let idle_pumps = reported(&report, "idle", "pumps");
    assert!(
        (250.0..=550.0).contains(&idle_pumps),
        "idle, {idle_pumps} pumps in 2 s by a 4 ms timer: {report}"
    );
    assert_eq!(reported(&report, "idle", "frames"), 0.0, "{report}");
}
