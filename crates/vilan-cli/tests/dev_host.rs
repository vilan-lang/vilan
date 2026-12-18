//! gfx-dev-host.md S4's exit tests: the compiler and the command line put a
//! GPU app on the JavaScript dev host with no internal switch.
//!
//! 1. `vilan run --watch` on a copy of `vilan/examples/ui-counter` (whose
//!    manifest says `backend = "rust"`) in a real X window under
//!    `xvfb-run -a`: the window opens and a click counts; the window is moved
//!    and resized as a person would; an edit to a button's label restarts the
//!    app with the new label at the same place and size; a syntax error
//!    leaves the running app alone (a click still reaches it); the repair
//!    restarts it; the watcher's end ends the app, and no process is left.
//! 2. `vilan run --inspect-brk` on it: a breakpoint on the `.vl` line of a
//!    button's click handler is hit by a click through the X server, a
//!    local's value is read in the paused frame, and the app goes on.
//! 3. R3's info line for `--watch`, `--inspect`, both, and `--backend rust
//!    --watch`, and its absence where nothing was overridden.
//! 4. Each refusal's message: `vilan build --backend js` of a GPU app (R4),
//!    `std::window` on the dev host (R10), deno and bun (R11), an old node, a
//!    missing addon, an addon of another version; and S5's two refusals of a
//!    Linux node the glibc addon cannot load into (a musl build, a glibc older
//!    than 2.28), with the floor itself let through.
//!
//! The window tests run as `ui_node.rs` does: on Linux with `xvfb-run`,
//! `cargo`, `node` and a software Vulkan adapter, skipped otherwise with the
//! reason, and `VILAN_REQUIRE_GFX=1` (the `gfx` leg) turns a skip into a
//! failure. The rest need `node` only, or nothing.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

mod support;

use support::xvfb::{Running, live_in_group};

const TITLE: &str = "vilan ui counter";

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn vilan() -> Command {
    Command::new(env!("CARGO_BIN_EXE_vilan"))
}

fn required() -> bool {
    std::env::var_os("VILAN_REQUIRE_GFX").is_some_and(|value| value != "0")
}

