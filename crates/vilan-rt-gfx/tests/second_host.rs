//! gfx-dev-host.md S1's exit test beyond "the native build is unchanged":
//! the host proper driven by a SECOND host with no runtime crate in its
//! tree. `examples/second_host.rs --self-test`, BUILT WITH
//! `--no-default-features` (no `vilan-rt`, no `vilan-rt-poll`), in a real X
//! window under `xvfb-run -a`: a window opened through the host proper with
//! plain Rust closures for callbacks, the window system's loop driven by
//! `pump_app_events` from the example's own loop, one click injected through
//! the X server (XTEST) and routed to the button's handler, an element timer
//! fired by the example's own alarm at the turn's deadline, a resize
//! presented in step (the resized event and the frame at the new size in ONE
//! pump), and the end when the window closes (WM_DELETE_WINDOW, as a window
//! manager sends it). The ordering is the example's own sequencing (each
//! step waits for what the step before it caused), not a sleep here.
//!
//! Skipped with a printed reason where there is no `xvfb-run` or no software
//! adapter; required under `VILAN_REQUIRE_GFX=1` (CI's `gfx` job).

#![cfg(target_os = "linux")]

mod support;

use std::path::PathBuf;
use std::process::Command;

use support::{skip_or_fail, software_context};

/// The example binary, built now WITHOUT the crate's default features, into
/// the target directory and profile this test runs from (a build of its own
/// features beside the default one; a no-op when nothing changed).
fn example_binary() -> PathBuf {
    let test_binary = std::env::current_exe().expect("the test binary's path");
    let profile_directory = test_binary
        .parent()
        .and_then(|deps| deps.parent())
        .expect("the test binary lives in <target>/<profile>/deps");
    let target_directory = profile_directory.parent().expect("<target>/<profile>");
    let release = profile_directory
        .file_name()
        .is_some_and(|name| name == "release");
    let mut build = Command::new(env!("CARGO"));
    build
        .args([
            "build",
            "--no-default-features",
            "--example",
            "second_host",
            "--manifest-path",
        ])
        .arg(support::crate_directory().join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target_directory);
    if release {
        build.arg("--release");
    }
    let status = build.status().expect("cargo runs");
    assert!(
        status.success(),
        "building the second host without the runtime failed: {status}"
    );
    profile_directory.join("examples").join("second_host")
}

fn has_xvfb_run() -> bool {
    Command::new("sh")
        .args(["-c", "command -v xvfb-run"])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// The pump a line names (`... pump=N`).
fn pump_of(line: &str) -> u64 {
    line.rsplit_once("pump=")
        .and_then(|(_, number)| number.trim().parse().ok())
        .unwrap_or_else(|| panic!("no pump in {line:?}"))
}

#[test]
fn a_second_host_without_the_runtime_draws_routes_a_click_resizes_in_step_and_ends() {
    if !has_xvfb_run() {
        skip_or_fail("no `xvfb-run` on PATH (Debian/Ubuntu: apt install xvfb)");
        return;
    }
    if software_context().is_none() {
        return;
    }
    let example = example_binary();
    let output = Command::new("xvfb-run")
        .args(["-a", "-s", "-screen 0 1600x1200x24"])
        .arg(&example)
        .arg("--self-test")
        // X11 under xvfb, whatever session this test runs in.
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env("WINIT_X11_SCALE_FACTOR", "1")
        .env("VILAN_GFX_REPORT", "1")
        .output()
        .expect("xvfb-run starts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let report = format!(
        "status {:?}\n--- stdout\n{stdout}--- stderr\n{stderr}",
        output.status
    );
    assert!(output.status.success(), "the second host failed: {report}");
    let lines: Vec<&str> = stdout.lines().collect();
    let first_frame = lines
        .iter()
        .find(|line| line.starts_with("frame "))
        .unwrap_or_else(|| panic!("no frame was drawn: {report}"));
    assert!(
        first_frame.starts_with("frame 320x200 "),
        "the first frame is the opening size: {report}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("clicked at 100,50 ")),
        "the injected click reached the button's handler at its place: {report}"
    );
    assert!(
        lines.iter().any(|line| line.starts_with("timer fired ")),
        "the element timer fired on the host's alarm: {report}"
    );
    let resized = lines
        .iter()
        .position(|line| line.starts_with("event resized 400x260 "))
        .unwrap_or_else(|| panic!("the resize never reached the program: {report}"));
    let in_step = lines[resized..]
        .iter()
        .find(|line| line.starts_with("frame "))
        .unwrap_or_else(|| panic!("no frame after the resize: {report}"));
    assert!(
        in_step.starts_with("frame 400x260 "),
        "the next frame after the resize is at its size: {report}"
    );
    assert_eq!(
        pump_of(lines[resized]),
        pump_of(in_step),
        "the resize and its frame in one pump (in step): {report}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("last-window-closed ")),
        "the close reached the program's side: {report}"
    );
    assert!(
        lines.last().is_some_and(|line| line.starts_with("exited ")),
        "the program ended after the close: {report}"
    );
    // Presented, not only built: the host's own count, from its report.
    let presented: u64 = stderr
        .lines()
        .find_map(|line| line.strip_prefix("frames presented: "))
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or_else(|| panic!("no exit report: {report}"));
    assert!(
        presented >= 2,
        "the opening frame and the resize's were presented: {report}"
    );
}