fn may_run(reason: Option<String>) -> bool {
    match reason {
        None => true,
        Some(reason) if required() => {
            panic!("VILAN_REQUIRE_GFX is set, and the dev host's exit test cannot run: {reason}")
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

fn window_tools_missing() -> Option<String> {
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

/// The target directory the other GPU suites build the GPU stack in, shared
/// so it is compiled once (cargo's lock orders the builds).
fn shared_target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("gfx-window/target")
}

fn scratch(test: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("dev-host")
        .join(test);
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("a scratch directory");
    directory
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

/// The addon and the X input injector, built; answers both.
fn addon_and_injector() -> (PathBuf, PathBuf) {
    cargo_build("crates/vilan-rt-gfx-node", &["--lib"]);
    cargo_build("crates/vilan-rt-gfx", &["--example", "x11_input"]);
    (
        shared_target().join("debug/libvilan_rt_gfx_node.so"),
        shared_target().join("debug/examples/x11_input"),
    )
}

/// A copy of `vilan/examples/ui-counter` in `directory`: its manifest (which
/// asks for the native backend) and its source.
fn stage_counter(directory: &Path) -> PathBuf {
    let example = repository_root().join("vilan/examples/ui-counter");
    for file in ["vilan.toml", "main.vl"] {
        std::fs::copy(example.join(file), directory.join(file)).expect("stage the example");
    }
    directory.join("main.vl")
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

/// The process of `group` whose program is `name` (by its executable: node
/// names its main thread, which is what `comm` shows).
fn process_named(group: u32, name: &str) -> Option<u32> {
    live_in_group(group).into_iter().find(|pid| {
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .is_ok_and(|exe| exe.file_name().is_some_and(|file| file == name))
    })
}

/// `vilan` with `arguments` under `xvfb-run`, its standard error merged into
/// its standard output so the test reads the watcher's lines and the
/// program's in the order they came.
fn start_under_xvfb(arguments: &[&str], addon: &Path) -> Running {
    let mut all = vec!["-c", "exec \"$0\" \"$@\" 2>&1", env!("CARGO_BIN_EXE_vilan")];
    all.extend_from_slice(arguments);
    Running::start_in(
        Path::new("sh"),
        &all,
        TITLE,
        &[(
            "VILAN_GFX_NODE_ADDON".to_string(),
            addon.display().to_string(),
        )],
    )
}

/// The first frame's line, or the line saying there is no window (no
/// display, no GPU adapter).
fn first_frame(running: &mut Running, started: Instant) -> String {
    running.wait_until("a first frame", started, |line| {
        line.starts_with("frame 1 ") || line.starts_with("no window: ")
    })
}

fn geometry(running: &Running, injector: &Path) -> String {
    running
        .inject_output(injector, &["props"])
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

fn click(running: &mut Running, injector: &Path, add: &str) {
    let (x, y) = centre(add);
    running.inject(injector, &["move", &x, &y, "press", "release"]);
}

#[test]
fn watch_restarts_a_gpu_app_on_save_with_its_window_where_it_was() {
    if !may_run(window_tools_missing()) {
        return;
    }
    let (addon, injector) = addon_and_injector();
    let directory = scratch("watch");
    let source = stage_counter(&directory);
    let original = std::fs::read_to_string(&source).expect("the source");
    let directory_argument = directory.display().to_string();

    let started = Instant::now();
    let mut running = start_under_xvfb(&["run", "--watch", &directory_argument, "--smoke"], &addon);
    running.wait_for(
        "info: `--watch` runs on the JavaScript dev host; this package's backend is `rust`",
        started,
    );
    let first = first_frame(&mut running, started);
    if first.starts_with("no window: ") && !may_run(Some(first.clone())) {
        return;
    }
    let add = running.wait_for("box add ", started);
    click(&mut running, &injector, &add);
    running.wait_for("click Add one", started);
    running.wait_for("count=1", started);

    // A person moves and resizes the window.
    running.inject(&injector, &["place", "200", "150", "500", "320"]);
    let placed = geometry(&running, &injector);
    assert_eq!(
        placed, "geometry 200 150 500 320",
        "the window was not placed"
    );

    // An edit to a label: the app restarts with it, at the same place.
    std::fs::write(&source, original.replace("\"Add one\"", "\"Add plenty\""))
        .expect("edit the label");
    let saved = Instant::now();
    running.wait_for("[watch] change detected", started);
    running.wait_for("frame 1 ", started);
    let restarted = saved.elapsed();
    let add = running.wait_for("box add ", started);
    assert_eq!(
        geometry(&running, &injector),
        placed,
        "the restarted window is not where the last one was"
    );
    click(&mut running, &injector, &add);
    running.wait_for("click Add plenty", started);
    running.wait_for("count=1", started);
    eprintln!(
        "save to the restarted window's first frame: {} ms",
        restarted.as_millis()
    );

    // A syntax error: the running app is left alone.
    std::fs::write(
        &source,
        original.replace("\"Add one\"", "\"Add plenty\"") + "\nfun broken( {\n",
    )
    .expect("break the source");
    running.wait_for("[watch] the app runs on as it was", started);
    click(&mut running, &injector, &add);
    running.wait_for("click Add plenty", started);
    running.wait_for("count=2", started);

    // The repair restarts it.
    std::fs::write(&source, original.replace("\"Add one\"", "\"Add again\""))
        .expect("repair the source");
    running.wait_for("frame 1 ", started);
    let add = running.wait_for("box add ", started);
    click(&mut running, &injector, &add);
    running.wait_for("click Add again", started);

    // The watcher's end ends the app: SIGTERM to `vilan` alone.
    let group = running.group();
    let watcher = process_named(group, "vilan").expect("the watcher runs");
    let app = process_named(group, "node").expect("the app runs");
    let ending = Instant::now();
    let _ = Command::new("kill")
        .args(["-TERM", &watcher.to_string()])
        .status();
    let (_code, seen, stderr) = running.exit(started);
    let report = format!("{}\n--- stderr\n{stderr}", seen.join("\n"));
    assert!(
        ending.elapsed() < Duration::from_secs(5),
        "the app did not end by itself within the watcher's grace:\n{report}"
    );
    assert!(
        !Path::new(&format!("/proc/{app}")).exists() && live_in_group(group).is_empty(),
        "a process outlived the watcher: {:?}\n{report}",
        live_in_group(group)
    );
    assert!(
        !seen.iter().any(|line| line.contains("panicked")),
        "{report}"
    );
}

/// The inspector client: node's inspector protocol over its WebSocket. It
/// sets ONE breakpoint on a `.vl` line from the program's own map, resumes,
/// prints `armed`, and when the program stops evaluates one expression in
/// the paused frame, prints the verdict as one JSON line and resumes.
const INSPECTOR_CLIENT: &str = r#"
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { SourceMap } from "node:module";

const [, , endpoint, vlFile, vlLineText, expression, budgetText] = process.argv;
const vlLine = Number(vlLineText) - 1;

const BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
function decode(mappings) {
	const segments = [];
	let source = 0, line = 0, column = 0;
	mappings.split(";").forEach((text, generatedLine) => {
		let generatedColumn = 0;
		for (const segment of text.split(",")) {
			if (!segment) continue;
			const fields = [];
			let value = 0, shift = 0;
			for (const character of segment) {
				const digit = BASE64.indexOf(character);
				value += (digit & 31) << shift;
				if (digit & 32) { shift += 5; continue; }
				fields.push(value & 1 ? -(value >> 1) : value >> 1);
				value = 0; shift = 0;
			}
			generatedColumn += fields[0];
			if (fields.length >= 4) {
				source += fields[1]; line += fields[2]; column += fields[3];
				segments.push({ generatedLine, generatedColumn, source, line, column });
			}
		}
	});
	return segments;
}

const fail = (why) => { console.log(JSON.stringify({ error: why })); process.exit(1); };
setTimeout(() => fail("timed out"), Number(budgetText)).unref();

const socket = new WebSocket(endpoint);
let nextId = 1;
const pending = new Map();
const scripts = [];
const pauses = [];
let pauseWaiter = null;
function send(method, params = {}) {
	const id = nextId++;
	socket.send(JSON.stringify({ id, method, params }));
	return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
}
function nextPause() {
	if (pauses.length) return Promise.resolve(pauses.shift());
	return new Promise((resolve) => (pauseWaiter = resolve));
}
socket.onmessage = (event) => {
	const message = JSON.parse(event.data);
	if (message.id && pending.has(message.id)) {
		const { resolve, reject } = pending.get(message.id);
		pending.delete(message.id);
		message.error ? reject(new Error(JSON.stringify(message.error))) : resolve(message.result);
	} else if (message.method === "Debugger.scriptParsed") {
		scripts.push(message.params);
	} else if (message.method === "Debugger.paused") {
		if (pauseWaiter) { const waiter = pauseWaiter; pauseWaiter = null; waiter(message.params); }
		else pauses.push(message.params);
	}
};
socket.onerror = (event) => fail("socket error: " + (event.message || event.type));
socket.onopen = async () => {
	try {
		await send("Runtime.enable");
		await send("Debugger.enable");
		await send("Runtime.runIfWaitingForDebugger");
		const start = await nextPause();
		const script = scripts.find((parsed) => parsed.sourceMapURL && parsed.url.endsWith(".mjs"));
		if (!script) fail("no script names a map");
		const payload = JSON.parse(readFileSync(fileURLToPath(new URL(script.sourceMapURL, script.url)), "utf8"));
		const sourceIndex = payload.sources.findIndex((spelled) => spelled.startsWith("file:") && fileURLToPath(spelled) === vlFile);
		if (sourceIndex < 0) fail("the map does not name " + vlFile + ": " + JSON.stringify(payload.sources));
		const target = decode(payload.mappings).find((segment) => segment.source === sourceIndex && segment.line === vlLine);
		if (!target) fail("no mapping on line " + (vlLine + 1));
		await send("Debugger.setBreakpointByUrl", { url: script.url, lineNumber: target.generatedLine, columnNumber: target.generatedColumn });
		await send("Debugger.resume");
		console.log("armed");
		const paused = await nextPause();
		const frame = paused.callFrames[0];
		const entry = new SourceMap(payload).findEntry(frame.location.lineNumber, frame.location.columnNumber);
		const evaluated = await send("Debugger.evaluateOnCallFrame", { callFrameId: frame.callFrameId, expression });
		console.log(JSON.stringify({
			startReason: start.reason,
			hitBreakpoints: (paused.hitBreakpoints || []).length,
			originalSource: entry.originalSource,
			originalLine: entry.originalLine + 1,
			value: evaluated.result.value,
		}));
		await send("Debugger.resume");
		socket.close();
	} catch (error) {
		fail(String((error && error.stack) || error));
	}
};
"#;

#[test]
fn inspect_stops_a_gpu_app_at_a_breakpoint_in_a_vl_click_handler_and_it_goes_on() {
    if !may_run(window_tools_missing()) {
        return;
    }
    let (addon, injector) = addon_and_injector();
    let directory = scratch("inspect");
    let source = stage_counter(&directory);
    let text = std::fs::read_to_string(&source).expect("the source");
    // The click handler's first line: `log(i"click {name}");`.
    let line = text
        .lines()
        .position(|line| line.trim() == "log(i\"click {name}\");")
        .expect("the click handler's log line")
        + 1;
    let client = directory.join("client.mjs");
    std::fs::write(&client, INSPECTOR_CLIENT).expect("write the client");
    let directory_argument = directory.display().to_string();

    let started = Instant::now();
    let mut running = start_under_xvfb(
        &[
            "run",
            "--inspect-brk=127.0.0.1:0",
            &directory_argument,
            "--smoke",
        ],
        &addon,
    );
    running.wait_for(
        "info: `--inspect-brk` runs on the JavaScript dev host; this package's backend is `rust`",
        started,
    );
    let listening = running.wait_for("ws://", started);
    let endpoint = listening[listening.find("ws://").expect("an endpoint")..]
        .trim()
        .to_string();
    let entry = std::fs::canonicalize(&source).expect("the source's path");
    let mut inspector = Command::new("node")
        .arg(&client)
        .arg(&endpoint)
        .arg(&entry)
        .arg(line.to_string())
        .arg("name")
        .arg(support::run_liveness().as_millis().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the inspector client");
    let mut verdicts = BufReader::new(inspector.stdout.take().expect("piped")).lines();
    let armed = verdicts.next().and_then(Result::ok).unwrap_or_default();
    assert_eq!(armed, "armed", "the client did not set its breakpoint");

    let first = first_frame(&mut running, started);
    if first.starts_with("no window: ") && !may_run(Some(first.clone())) {
        let _ = inspector.kill();
        let _ = inspector.wait();
        return;
    }
    let add = running.wait_for("box add ", started);
    // The click stops the app at the breakpoint; the client reads the local
    // and resumes it.
    click(&mut running, &injector, &add);
    let verdict = verdicts.next().and_then(Result::ok).unwrap_or_default();
    let client_end = inspector.wait_with_output().expect("the client ends");
    assert!(
        client_end.status.success(),
        "the inspector client failed: {verdict}\n{}",
        String::from_utf8_lossy(&client_end.stderr)
    );
    let verdict: serde_json::Value = serde_json::from_str(&verdict).expect("one JSON line");
    assert_eq!(verdict["hitBreakpoints"], 1, "{verdict}");
    assert_eq!(verdict["originalLine"], line, "{verdict}");
    assert!(
        verdict["originalSource"]
            .as_str()
            .is_some_and(|spelled| spelled.ends_with("/main.vl")),
        "{verdict}"
    );
    assert_eq!(verdict["value"], "Add one", "the paused frame's `name`");

    // The app goes on: the handler ran to its end, and a second click counts.
    running.wait_for("click Add one", started);
    running.wait_for("count=1", started);
    click(&mut running, &injector, &add);
    running.wait_for("count=2", started);
    running.inject(&injector, &["close"]);
    let (code, seen, stderr) = running.exit(started);
    assert_eq!(
        code,
        Some(0),
        "closing the window did not end the app cleanly:\n{}\n--- stderr\n{stderr}",
        seen.join("\n")
    );
}

// ------------------------------------------------------------ the info line ---

const PLAIN_PROGRAM: &str = "import std::io::print;\n\nfun main() {\n\tprint(\"ran\");\n}\n";

fn plain_package(test: &str, backend: Option<&str>) -> PathBuf {
    let directory = scratch(test);
    let backend = backend.map_or_else(String::new, |name| format!("backend = \"{name}\"\n"));
    std::fs::write(
        directory.join("vilan.toml"),
        format!("[package]\nname = \"plain\"\nroot = \".\"\n{backend}"),
    )
    .expect("a manifest");
    std::fs::write(directory.join("main.vl"), PLAIN_PROGRAM).expect("a program");
    directory
}

/// The standard error of a `vilan run --watch` up to its first round's
/// program output, the watcher then ended.
fn watch_until_it_ran(directory: &Path, arguments: &[&str]) -> String {
    let mut watcher = vilan()
        .arg("run")
        .args(arguments)
        .arg(".")
        .current_dir(directory)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run vilan");
    let stderr = watcher.stderr.take().expect("piped");
    let stdout = watcher.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<String>>()
    });
    // The program's own line means the round is over: whatever the watcher
    // says about it, it said before starting it. The program has ended by
    // then, so the watcher's end closes the stream.
    let mut program = BufReader::new(stdout).lines();
    let ran = program.next().and_then(Result::ok);
    let _ = watcher.kill();
    let _ = watcher.wait();
    let said = reader.join().expect("the reader").join("\n");
    assert_eq!(ran.as_deref(), Some("ran"), "{said}");
    said
}

#[test]
fn watch_says_it_runs_on_the_dev_host_when_the_manifest_names_rust() {
    let directory = plain_package("info-manifest", Some("rust"));
    let said = watch_until_it_ran(&directory, &["--watch"]);
    // The manifest is named as the system writes a path: `.\vilan.toml` on
    // Windows.
    let manifest = Path::new(".").join("vilan.toml");
    assert!(
        said.starts_with(&format!(
            "info: `--watch` runs on the JavaScript dev host; this package's backend is `rust` \
             ({})",
            manifest.display()
        )),
        "{said}"
    );
}

#[test]
fn watch_says_it_runs_on_the_dev_host_when_the_flag_names_rust() {
    let directory = plain_package("info-flag", None);
    let said = watch_until_it_ran(&directory, &["--backend", "rust", "--watch"]);
    assert!(
        said.starts_with(
            "info: `--watch` runs on the JavaScript dev host; `--backend rust` is for `vilan run` \
             and `vilan build` without them"
        ),
        "{said}"
    );
}

#[test]
fn watch_and_inspect_together_are_named_together() {
    let directory = plain_package("info-both", Some("rust"));
    let said = watch_until_it_ran(&directory, &["--watch", "--inspect=127.0.0.1:0"]);
    assert!(
        said.starts_with(
            "info: `--watch` and `--inspect` run on the JavaScript dev host; this package's \
             backend is `rust`"
        ),
        "{said}"
    );
}

#[test]
fn watch_says_nothing_of_the_dev_host_when_nothing_was_overridden() {
    for (test, backend, flags) in [
        ("quiet-default", None, &["--watch"][..]),
        ("quiet-js", Some("js"), &["--watch"][..]),
        (
            "quiet-flag",
            Some("rust"),
            &["--backend", "js", "--watch"][..],
        ),
    ] {
        let directory = plain_package(test, backend);
        let said = watch_until_it_ran(&directory, flags);
        assert!(
            !said.contains("info:") && said.starts_with("[watch] watching"),
            "{test}: {said}"
        );
    }
}

#[test]
fn inspect_says_it_runs_on_the_dev_host_and_runs_the_program() {
    let directory = plain_package("info-inspect", Some("rust"));
    let output = vilan()
        .args(["run", "--inspect=127.0.0.1:0", "."])
        .current_dir(&directory)
        .output()
        .expect("run vilan");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ran\n");
    assert!(
        said.starts_with(
            "info: `--inspect` runs on the JavaScript dev host; this package's backend is `rust`"
        ),
        "{said}"
    );
}

// --------------------------------------------------------------- refusals ---

/// A package whose program reaches `std::gfx` (`main.vl` from the gfx
/// example), with `extra` added to its manifest.
fn gpu_package(test: &str, extra: &str) -> PathBuf {
    let directory = scratch(test);
    let example = repository_root().join("vilan/examples/gfx");
    std::fs::copy(example.join("main.vl"), directory.join("main.vl")).expect("the program");
    std::fs::write(
        directory.join("vilan.toml"),
        format!("[package]\nname = \"gpu\"\nroot = \".\"\n{extra}"),
    )
    .expect("a manifest");
    directory
}

fn failed_saying(output: &Output, expected: &[&str]) {
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "it did not fail:\n{said}");
    for part in expected {
        assert!(said.contains(part), "no {part:?} in:\n{said}");
    }
}

#[test]
fn a_javascript_build_of_a_gpu_app_is_refused_as_the_dev_host() {
    let directory = gpu_package("refuse-build", "");
    let output = vilan()
        .args(["build", "--backend", "js", "."])
        .current_dir(&directory)
        .output()
        .expect("run vilan");
    failed_saying(
        &output,
        &[
            "this program reaches `std::gfx` (its `__gfx_",
            "a JavaScript build of a GPU app is its dev host, which `vilan run` starts",
            "would name the dev host's addon by a path on this machine",
            "`vilan build --backend rust`",
        ],
    );
    assert!(
        !directory.join("main.mjs").exists(),
        "a refused build wrote a bundle"
    );
}

#[test]
fn deno_and_bun_are_refused_by_name_for_a_gpu_app() {
    for platform in ["deno", "bun"] {
        let directory = gpu_package(&format!("refuse-{platform}"), "");
        let output = vilan()
            .args(["build", "--backend", "js", "--platform", platform, "."])
            .current_dir(&directory)
            .output()
            .expect("run vilan");
        failed_saying(
            &output,
            &[
                &format!("and its platform is `{platform}`"),
                "the JavaScript dev host of a GPU app runs on node only",
            ],
        );
    }
}

#[test]
fn the_webview_shell_stays_native_on_the_dev_host() {
    let directory = scratch("refuse-window");
    std::fs::write(
        directory.join("vilan.toml"),
        "[package]\nname = \"shell\"\nroot = \".\"\n",
    )
    .expect("a manifest");
    std::fs::write(
        directory.join("main.vl"),
        concat!(
            "import std::window::Window;\n\n",
            "fun main() {\n",
            "\tlet _opened = Window::builder(\"http://127.0.0.1:1/\").open();\n",
            "}\n"
        ),
    )
    .expect("a program");
    let output = vilan()
        .args(["run", "--inspect=127.0.0.1:0", "."])
        .current_dir(&directory)
        .env("VILAN_GFX_NODE_ADDON", env!("CARGO_BIN_EXE_vilan"))
        .output()
        .expect("run vilan");
    failed_saying(
        &output,
        &[
            "this program reaches `std::window`",
            "which the JavaScript dev host does not run",
            "`vilan run --backend rust` and without `--watch` or `--inspect`",
        ],
    );
}

#[test]
fn a_missing_addon_is_refused_saying_where_it_looked() {
    let directory = gpu_package("refuse-missing", "");
    let nowhere = directory.join("no-such-addon.so");
    let output = vilan()
        .args(["run", "."])
        .current_dir(&directory)
        .env("VILAN_GFX_NODE_ADDON", &nowhere)
        .output()
        .expect("run vilan");
    failed_saying(
        &output,
        &[
            &format!("`VILAN_GFX_NODE_ADDON` names {}", nowhere.display()),
            "and there is no file there",
        ],
    );

    // Without the override: beside `vilan`, which a link in an empty
    // directory has nothing beside.
    let toolchain = directory.join("toolchain");
    std::fs::create_dir_all(&toolchain).expect("a toolchain directory");
    let linked = toolchain.join(format!("vilan{}", std::env::consts::EXE_SUFFIX));
    if std::fs::hard_link(env!("CARGO_BIN_EXE_vilan"), &linked).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_vilan"), &linked).expect("a copy of vilan");
    }
    let output = Command::new(&linked)
        .args(["run", "."])
        .current_dir(&directory)
        .env_remove("VILAN_GFX_NODE_ADDON")
        .output()
        .expect("run vilan");
    failed_saying(
        &output,
        &[
            "the JavaScript dev host runs GPU apps through a node addon, and this toolchain has \
             none: looked for",
            "An installed toolchain gets it from `vilan upgrade` or by re-running the installer",
            "`scripts/install-dev.sh` installs it beside the binaries it installs",
            "`vilan run --backend rust`",
        ],
    );

    // Another toolchain's addon beside it.
    let (stem, extension) = if cfg!(windows) {
        ("vilan_rt_gfx_node", "dll")
    } else if cfg!(target_os = "macos") {
        ("libvilan_rt_gfx_node", "dylib")
    } else {
        ("libvilan_rt_gfx_node", "so")
    };
    std::fs::write(toolchain.join(format!("{stem}-0.1.0.{extension}")), b"").expect("an old addon");
    let output = Command::new(&linked)
        .args(["run", "."])
        .current_dir(&directory)
        .env_remove("VILAN_GFX_NODE_ADDON")
        .output()
        .expect("run vilan");
    failed_saying(
        &output,
        &[
            &format!(
                "needs the node addon of vilan {}",
                env!("CARGO_PKG_VERSION")
            ),
            "holds the one of vilan 0.1.0",
        ],
    );
}

/// `vilan run` of a GPU app under a node that `preload` (a `--require`d
/// script) dresses up as another; answers what it said, which must be a
/// refusal without a stack. Any file stands in for the addon: every refusal
/// here comes before it is opened.
fn refused_under_a_node_that(test: &str, preload: &str) -> Option<Output> {
    if found("node").is_none() {
        eprintln!("skipped: no `node` on PATH");
        return None;
    }
    let directory = gpu_package(test, "");
    let script = directory.join("stand-in.cjs");
    std::fs::write(&script, preload).expect("the stand-in");
    let output = vilan()
        .args(["run", "."])
        .current_dir(&directory)
        .env("VILAN_GFX_NODE_ADDON", env!("CARGO_BIN_EXE_vilan"))
        // With `/`: inside the quotes `NODE_OPTIONS` reads a `\` as an escape,
        // which ate every separator of a Windows path.
        .env(
            "NODE_OPTIONS",
            format!(
                "--require \"{}\"",
                script.display().to_string().replace('\\', "/")
            ),
        )
        .output()
        .expect("run vilan");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        !said.contains("    at "),
        "the refusal came with a stack:\n{said}"
    );
    Some(output)
}

#[test]
fn an_old_node_is_refused_saying_what_it_offers_and_what_is_needed() {
    // node 16 as far as the program can tell.
    let Some(output) = refused_under_a_node_that(
        "refuse-node",
        "Object.defineProperty(process, \"versions\", { value: { ...process.versions, napi: \"7\", node: \"16.20.2\" } });\n\
         Object.defineProperty(process, \"version\", { value: \"v16.20.2\" });\n",
    ) else {
        return;
    };
    failed_saying(
        &output,
        &[
            "error: the `std::gfx` dev host needs N-API 8 (node 18 or later), and this node \
             (v16.20.2) offers N-API 7: install node 18 or later",
        ],
    );
}

/// A node on Linux, whose diagnostic report says `glibc` (a version) or not
/// (`null`: a musl build's report has no `glibcVersionRuntime`). The platform
/// is Linux's on every system, so the pins run on Windows and macOS too,
/// where the check itself never fires for a real node.
fn a_linux_node_with_glibc(glibc: Option<&str>) -> String {
    let header = match glibc {
        Some(version) => format!("{{ glibcVersionRuntime: \"{version}\" }}"),
        None => "{}".to_string(),
    };
    format!(
        "Object.defineProperty(process, \"platform\", {{ value: \"linux\" }});\n\
         Object.defineProperty(process, \"report\", {{ value: {{ ...process.report, \
         getReport: () => ({{ header: {header} }}) }} }});\n"
    )
}

#[test]
fn a_node_built_against_musl_is_refused_before_the_addon_is_opened() {
    let Some(output) = refused_under_a_node_that("refuse-musl", &a_linux_node_with_glibc(None))
    else {
        return;
    };
    failed_saying(
        &output,
        &[
            "error: the `std::gfx` dev host's addon is a glibc build, and this node (v",
            ") is not built against glibc (a musl build, as on Alpine Linux): run the dev host \
             on a node built against glibc 2.28 or later, or run the app natively with \
             `vilan run --backend rust`",
        ],
    );
}

#[test]
fn a_glibc_older_than_the_floor_is_refused_naming_both_versions() {
    let Some(output) =
        refused_under_a_node_that("refuse-glibc", &a_linux_node_with_glibc(Some("2.17")))
    else {
        return;
    };
    failed_saying(
        &output,
        &[
            "error: the `std::gfx` dev host's addon needs glibc 2.28 or later, and this \
             system's is 2.17: run the app natively with `vilan run --backend rust`",
        ],
    );
}

#[test]
fn a_glibc_at_the_floor_is_let_through_to_the_addon() {
    // 2.28 passes the check, and the stand-in addon (the `vilan` binary) is
    // then opened, which fails in the dynamic loader: the refusal is that
    // failure, not the floor's.
    let Some(output) =
        refused_under_a_node_that("floor-glibc", &a_linux_node_with_glibc(Some("2.28")))
    else {
        return;
    };
    failed_saying(
        &output,
        &["cannot load the `std::gfx` dev host's addon at "],
    );
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!said.contains("needs glibc"), "{said}");
}

#[test]
fn an_addon_of_another_version_is_refused_by_the_loader() {
    if !may_run(window_tools_missing()) {
        return;
    }
    let (addon, _) = addon_and_injector();
    let loader = repository_root().join("crates/vilan-rt-gfx-node/loader.cjs");
    let output = Command::new("node")
        .arg("-e")
        .arg(format!(
            "try {{ require({loader:?}).load({{ addon: {addon:?}, version: \"0.1.0\" }}); }} \
             catch (error) {{ console.log(error.message); process.exit(3); }}",
            loader = loader.display().to_string(),
            addon = addon.display().to_string(),
        ))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .expect("run node");
    let said = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(3), "{said}");
    assert!(
        said.contains(&format!(
            "is version {}, and the program was built by vilan 0.1.0: they must come from the \
             same toolchain",
            env!("CARGO_PKG_VERSION")
        )),
        "{said}"
    );
}
