//! End-to-end CLI tests for the multi-package workspace model (P2) and the
//! single-package multi-entry form (`[entry.<name>]`,
//! proposal/platform-coloring.md §4.2): building a workspace emits one bundle
//! per host member / per entry, the platform-compatibility rule and dependency
//! cycles are rejected, and the retired `[server]`/`[client]` form fails with
//! its migration hint. It also carries B33's cross-package pin
//! (proposal/b33-emission-order.md §1): the canonical initialization order
//! across packages needs a workspace to be observable at all, so it lives here
//! rather than beside the single-file corpus pin.
//!
//! Each test writes a throwaway project tree and drives the built `vilan` binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

mod support;

/// A fresh temp directory for one test's project tree.
fn temp_project(tag: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = support::scratch_root().join(format!(
        "vilan_ws_cli_{tag}_{}_{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Writes `contents` to `dir/relative`, creating parent directories.
fn write(dir: &Path, relative: &str, contents: &str) {
    let path = dir.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// Runs the `vilan` binary with `args`. `std` resolves from the in-repo default.
fn vilan(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(args)
        .output()
        .expect("run vilan")
}

/// As [`vilan`], with `NO_COLOR=1` so warning text can be asserted literally.
fn vilan_plain(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("run vilan")
}

/// Writes a small client/server/common workspace into `dir` (the client and server
/// both `import common::greeting`).
fn write_fullstack_workspace(dir: &Path) {
    write(
        dir,
        "vilan.toml",
        "[project]\npackages = [\"common\", \"client\", \"server\"]\n",
    );
    write(dir, "common/vilan.toml", "[library]\nname = \"common\"\n");
    write(dir, "common/src/lib.vl", "fun greeting(): str { \"hi\" }\n");
    write(
        dir,
        "server/vilan.toml",
        "[package]\nname = \"server\"\ntarget = \"node\"\n\n[package.dependencies]\ncommon = { path = \"../common\" }\n",
    );
    write(
        dir,
        "server/src/main.vl",
        "import std::io::print;\nimport common::greeting;\nfun main() { print(greeting()) }\n",
    );
    write(
        dir,
        "client/vilan.toml",
        "[package]\nname = \"client\"\ntarget = \"browser\"\n\n[package.dependencies]\ncommon = { path = \"../common\" }\n",
    );
    write(
        dir,
        "client/src/main.vl",
        "import common::greeting;\nfun main() { greeting() }\n",
    );
}

#[test]
fn workspace_builds_each_host_member() {
    let dir = temp_project("build");
    write_fullstack_workspace(&dir);
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A bundle per host member; the `none` library is not built on its own.
    assert!(
        dir.join("dist/server.mjs").is_file(),
        "missing dist/server.mjs"
    );
    assert!(
        dir.join("dist/client.js").is_file(),
        "missing dist/client.js"
    );
    assert!(
        !dir.join("dist/common.mjs").exists(),
        "the `none` library should not be built standalone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A command's combined stdout + stderr. Every diagnostic goes to stderr now
/// (windows-support.md §6), but `--stdout` builds and program output do not, so
/// a test asserting on "what the CLI said" still wants both.
fn combined(output: &Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}

#[test]
fn cross_platform_library_module_is_rejected_without_cascade() {
    // A browser app imports a module that lives only in a library's `process` layer:
    // the cross-platform import is a recoverable error (the build fails) — but the
    // module still loads for typing, so `feature` resolves and there's no
    // unresolved-name cascade (L1).
    let dir = temp_project("compat");
    write(
        dir.as_path(),
        "platlib/vilan.toml",
        "[library]\nname = \"platlib\"\n\n[library.layer.process]\nplatform = [\"@process\"]\n",
    );
    write(dir.as_path(), "platlib/src/lib.vl", "");
    write(
        dir.as_path(),
        "platlib/src/process/feature.vl",
        "fun value(): i32 { 1 }\n",
    );
    write(
        &dir,
        "web/vilan.toml",
        "[package]\nname = \"web\"\ntarget = \"browser\"\n\n[package.dependencies]\nplatlib = { path = \"../platlib\" }\n",
    );
    write(
        &dir,
        "web/src/main.vl",
        "import platlib::feature::value;\nfun main() { value() }\n",
    );
    let output = vilan(&["build", dir.join("web").to_str().unwrap()]);
    assert!(
        !output.status.success(),
        "expected a cross-platform failure"
    );
    let text = combined(&output);
    assert!(
        text.contains("requires the `process` layer of `platlib`") && text.contains("main → value"),
        "expected a chain-rendered coloring violation: {text}"
    );
    assert!(
        !text.contains("cannot find"),
        "the module should still type-check (no cascade): {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_package_dependency_is_allowed_and_colors_inferentially() {
    // Platform coloring's blessed shape (platform-coloring.md §7.3): an app
    // may depend on a `[package]`. Its neutral items are reachable from any
    // build; reaching a function that touches platform std is the chain
    // diagnostic — the dependency's `target` declares its entry, not a gate.
    let dir = temp_project("pkgdep");
    write(
        dir.as_path(),
        "applib/vilan.toml",
        "[package]\nname = \"applib\"\ntarget = \"node\"\n",
    );
    write(dir.as_path(), "applib/src/main.vl", "fun main() {}\n");
    write(
        dir.as_path(),
        "applib/src/util.vl",
        "import std::fs::write_file;\nfun neutral(): i32 { 2 }\nfun save() { write_file(\"x\", \"y\") }\n",
    );
    write(
        &dir,
        "web/vilan.toml",
        "[package]\nname = \"web\"\ntarget = \"browser\"\n\n[package.dependencies]\napplib = { path = \"../applib\" }\n",
    );
    // Reaching the neutral item from the browser: fine.
    write(
        &dir,
        "web/src/main.vl",
        "import applib::util::neutral;\nfun main() { neutral(); }\n",
    );
    let output = vilan(&["build", dir.join("web").to_str().unwrap()]);
    assert!(
        output.status.success(),
        "a neutral package-dependency item should build for the browser: {}",
        combined(&output)
    );
    // Reaching the fs-colored item: the chain diagnostic.
    write(
        &dir,
        "web/src/main.vl",
        "import applib::util::save;\nfun main() { save(); }\n",
    );
    let output = vilan(&["build", dir.join("web").to_str().unwrap()]);
    assert!(!output.status.success(), "expected a coloring violation");
    let text = combined(&output);
    assert!(
        text.contains("requires the `@process` platform its file declares")
            && text.contains("main → save"),
        "expected the chain diagnostic: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dependency_cycle_is_rejected() {
    // App `web` → library `liba` → library `libb` → `liba` (a cycle).
    let dir = temp_project("cycle");
    write(
        &dir,
        "web/vilan.toml",
        "[package]\nname = \"web\"\ntarget = \"node\"\n\n[package.dependencies]\nliba = { path = \"../liba\" }\n",
    );
    write(
        &dir,
        "web/src/main.vl",
        "import liba::va;\nfun main() { va() }\n",
    );
    write(
        &dir,
        "liba/vilan.toml",
        "[library]\nname = \"liba\"\n\n[library.dependencies]\nlibb = { path = \"../libb\" }\n",
    );
    write(&dir, "liba/src/lib.vl", "fun va(): i32 { 1 }\n");
    write(
        &dir,
        "libb/vilan.toml",
        "[library]\nname = \"libb\"\n\n[library.dependencies]\nliba = { path = \"../liba\" }\n",
    );
    write(&dir, "libb/src/lib.vl", "fun vb(): i32 { 1 }\n");
    let output = vilan(&["check", dir.join("web").to_str().unwrap()]);
    assert!(!output.status.success(), "expected a cycle failure");
    let text = combined(&output);
    assert!(text.contains("cycle"), "unexpected output: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes a two-entry single package (§4.2): a browser `client` and a node
/// `server`, sharing a `pkg::store` module whose `load` reaches `std::fs`.
/// Only the server calls `load` — the shape a full-stack app actually has.
fn write_multi_entry_package(dir: &Path) {
    write(
        dir,
        "vilan.toml",
        "[package]\nname = \"app\"\n\n[entry.client]\ntarget = \"browser\"\n\n[entry.server]\n",
    );
    write(
        dir,
        "src/store.vl",
        "import std::fs;\n\nfun load(): bool {\n\tfs::stat(\"state\").is_some()\n}\n",
    );
    write(
        dir,
        "src/server.vl",
        "import std::io::print;\nimport pkg::store::load;\n\nfun main() {\n\tif load() { print(\"loaded\") } else { print(\"fresh\") }\n}\n",
    );
    write(
        dir,
        "src/client.vl",
        "import std::io::print;\n\nfun main() {\n\tprint(\"ui\");\n}\n",
    );
}

#[test]
fn a_multi_entry_package_builds_every_entry_into_dist() {
    // `[entry.<name>]` lowers onto the workspace orchestration: one
    // `dist/<name>` per entry, each compiled for its own target — the
    // node-only `store.load` is fine because the client never reaches it.
    let dir = temp_project("entries");
    write_multi_entry_package(&dir);
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "multi-entry build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        dir.join("dist/server.mjs").is_file(),
        "missing dist/server.mjs"
    );
    assert!(
        dir.join("dist/client.js").is_file(),
        "missing dist/client.js"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_superseded_generation_left_in_dist_is_warned_about_not_swept() {
    // E92: a project last built before v0.33.0's artifact rename rebuilds
    // clean on the current toolchain and leaves the OLD `dist/server.js`
    // beside the new `dist/server.mjs` — nothing removed or flagged it, so a
    // script, Dockerfile, or process manager still saying `node
    // dist/server.js` kept launching the superseded application silently.
    // The build now WARNS, naming both generations. It deliberately does not
    // delete: no record proves the build wrote the old file (pre-rename
    // builds recorded nothing), and `dist/` is not exclusively the build's
    // directory.
    let dir = temp_project("superseded_generation");
    write_multi_entry_package(&dir);
    // The pre-rename generation, as a 0.32.x build would have left it.
    write(&dir, "dist/server.js", "stale generation\n");
    let output = vilan_plain(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("looks superseded by"),
        "expected the superseded-generation warning, got: {stderr}"
    );
    assert!(
        stderr.contains("server.js") && stderr.contains("server.mjs"),
        "the warning must name both generations, got: {stderr}"
    );
    // Warned, not swept — and the current generation was written.
    assert!(
        dir.join("dist/server.js").is_file(),
        "the stale file must be left in place (warned, never deleted)"
    );
    assert!(
        dir.join("dist/server.mjs").is_file(),
        "missing the current artifact"
    );
    // With the stale generation removed, a rebuild is quiet again.
    std::fs::remove_file(dir.join("dist/server.js")).unwrap();
    let output = vilan_plain(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "rebuild failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("looks superseded by"),
        "a clean dist must not warn: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_leg_retargeted_off_node_warns_about_its_stranded_mjs() {
    // The symmetric direction of E92's drift: a leg that used to build for a
    // process target leaves `dist/<name>.mjs` behind when it is retargeted to
    // the browser — the same one-namespace rule (`dist/<name>.*` belongs to
    // one leg per build) makes the surviving other-classification sibling a
    // superseded generation whichever way the rename went.
    let dir = temp_project("retargeted_leg");
    write_multi_entry_package(&dir);
    write(&dir, "dist/client.mjs", "stale generation\n");
    let output = vilan_plain(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("looks superseded by") && stderr.contains("client.mjs"),
        "expected the superseded-generation warning for client.mjs, got: {stderr}"
    );
    assert!(
        dir.join("dist/client.mjs").is_file(),
        "the stale file must be left in place (warned, never deleted)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- B86b: the emitted bundle declares its module kind ------------------------
//
// Vilan emits ESM. A process runtime decides ESM-vs-CommonJS BEFORE running a
// file, from its extension, and only falls back to sniffing the source — and
// the sniff cannot see vilan's output, because the emitter parenthesizes await
// operands and `await (x)` is valid CommonJS (a call to a function named
// `await`). Programs were rescued only by the `import` line a Node extern
// happens to emit; an extern-free one died with `ReferenceError: await is not
// defined` (`top-level-await.md` §1.4/§8.1). The extension states the
// classification instead of leaving it to be guessed.

#[test]
fn a_process_leg_is_written_mjs_and_a_browser_leg_js() {
    // The boundary, per leg and in one program: the ruling names the process
    // legs, and the browser keeps `.js` because a `<script type="module">` tag
    // declares the module at the load site — no extension carries that weight.
    let dir = temp_project("leg_extensions");
    write_multi_entry_package(&dir);
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        dir.join("dist/server.mjs").is_file(),
        "the node entry must be written `.mjs`, so the runtime classifies it"
    );
    assert!(
        !dir.join("dist/server.js").exists(),
        "the node entry must NOT also be written `.js`"
    );
    assert!(
        dir.join("dist/client.js").is_file(),
        "the browser entry keeps `.js` — its `<script type=\"module\"` tag classifies it"
    );
    assert!(
        !dir.join("dist/client.mjs").exists(),
        "the browser entry must NOT be renamed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lone_package_writes_its_bundle_mjs() {
    // `build_single` takes the same rule: a bare file / single-entry package
    // is a node build, and `node <entry>.js` in a directory with no
    // `package.json` is exactly the classification that failed.
    let dir = temp_project("single_extension");
    write(&dir, "vilan.toml", "[package]\nname = \"solo\"\n");
    write(
        &dir,
        "src/main.vl",
        "import std::io::print;\n\nfun main() {\n\tprint(\"solo\");\n}\n",
    );
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        dir.join("src/main.mjs").is_file(),
        "missing src/main.mjs; got: {:?}",
        std::fs::read_dir(dir.join("src"))
            .map(|entries| entries.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
    );
    assert!(
        !dir.join("src/main.js").exists(),
        "the `.js` name must be gone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_emitted_node_bundle_is_classified_as_esm() {
    // The defect end to end, not merely the filename. An extern-free bundle
    // carries no `import` line, so nothing tips Node off; appending the exact
    // construct that defeated detection — a PARENTHESIZED top-level await,
    // which parses cleanly as CommonJS — asks the runtime what it decided.
    //
    // Differential, so the pin cannot pass vacuously: the same bytes under
    // `.js` must still fail. If that arm ever goes green, the classification
    // stopped depending on the extension and this pin has stopped testing it.
    let dir = temp_project("esm_classification");
    write(&dir, "vilan.toml", "[package]\nname = \"bare\"\n");
    write(
        &dir,
        "src/main.vl",
        "import std::io::print;\n\nfun main() {\n\tprint(\"bare\");\n}\n",
    );
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bundle = dir.join("src/main.mjs");
    let emitted = std::fs::read_to_string(&bundle).expect("read emitted bundle");
    assert!(
        !emitted.contains("import "),
        "this fixture must stay extern-free — an `import` line is an ESM \
         marker and would mask the classification"
    );
    let probe = format!(
        "{emitted}\nconst __probe = await (Promise.resolve(41));\nconsole.log(__probe + 1);\n"
    );

    let run = |path: &Path| -> Output {
        std::fs::write(path, &probe).expect("write probe");
        Command::new("node").arg(path).output().expect("run node")
    };

    let as_module = run(&dir.join("src/probe.mjs"));
    assert!(
        as_module.status.success() && String::from_utf8_lossy(&as_module.stdout).contains("42"),
        "the `.mjs` bundle was not classified as ESM:\n{}",
        String::from_utf8_lossy(&as_module.stderr)
    );

    let as_script = run(&dir.join("src/probe.js"));
    assert!(
        !as_script.status.success()
            && String::from_utf8_lossy(&as_script.stderr).contains("await is not defined"),
        "the same bytes under `.js` were expected to fail CommonJS classification \
         — if this passes, the extension is no longer what decides, and the pin \
         above proves nothing:\n{}",
        String::from_utf8_lossy(&as_script.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_picks_the_single_node_entry() {
    // `vilan run` on a multi-entry package builds everything, then runs the
    // one node entry (the workspace rule, unchanged).
    let dir = temp_project("entries_run");
    write_multi_entry_package(&dir);
    let output = vilan(&["run", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("fresh"), "server should run: {stdout}");
    assert!(
        dir.join("dist/client.js").is_file(),
        "run should have built the client bundle first"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_colors_each_entry_against_its_own_target() {
    // `vilan check` checks every entry, always (§7 decision 4). The same
    // package is clean until the CLIENT entry reaches the store — then the
    // browser build fails with the coloring chain while the server stays fine.
    let dir = temp_project("entries_check");
    write_multi_entry_package(&dir);
    let clean = vilan(&["check", dir.to_str().unwrap()]);
    assert!(
        clean.status.success(),
        "clean check failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    write(
        &dir,
        "src/client.vl",
        "import std::io::print;\nimport pkg::store::load;\n\nfun main() {\n\tif load() { print(\"?\") }\n}\n",
    );
    let violating = vilan(&["check", dir.to_str().unwrap()]);
    assert!(
        !violating.status.success(),
        "the client's reach into `std::fs` must fail the browser entry"
    );
    let text = combined(&violating);
    assert!(
        text.contains("requires the `@process` platform its file declares")
            && text.contains("cannot run on `browser`"),
        "unexpected output: {text}"
    );
    assert!(
        text.contains("main → load → stat (std::fs)"),
        "the chain should name the path: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn colliding_output_names_are_rejected() {
    // A workspace member named `app` (node) and a sibling's `[entry.app]`
    // (browser) — rejected at lowering instead of silently racing. Since the
    // extension is now the platform's these two no longer overwrite the same
    // BUNDLE, but everything keyed by the bare name beside it still collides
    // (`dist/app.css`, `dist/app.chunks.json`), so the name rule stands.
    let dir = temp_project("collide");
    write(
        &dir,
        "vilan.toml",
        "[project]\npackages = [\"app\", \"site\"]\n",
    );
    write(&dir, "app/vilan.toml", "[package]\nname = \"app\"\n");
    write(&dir, "app/src/main.vl", "fun main() { }\n");
    write(
        &dir,
        "site/vilan.toml",
        "[package]\nname = \"site\"\n\n[entry.app]\ntarget = \"browser\"\n",
    );
    write(&dir, "site/src/app.vl", "fun main() { }\n");
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(!output.status.success(), "expected a collision failure");
    let text = combined(&output);
    assert!(text.contains("dist/app.*"), "unexpected output: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_retired_server_client_form_fails_with_the_migration_hint() {
    // The old top-level pair doesn't lower any more — it names its
    // replacement instead of building.
    let dir = temp_project("retired");
    write(
        &dir,
        "vilan.toml",
        "[server]\nentry = \"server.vl\"\n[client]\nentry = \"client.vl\"\n",
    );
    write(
        &dir,
        "server.vl",
        "import std::io::print;\nfun main() { print(1) }\n",
    );
    write(&dir, "client.vl", "fun main() { }\n");
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(!output.status.success(), "the retired form must not build");
    let text = combined(&output);
    assert!(
        text.contains("[entry.server]"),
        "the error should name the replacement: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standalone_library_check_verifies_the_platform_contract() {
    // A `[library]` has no fixed platform: `vilan check` verifies its contract (every
    // module's `pkg::` imports resolve across the platforms its layer serves) rather
    // than a single-platform build — and `vilan build` rejects it (a library is built
    // only as a dependency).
    let dir = temp_project("contract");
    write(
        dir.as_path(),
        "vilan.toml",
        "[library]\nname = \"lib\"\n\n[library.layer.process]\nplatform = [\"@process\"]\n",
    );
    write(dir.as_path(), "src/lib.vl", "");
    write(dir.as_path(), "src/util.vl", "fun util(): i32 { 1 }\n");
    write(
        dir.as_path(),
        "src/process/service.vl",
        "import pkg::util::util;\nfun service(): i32 { util() }\n",
    );
    let check = vilan(&["check", dir.to_str().unwrap()]);
    assert!(
        check.status.success(),
        "a well-formed library's contract should pass: {}",
        combined(&check)
    );
    let build = vilan(&["build", dir.to_str().unwrap()]);
    assert!(!build.status.success(), "a `[library]` is not buildable");
    assert!(
        combined(&build).contains("[library]"),
        "unexpected build output: {}",
        combined(&build)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standalone_library_check_flags_a_contract_violation() {
    // A base module (serves every platform) importing a process-only module is a
    // completeness violation (the browser can't provide it); `vilan check` reports it
    // and fails.
    let dir = temp_project("contract_bad");
    write(
        dir.as_path(),
        "vilan.toml",
        "[library]\nname = \"lib\"\n\n[library.layer.process]\nplatform = [\"@process\"]\n",
    );
    write(dir.as_path(), "src/lib.vl", "");
    write(
        dir.as_path(),
        "src/core.vl",
        "import pkg::feature::feature;\nfun core(): i32 { feature() }\n",
    );
    write(
        dir.as_path(),
        "src/process/feature.vl",
        "fun feature(): i32 { 1 }\n",
    );
    let output = vilan(&["check", dir.to_str().unwrap()]);
    assert!(!output.status.success(), "expected a contract violation");
    let text = combined(&output);
    assert!(
        text.contains("not available for") && text.contains("browser"),
        "unexpected output: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_parse_error_inside_a_package_module_fails_the_build_loudly() {
    // Package modules (std, libraries, `pkg::` siblings) load through the
    // error-recovering parser: a syntax error used to be silently swallowed —
    // the recovered `Node::Error` compiled to *nothing*, so the module built
    // with the broken statements simply gone. It must fail, naming the file
    // and position.
    let dir = temp_project("module-parse-error");
    write(dir.as_path(), "vilan.toml", "[package]\nname = \"app\"\n");
    write(
        dir.as_path(),
        "src/main.vl",
        "import pkg::util::util;\nfun main() { let _ = util(); }\n",
    );
    write(
        dir.as_path(),
        "src/util.vl",
        "fun util(): i32 { 1 }\nfun broken( {\n",
    );
    let build = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        !build.status.success(),
        "a module with a parse error must not build"
    );
    let output = combined(&build);
    // B446: the parameter list's located demand — a name, or its `)` — at the
    // `{` it found instead, which `recover_statement` ranks above the bare
    // "unclosed `(`" this said while the binder recorded nothing.
    assert!(
        output.contains("found '{' expected a name or ')'"),
        "the diagnostic should say what is wrong: {output}"
    );
    // E100: the position is a SPAN now, not prose, so the terminal renders the
    // module's own file at the real line and column with a caret under it —
    // this used to read `parse error in \u{60}…/util.vl\u{60}: line 2, column 11`
    // hung off an empty span at line 1.
    assert!(
        output.contains("util.vl:2:13"),
        "the diagnostic should locate the broken module: {output}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// B74: a duplicate inherent STATIC across two modules. The cross-file half of
// the diagnostic — the `by module '…'` clause and the note that carries its own
// source — needs two files to be observable at all, so it lives here rather
// than beside the single-source pins in the `inference` suite. This is also the shape
// the hazard actually takes in the wild: nobody writes two colliding `new`s on
// one screen, they write one in each of two modules and never see that one is
// dead.
#[test]
fn a_duplicate_static_across_modules_names_the_other_module() {
    let dir = temp_project("duplicate-static");
    write(dir.as_path(), "vilan.toml", "[package]\nname = \"app\"\n");
    write(
        dir.as_path(),
        "src/shape.vl",
        "struct Bag { n: i32 }\n\nimpl Bag {\n\tfun new(): Bag { Bag { n = 1 } }\n}\n",
    );
    write(
        dir.as_path(),
        "src/main.vl",
        "import pkg::shape::Bag;\n\nimpl Bag {\n\tfun new(): Bag { Bag { n = 2 } }\n}\n\n\
         fun main() { let bag = Bag::new(); }\n",
    );
    let build = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        !build.status.success(),
        "two impls declaring `new` for one subject must not build"
    );
    let output = combined(&build);
    assert!(
        output.contains("'new' is already defined for 'Bag'"),
        "the duplicate should be reported: {output}"
    );
    assert!(
        output.contains("by module 'shape'"),
        "the message should say which module holds the other one: {output}"
    );
    assert!(
        output.contains("'new' is already defined here"),
        "the note should point at the first declaration: {output}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// B112: a check that runs after `build()` renders in the file its span indexes
// into. R10 collects its candidates during the walk and reports them long after,
// where the analyzer's "current file" is the entry — so a written `List<Guard>`
// in an imported module was rendered against `main.vl`, drawing its label over
// whatever the entry happened to hold at the module's offsets. The terminal
// rendering is the half only a real two-file build can show (the file name comes
// out of `Program::diagnostic_source`), so it lives here beside B74's.
#[test]
fn a_post_build_violation_in_a_module_renders_in_that_module() {
    let dir = temp_project("post-build-attribution");
    write(dir.as_path(), "vilan.toml", "[package]\nname = \"app\"\n");
    write(
        dir.as_path(),
        "src/store.vl",
        "export *;\n\nimport std::io::print;\nimport std::drop::Drop;\n\
         [resource] struct Guard { label: str }\n\
         impl Guard with Drop { fun drop(&mut self) { print(self.label); } }\n\n\
         fun keep() {\n\tmut arr: List<Guard> = [];\n}\n",
    );
    write(
        dir.as_path(),
        "src/main.vl",
        "import pkg::store::keep;\n\nfun main() { keep(); }\n",
    );
    let build = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        !build.status.success(),
        "a `List` of a resource must not build"
    );
    let output = combined(&build);
    assert!(
        output.contains("cannot hold the resource `Guard`"),
        "R10 should be reported: {output}"
    );
    assert!(
        output.contains("store.vl"),
        "the diagnostic should render in the module that wrote it: {output}"
    );
    assert!(
        !output.contains("main.vl"),
        "and not in the entry, which has nothing wrong with it: {output}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// Block-scoped imports (backlog H2), the multi-package path: a dependency and a
// `pkg::` sibling referenced ONLY inside function bodies must still seed the
// loader's reachable set — `collect_module_refs` finds references at any depth.
#[test]
fn body_scoped_imports_load_dependencies_and_siblings() {
    let dir = temp_project("body_imports");
    write(
        &dir,
        "vilan.toml",
        "[project]\npackages = [\"common\", \"server\"]\n",
    );
    write(&dir, "common/vilan.toml", "[library]\nname = \"common\"\n");
    write(
        &dir,
        "common/src/lib.vl",
        "fun greeting(): str { \"hi\" }\n",
    );
    write(
        &dir,
        "server/vilan.toml",
        "[package]\nname = \"server\"\ntarget = \"node\"\n\n[package.dependencies]\ncommon = { path = \"../common\" }\n",
    );
    write(
        &dir,
        "server/src/main.vl",
        "import std::io::print;\n\nfun main() {\n    import common::greeting;\n    import pkg::helper;\n    print(greeting());\n    print(helper::tagline());\n}\n",
    );
    write(
        &dir,
        "server/src/helper.vl",
        "fun tagline(): str { \"from a sibling\" }\n",
    );
    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = Command::new("node")
        .arg(dir.join("dist/server.mjs"))
        .output()
        .expect("run node");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "hi\nfrom a sibling\n",
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
}

// The §4.2 completeness check sees imports at any depth (backlog H2): a base
// module smuggling a process-only module through a FUNCTION-BODY import is the
// same violation as a top-level one.
#[test]
fn standalone_library_check_flags_a_body_scoped_violation() {
    let dir = temp_project("contract_body");
    write(
        dir.as_path(),
        "vilan.toml",
        "[library]\nname = \"lib\"\n\n[library.layer.process]\nplatform = [\"@process\"]\n",
    );
    write(dir.as_path(), "src/lib.vl", "");
    write(
        dir.as_path(),
        "src/core.vl",
        "fun core(): i32 {\n    import pkg::feature::feature;\n    feature()\n}\n",
    );
    write(
        dir.as_path(),
        "src/process/feature.vl",
        "fun feature(): i32 { 1 }\n",
    );
    let output = vilan(&["check", dir.to_str().unwrap()]);
    assert!(!output.status.success(), "expected a contract violation");
    let text = combined(&output);
    assert!(
        text.contains("not available for") && text.contains("browser"),
        "unexpected output: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The docs walkthrough app (docs/guide/walkthrough.md quotes its files) must
/// keep building — it is the book's capstone example.
#[test]
fn the_walkthrough_example_builds() {
    let example =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vilan/examples/walkthrough");
    let output = vilan(&["build", example.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "walkthrough build failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(example.join("dist/client.js").is_file());
    assert!(example.join("dist/client.css").is_file());
    assert!(example.join("dist/server.mjs").is_file());
}

// --- A15's follow-up: the manifest-designated default `run` entry -----------

/// A node entry whose stdout says which leg ran.
fn marker_source(marker: &str) -> String {
    format!("import std::io::print;\n\nfun main() {{\n\tprint(\"{marker}\");\n}}\n")
}

#[test]
fn a_workspace_runs_its_designated_default_member() {
    // Two node members, so `run` used to demand `--entry`; `[project]
    // default-entry` designates one and the flag becomes optional.
    let dir = temp_project("default_member");
    write(
        &dir,
        "vilan.toml",
        "[project]\npackages = [\"api\", \"jobs\"]\ndefault-entry = \"jobs\"\n",
    );
    write(&dir, "api/vilan.toml", "[package]\nname = \"api\"\n");
    write(&dir, "api/src/main.vl", &marker_source("API_RAN"));
    write(&dir, "jobs/vilan.toml", "[package]\nname = \"jobs\"\n");
    write(&dir, "jobs/src/main.vl", &marker_source("JOBS_RAN"));

    let designated = vilan(&["run", dir.to_str().unwrap()]);
    let text = combined(&designated);
    assert!(
        designated.status.success() && text.contains("JOBS_RAN") && !text.contains("API_RAN"),
        "the designated member should have run: {text}"
    );

    // The flag still wins — a one-off overrides the standing designation.
    let overridden = vilan(&["run", "--entry", "api", dir.to_str().unwrap()]);
    let text = combined(&overridden);
    assert!(
        overridden.status.success() && text.contains("API_RAN") && !text.contains("JOBS_RAN"),
        "`--entry` should override the manifest: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_multi_entry_package_runs_its_designated_default_entry() {
    // The other shape with the same problem: one package, several node
    // `[entry.<name>]` sections. The same key, on `[package]`.
    let dir = temp_project("default_entry");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n\
         [entry.server]\n\n[entry.probe]\n",
    );
    write(&dir, "src/server.vl", &marker_source("SERVER_RAN"));
    write(&dir, "src/probe.vl", &marker_source("PROBE_RAN"));

    let output = vilan(&["run", dir.to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success() && text.contains("SERVER_RAN") && !text.contains("PROBE_RAN"),
        "the designated entry should have run: {text}"
    );
    // The non-selected entry still compiles into the project.
    assert!(dir.join("dist/probe.mjs").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_undesignated_multi_node_project_names_both_ways_to_choose() {
    let dir = temp_project("undesignated");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\n\n[entry.server]\n\n[entry.probe]\n",
    );
    write(&dir, "src/server.vl", &marker_source("SERVER_RAN"));
    write(&dir, "src/probe.vl", &marker_source("PROBE_RAN"));

    let output = vilan(&["run", dir.to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success()
            && text.contains("--entry <name>")
            && text.contains("`[package] default-entry`")
            && text.contains("probe, server"),
        "unexpected output: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- A9: `[build] run` hooks ------------------------------------------------

#[test]
fn a_build_hook_runs_before_the_build_that_consumes_it() {
    // The ordering is observable, not asserted: the hook GENERATES a module the
    // entry imports. If hooks ran after the build (or not at all), the compile
    // would fail on the missing module.
    let dir = temp_project("hook_before");
    // The hook runs through the PLATFORM shell (the A9 design), so the fixture's
    // command is per-platform: `printf` does not exist in cmd. cmd's `echo`
    // emits a trailing space + CRLF — both trivia to the compiler, so the
    // generated module still parses (the windows CI leg caught the original
    // printf-only fixture).
    let hook = if cfg!(windows) {
        "run = \"echo fun generated(): i32 { 41 }> src/generated.vl\"\n"
    } else {
        "run = \"printf 'fun generated(): i32 { 41 }\\n' > src/generated.vl\"\n"
    };
    write(
        &dir,
        "vilan.toml",
        &format!("[package]\nname = \"app\"\n\n[build]\n{hook}"),
    );
    write(
        &dir,
        "src/main.vl",
        "import std::io::print;\nimport pkg::generated::generated;\n\
         fun main() { print(generated() + 1) }\n",
    );
    // The generated module does not exist yet — only the hook creates it.
    assert!(!dir.join("src/generated.vl").exists());

    let output = vilan(&["run", dir.to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success() && text.contains("42"),
        "the hook should have produced the module the build consumed: {text}"
    );
    assert!(dir.join("src/generated.vl").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failing_build_hook_fails_the_build_and_names_the_command() {
    let dir = temp_project("hook_fails");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\n\n[build]\nrun = [\"exit 3\", \"touch never-reached\"]\n",
    );
    write(&dir, "src/main.vl", &marker_source("APP_RAN"));

    let output = vilan(&["build", dir.to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("exit 3"),
        "the failure should name the command: {text}"
    );
    // The build never happened, and neither did the hook after the failing one.
    assert!(!dir.join("src/main.mjs").exists());
    assert!(!dir.join("never-reached").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hooks_run_in_declaration_order_from_the_manifests_directory() {
    // Sequential, in order, with the manifest's directory as the working
    // directory — so a relative path in a hook means what it says in the file
    // that declares it.
    let dir = temp_project("hook_order");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\n\n[build]\n\
         run = [\"echo one > order.txt\", \"echo two >> order.txt\"]\n",
    );
    write(&dir, "src/main.vl", &marker_source("APP_RAN"));

    let output = vilan(&["build", dir.to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    let order = std::fs::read_to_string(dir.join("order.txt")).expect("the hooks wrote it");
    // Normalized per line: cmd's `echo` writes a trailing space + CRLF where
    // sh writes a bare LF — the ORDER is the assertion, not the shell's
    // whitespace dialect (the windows CI leg caught the exact-bytes version).
    let lines: Vec<&str> = order.lines().map(str::trim_end).collect();
    assert_eq!(lines, ["one", "two"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_hooks_is_no_change_and_check_never_runs_them() {
    // Two halves of "costs nothing": a manifest with no `[build] run` builds
    // exactly as before, and `vilan check` — which produces no artifacts — runs
    // no hooks even when they are declared.
    let plain = temp_project("hook_absent");
    write(&plain, "vilan.toml", "[package]\nname = \"app\"\n");
    write(&plain, "src/main.vl", &marker_source("APP_RAN"));
    let output = vilan(&["build", plain.to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert!(plain.join("src/main.mjs").is_file());
    let _ = std::fs::remove_dir_all(&plain);

    let checked = temp_project("hook_check");
    write(
        &checked,
        "vilan.toml",
        "[package]\nname = \"app\"\n\n[build]\nrun = [\"touch ran-during-check\"]\n",
    );
    write(&checked, "src/main.vl", &marker_source("APP_RAN"));
    let output = vilan(&["check", checked.to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert!(!checked.join("ran-during-check").exists());
    let _ = std::fs::remove_dir_all(&checked);
}

// ── `vilan test` compiles a test as a file OF its package
// (proposal/distribution.md §7's S4 residual: it compiled against an empty
// workspace, so a `*_test.vl` could import neither a sibling through the
// manifest's `root` nor any dependency) ──

/// The `*_test.vl` body for a one-assertion test.
fn test_source(imports: &str, condition: &str, label: &str) -> String {
    format!(
        "import std::io::assert;\n{imports}\n\nfun main() {{\n\tassert({condition}, \"{label}\");\n}}\n"
    )
}

#[test]
fn a_test_resolves_pkg_siblings_through_the_manifests_root() {
    // The test file sits beside the manifest while the sources live under the
    // declared `root` — so `pkg::` can only resolve if the test is compiled
    // with the PACKAGE's root, not with its own directory.
    let dir = temp_project("test_sibling");
    write(&dir, "vilan.toml", "[package]\nname = \"app\"\n");
    write(&dir, "src/main.vl", "fun main() {}\n");
    write(&dir, "src/thing.vl", "fun value(): i32 { 9 }\n");
    write(
        &dir,
        "outer_test.vl",
        &test_source(
            "import pkg::thing::value;",
            "value() == 9",
            "the sibling resolves",
        ),
    );

    let output = vilan(&["test", dir.to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert!(
        combined(&output).contains("1 passed, 0 failed"),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_test_resolves_a_path_dependency() {
    let dir = temp_project("test_pathdep");
    write(&dir, "shapes/vilan.toml", "[library]\nname = \"shapes\"\n");
    write(&dir, "shapes/src/lib.vl", "fun area(): i32 { 7 }\n");
    write(
        &dir,
        "app/vilan.toml",
        "[package]\nname = \"app\"\n\n[package.dependencies]\n\
         shapes = { path = \"../shapes\" }\n",
    );
    write(&dir, "app/src/main.vl", "fun main() {}\n");
    write(
        &dir,
        "app/src/dep_test.vl",
        &test_source(
            "import shapes::area;",
            "area() == 7",
            "the dependency resolves",
        ),
    );

    let output = vilan(&["test", dir.join("app/src").to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert!(
        combined(&output).contains("1 passed, 0 failed"),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_librarys_own_test_resolves_its_siblings_and_dependencies() {
    // A `[library]` is never a build unit, so nothing else in the CLI resolves
    // a workspace for one — but its tests are compiled from inside it, and they
    // are entitled to the same package it declares.
    let dir = temp_project("test_library");
    write(&dir, "shapes/vilan.toml", "[library]\nname = \"shapes\"\n");
    write(&dir, "shapes/src/lib.vl", "fun area(): i32 { 7 }\n");
    write(
        &dir,
        "lib2/vilan.toml",
        "[library]\nname = \"lib2\"\n\n[library.dependencies]\n\
         shapes = { path = \"../shapes\" }\n",
    );
    write(
        &dir,
        "lib2/src/lib.vl",
        "fun twice(n: i32): i32 { n * 2 }\n",
    );
    write(
        &dir,
        "lib2/src/util.vl",
        "fun triple(n: i32): i32 { n * 3 }\n",
    );
    write(
        &dir,
        "lib2/src/util_test.vl",
        &test_source(
            "import pkg::util::triple;\nimport shapes::area;",
            "triple(2) == 6 && area() == 7",
            "the library's sibling and dependency both resolve",
        ),
    );

    let output = vilan(&["test", dir.join("lib2/src").to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert!(
        combined(&output).contains("1 passed, 0 failed"),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_test_with_no_manifest_keeps_its_old_context() {
    // The control: a lone `*_test.vl` under no package still compiles and runs,
    // rooted at its own directory — the behavior every existing `std::io::assert`
    // test relies on.
    let dir = temp_project("test_bare");
    write(
        &dir,
        "lonely_test.vl",
        &test_source("", "1 + 1 == 2", "arithmetic still works"),
    );

    let output = vilan(&["test", dir.to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert!(
        combined(&output).contains("1 passed, 0 failed"),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── a broken INHERITED declaration names the manifest that wrote it
// (proposal/distribution.md §7's S5 residual) ──

#[test]
fn a_broken_inherited_declaration_names_the_projects_manifest() {
    // The member opted in and did nothing else wrong; the path that does not
    // resolve is written in the project root's `[project.dependencies]`. The
    // CLI has to say so, or the user opens the wrong file.
    let dir = temp_project("inherit_broken");
    write(
        &dir,
        "vilan.toml",
        "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
         shapes = { path = \"nowhere\" }\n",
    );
    write(
        &dir,
        "app/vilan.toml",
        "[package]\nname = \"app\"\n[package.dependencies]\n\
         shapes = { project = true }\n",
    );
    write(
        &dir,
        "app/src/main.vl",
        "import shapes::area;\nfun main() {}\n",
    );

    let output = vilan(&["build", dir.join("app").to_str().unwrap()]);
    assert!(!output.status.success(), "expected a resolution failure");
    let text = combined(&output);
    // Through the same canonical seam the product uses: `enclosing_project`
    // canonicalizes, so on windows the message carries the long spelling
    // (`runneradmin`) where the raw temp path says `RUNNER~1` — the windows CI
    // leg caught the raw-spelling version of this assertion.
    let project_manifest = vilan_core::util::canonical_path(&dir).join("vilan.toml");
    assert!(
        text.contains(&format!("inherited from {}", project_manifest.display())),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_broken_member_declaration_names_no_one_else() {
    // The control: the member wrote the failing declaration itself, so the
    // message stays exactly as it was.
    let dir = temp_project("member_broken");
    write(&dir, "vilan.toml", "[project]\npackages = [\"app\"]\n");
    write(
        &dir,
        "app/vilan.toml",
        "[package]\nname = \"app\"\n[package.dependencies]\n\
         shapes = { path = \"../nowhere\" }\n",
    );
    write(
        &dir,
        "app/src/main.vl",
        "import shapes::area;\nfun main() {}\n",
    );

    let output = vilan(&["build", dir.join("app").to_str().unwrap()]);
    assert!(!output.status.success(), "expected a resolution failure");
    let text = combined(&output);
    assert!(text.contains("dependency `shapes`"), "{text}");
    assert!(!text.contains("inherited from"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── cross-package initialization order (B33; proposal/b33-emission-order.md §1)
//
// The canonical fallback order was pinned within a single package by the corpus
// (`emitted_js_is_independent_of_import_order`), and probed but never pinned
// ACROSS packages — b33-emission-order.md's shipped-status residual, which needs
// exactly the workspace fixture this file already knows how to build.

/// A workspace whose module-level bindings exercise every tier of the canonical
/// order at once, with nothing depending on anything else — so the emitted
/// sequence is the canonical fallback and not a dependency topo-sort.
///
/// The dependency graph is deliberately NOT alphabetical: `app` declares both
/// `alpha` and `zed`, and `alpha` itself depends on `zed`, so the post-order DFS
/// gives `zed` package index 0 and `alpha` index 1 — the reverse of the
/// manifest's (BTreeMap, i.e. alphabetical) listing. A fixture where the two
/// agree would pass under either rule and pin neither.
fn write_ordered_workspace(dir: &Path, entry: &str) {
    write(dir, "zed/vilan.toml", "[library]\nname = \"zed\"\n");
    write(dir, "zed/src/lib.vl", "let Z_ROOT: i32 = 1;\n");
    // Two bindings in one file: declaration order within a module.
    write(
        dir,
        "zed/src/zmod.vl",
        "let Z_ONE: i32 = 2;\n\nlet Z_TWO: i32 = 3;\n",
    );
    write(
        dir,
        "alpha/vilan.toml",
        "[library]\nname = \"alpha\"\n\n[library.dependencies]\nzed = { path = \"../zed\" }\n",
    );
    write(dir, "alpha/src/lib.vl", "let A_ROOT: i32 = 4;\n");
    write(dir, "alpha/src/amod.vl", "let A_MOD: i32 = 5;\n");
    write(
        dir,
        "app/vilan.toml",
        "[package]\nname = \"app\"\n\n[package.dependencies]\n\
         alpha = { path = \"../alpha\" }\nzed = { path = \"../zed\" }\n",
    );
    // The entry package's own modules, named so that name order (`beta` before
    // `gamma`) is what decides — not the order the entry imports them.
    write(dir, "app/src/beta.vl", "let OWN_B: i32 = 6;\n");
    write(dir, "app/src/gamma.vl", "let OWN_G: i32 = 7;\n");
    write(dir, "app/src/main.vl", entry);
}

/// The entry file, parameterized by the order its imports are written in. The
/// body reads every binding (through an interpolated string), so none of them is
/// tree-shaken and all of them must be emitted.
fn ordered_entry(imports: &[&str]) -> String {
    format!(
        "{}\n\nlet ENTRY: i32 = 8;\n\nfun main() {{\n\t\
         print(i\"{{PI}} {{A_ROOT}} {{A_MOD}} {{Z_ROOT}} {{Z_ONE}} {{Z_TWO}} \
         {{OWN_B}} {{OWN_G}} {{ENTRY}}\")\n}}\n",
        imports.join("\n")
    )
}

/// The imports of [`ordered_entry`], in one spelling.
fn ordered_imports() -> Vec<&'static str> {
    vec![
        "import std::io::print;",
        "import std::math::PI;",
        "import alpha::A_ROOT;",
        "import alpha::amod::A_MOD;",
        "import zed::Z_ROOT;",
        "import zed::zmod::Z_ONE;",
        "import zed::zmod::Z_TWO;",
        "import pkg::beta::OWN_B;",
        "import pkg::gamma::OWN_G;",
    ]
}

/// The names of the `const` declarations in an emitted bundle, in emission
/// order.
fn emitted_constant_names(javascript: &str) -> Vec<String> {
    javascript
        .lines()
        .filter_map(|line| line.strip_prefix("const "))
        .filter_map(|rest| rest.split(' ').next())
        .map(str::to_string)
        .collect()
}

#[test]
fn cross_package_initialization_follows_the_canonical_tier_order() {
    // Spec §7.1's canonical order, across every tier at once: std modules, then
    // each dependency package's modules in dependency-graph post-order, then the
    // entry package's own modules by name, then the dependency packages' ROOT
    // modules (`lib.vl`) in that same package order, then the entry file —
    // declaration order within each file.
    let dir = temp_project("init_order");
    write_ordered_workspace(&dir, &ordered_entry(&ordered_imports()));
    let output = vilan(&["build", "--stdout", dir.join("app").to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    let javascript = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        emitted_constant_names(&javascript),
        vec![
            "PI",     // std module (tier 0)
            "Z_ONE",  // dependency package 0 (`zed`), declaration order …
            "Z_TWO",  // … within its module
            "A_MOD",  // dependency package 1 (`alpha`) — post-order, not `a` < `z`
            "OWN_B",  // the entry package's own modules, by module name …
            "OWN_G",  // … `beta` before `gamma`
            "Z_ROOT", // the dependency ROOT modules, in the same package order …
            "A_ROOT", // … `zed` (0) before `alpha` (1)
            "ENTRY",  // the entry file, last
        ],
        "{javascript}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cross_package_emission_is_byte_identical_under_import_permutation() {
    // The point of the canonical order: the emitted bundle is a function of
    // which modules are reachable, never of how the entry spells its imports —
    // across packages, which is where the naive orders (id, name) diverge.
    let straight = temp_project("init_order_a");
    write_ordered_workspace(&straight, &ordered_entry(&ordered_imports()));
    let output = vilan(&["build", "--stdout", straight.join("app").to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    let first = output.stdout.clone();
    let _ = std::fs::remove_dir_all(&straight);

    let mut permuted = ordered_imports();
    permuted.reverse();
    let shuffled = temp_project("init_order_b");
    write_ordered_workspace(&shuffled, &ordered_entry(&permuted));
    let output = vilan(&["build", "--stdout", shuffled.join("app").to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    assert_eq!(
        String::from_utf8_lossy(&first),
        String::from_utf8_lossy(&output.stdout),
        "reordering the entry's imports changed the emitted bundle"
    );
    let _ = std::fs::remove_dir_all(&shuffled);
}

// ── File mode: which package owns a file addressed by path (G20) ──
//
// `resolve_project` has three shapes — a directory, the working directory's
// project, and an explicit FILE — and until G20 the third one read no manifest
// at all. Every answer that depends on the manifest was therefore a lie in file
// mode, and each one below is measured from audit run 6's F11 repro rather than
// imagined. The fix is `test_context`'s rule generalized: a file is a file *of*
// its package, whichever command names it.

#[test]
fn file_mode_honors_the_packages_declared_prelude() {
    // Lie 1, the web set. A package on `prelude = "std::web::prelude"` has `view`
    // ambient; file mode had no manifest, so the name failed to resolve and the
    // steer told the author to make the edit their manifest already carries.
    let dir = temp_project("file_prelude_web");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\ntarget = \"browser\"\nprelude = \"std::web::prelude\"\n",
    );
    write(
        &dir,
        "src/main.vl",
        "fun main() { let v = view(\"div\"); }\n",
    );
    let output = vilan_plain(&["check", dir.join("src/main.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success(),
        "an ambient name of the package's own prelude resolves in file mode:\n{text}"
    );
    assert!(
        !text.contains("prelude of the web set"),
        "and nobody is steered to an edit they already made:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_honors_prelude_false() {
    // Lie 2, the other direction, and the one that matters more: `prelude =
    // false` is a package REMOVING names, so a file mode that ignored it
    // reported a program clean that the build refuses. Silence in the direction
    // of "it compiles" is the worst answer a checker can give.
    let dir = temp_project("file_prelude_off");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\nprelude = false\n",
    );
    write(
        &dir,
        "src/main.vl",
        "fun main() { print(\"hi\") }\nmain();\n",
    );
    let file = vilan_plain(&["check", dir.join("src/main.vl").to_str().unwrap()]);
    let file_text = combined(&file);
    assert!(
        !file.status.success() && file_text.contains("cannot find 'print'"),
        "file mode answers what directory mode answers:\n{file_text}"
    );
    let directory = vilan_plain(&["check", dir.to_str().unwrap()]);
    assert!(!directory.status.success(), "{}", combined(&directory));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_refuses_a_manifest_the_validator_refuses() {
    // Lie 3. A manifest directory mode fails the build on passed file-mode
    // check WORDLESSLY — so `vilan check <file>` in CI was green over a project
    // that cannot be built at all.
    let dir = temp_project("file_bad_manifest");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\nprelude = \"std\"\n",
    );
    write(&dir, "src/main.vl", "fun main() {}\n");
    let output = vilan_plain(&["check", dir.join("src/main.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("invalid") && text.contains("`[package] prelude`"),
        "the refusal is the manifest's own, in the wording directory mode uses:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_resolves_pkg_siblings_and_dependencies_through_the_manifest() {
    // The positive the three lies are symptoms of: a file compiled by path is a
    // file OF its package, so a declared `root`, its `pkg::` siblings and its
    // dependencies all resolve — which is exactly what `vilan test` has done
    // for a test file since distribution.md §7's S4.
    let dir = temp_project("file_pkg_root");
    write(&dir, "common/vilan.toml", "[library]\nname = \"common\"\n");
    write(
        &dir,
        "common/src/lib.vl",
        "export fun greeting(): str { \"hi\" }\n",
    );
    write(
        &dir,
        "app/vilan.toml",
        "[package]\nname = \"app\"\nroot = \"lib\"\n\n[package.dependencies]\n\
         common = { path = \"../common\" }\n",
    );
    write(
        &dir,
        "app/lib/helper.vl",
        "export fun helper(): i32 { 7 }\n",
    );
    write(
        &dir,
        "app/lib/main.vl",
        "import std::io::print;\nimport pkg::helper::helper;\nimport common::greeting;\n\
         fun main() { print(greeting()); print(helper()) }\nmain();\n",
    );
    let output = vilan_plain(&["check", dir.join("app/lib/main.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success(),
        "`pkg::` resolves against the declared root, not the file's directory:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f28_vilan_check_checks_a_declared_module_no_leg_admits() {
    // A build reports nothing from inside a module its platform excludes (spec
    // §11.3: only the entries a file admits type-check it) — so a node-only
    // package importing a `[platform("browser")] mod self;` file would leave
    // that file checked by NOTHING. `vilan check` checks it as the file itself,
    // under its declared platform: its type error is reported once, in its file.
    let dir = temp_project("f28_declared_leg");
    write(&dir, "vilan.toml", "[package]\nname = \"app\"\n");
    write(
        &dir,
        "src/main.vl",
        "import pkg::widget::width;\n\nfun main() {}\n",
    );
    write(
        &dir,
        "src/widget.vl",
        "[platform(\"browser\")] mod self;\n\nexport fun width(): i32 {\n\t\"wide\"\n}\n",
    );
    let output = vilan_plain(&["check", dir.to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert_eq!(
        text.matches("Error: Expected i32, but got str").count(),
        1,
        "{text}"
    );
    assert!(text.contains("widget.vl"), "{text}");
    // …and the fixed file checks clean.
    write(
        &dir,
        "src/widget.vl",
        "[platform(\"browser\")] mod self;\n\nexport fun width(): i32 {\n\t1\n}\n",
    );
    let output = vilan_plain(&["check", dir.to_str().unwrap()]);
    assert!(output.status.success(), "{}", combined(&output));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs `vilan` from `directory` with `NO_COLOR=1`.
fn vilan_plain_in(directory: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(args)
        .current_dir(directory)
        .env("NO_COLOR", "1")
        .output()
        .expect("run vilan")
}

#[test]
fn b556_a_file_addressed_from_inside_its_package_finds_the_package() {
    // B556: `cd src && vilan check main.vl` — `Path::parent` of a bare
    // `main.vl` is `""`, and the manifest walk stopped there, so the file
    // compiled as belonging to NO package: the package's prelude was ignored
    // and the steer named the edit already made. The same from a directory
    // deeper (`../main.vl`), which asked `src/` and then the working directory.
    let dir = temp_project("b556_inside");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\ntarget = \"browser\"\nprelude = \"std::web::prelude\"\n",
    );
    write(
        &dir,
        "src/main.vl",
        "fun main() { let v = view(\"div\"); }\n",
    );
    write(&dir, "src/deeper/keep.vl", "export fun keep(): i32 { 1 }\n");
    for (working, file) in [
        ("src", "main.vl"),
        ("src/deeper", "../main.vl"),
        ("src", "./main.vl"),
    ] {
        let output = vilan_plain_in(&dir.join(working), &["check", file]);
        let text = combined(&output);
        assert!(
            output.status.success() && !text.contains("prelude of the web set"),
            "`vilan check {file}` from `{working}` resolves under the package:\n{text}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b556_a_file_outside_the_working_package_is_not_claimed_by_it() {
    // The lexical walk's other face: from inside a package, `../scratch/x.vl`
    // asked `../scratch`, then `..`, then `""` — the WORKING directory, which
    // is not above the file at all — and compiled the scratch file under the
    // working package's manifest (here `prelude = false`, so `print` vanished).
    let dir = temp_project("b556_outside");
    write(
        &dir,
        "app/vilan.toml",
        "[package]\nname = \"app\"\nprelude = false\n",
    );
    write(&dir, "app/src/main.vl", "fun main() {}\n");
    write(
        &dir,
        "scratch/x.vl",
        "fun main() { print(\"hi\") }\nmain();\n",
    );
    let output = vilan_plain_in(&dir.join("app"), &["check", "../scratch/x.vl"]);
    let text = combined(&output);
    assert!(
        output.status.success(),
        "a file no manifest is above keeps its manifest-less context:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_with_no_manifest_above_it_keeps_its_manifest_less_context() {
    // The boundary, kept: a scratch program outside any project still compiles
    // and runs from its own directory, with the default prelude and no
    // dependencies. Adopting a manifest is what a file IN a package does; there
    // is no manifest here to adopt and nothing about that is an error.
    let dir = temp_project("file_bare");
    write(
        &dir,
        "scratch.vl",
        "import std::io::print;\nfun main() { print(\"ok\") }\nmain();\n",
    );
    let output = vilan_plain(&["check", dir.join("scratch.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(output.status.success(), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── File mode and the LSP color a module by REACHABILITY (E113) ──
//
// A build compiles one leg per `[entry.<name>]`, each over the modules that
// leg loads, each under that leg's target. The platform is not only what the
// admission walk admits: it selects `std`'s layer overlay, so it decides what
// the file's types ARE. `View` is `{ element }` in the browser layer and
// `{ tag, attributes, children, text }` in the process one.
//
// File mode used to answer every path-addressed file with the `node` default —
// so every browser-only module of a fullstack app was checked against the
// process overlay and reported "struct 'View' has no field 'element'" on
// correct code, while `vilan build` was clean. The fix is
// `platform_color::file_platforms`, which both this and the language server
// take: the entry that REACHES the module colors it.
//
// The four cases below are the whole rule, and the package-mode pin after them
// is the invariant they must not disturb.

/// A fullstack package: a browser `client`, a node `server`, `default-entry`
/// on the node side (kolt's shape), plus whatever modules the caller adds.
fn write_fullstack_package(dir: &Path, default_entry: &str, modules: &[(&str, &str)]) {
    write(
        dir,
        "vilan.toml",
        &format!(
            "[package]\nname = \"app\"\ndefault-entry = \"{default_entry}\"\n\n\
             [entry.client]\ntarget = \"browser\"\n\n[entry.server]\n"
        ),
    );
    for (path, contents) in modules {
        write(dir, path, contents);
    }
}

/// A module using the BROWSER `View`'s `element` field — clean under `browser`,
/// "no field 'element'" under any process target.
const BROWSER_ONLY_MODULE: &str = "import std::web::ui::{ View, view };\n\n\
     export fun attach(): View {\n\tlet root = view(\"div\");\n\t\
     root.element.set_attribute(\"id\", \"app\");\n\troot\n}\n";

/// F27: a module over `std::web::ui`'s `Region` — every name it imports exists in
/// BOTH twins, so it has no import evidence at all and takes the process one,
/// where `anchor` is a field the browser twin alone declares.
///
/// Written on ONE line: `cargo fmt` joins a `\`-continued literal and leaves
/// its indentation inside the string, which is a line of a `.vl` program
/// pushed seventeen columns inward (`diagnostics_ledger.rs`'s
/// `no_prose_literal_swallows_a_line_continuation`).
const REGION_FIELD_MODULE: &str =
    "import std::web::ui::Region;\n\nexport fun anchor_of(region: Region) {\n\tregion.anchor;\n}\n";

/// The same over a METHOD the browser twin alone declares.
const REGION_METHOD_MODULE: &str =
    "import std::web::ui::Region;\n\nexport fun host_of(region: Region) {\n\tregion.host();\n}\n";

/// And the control: a member NO twin declares.
const REGION_TYPO_MODULE: &str = "import std::web::ui::Region;\n\nexport fun anchor_of(region: Region) {\n\tregion.anchorr;\n}\n";

/// The mirror: the PROCESS `View`'s `tag` field — clean under node, "no field
/// 'tag'" under `browser`.
const PROCESS_ONLY_MODULE: &str = "import std::web::ui::{ View, view };\n\n\
     export fun markup(): str {\n\tlet root = view(\"div\");\n\troot.tag\n}\n";

#[test]
fn file_mode_colors_a_browser_only_module_by_the_entry_that_reaches_it() {
    // E113 itself, from the owner's kolt report: `interact.vl` is reached only
    // from the browser entry, `default-entry` is the node one, and file mode
    // answered with the node default — so `self.element` drew "struct 'View'
    // has no field 'element'" on a module `vilan build` compiles clean.
    let dir = temp_project("e113_browser_only");
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/widget.vl", BROWSER_ONLY_MODULE),
            (
                "src/client.vl",
                "import pkg::widget::attach;\n\nfun main() {\n\tattach();\n}\nmain();\n",
            ),
            (
                "src/server.vl",
                "import std::io::print;\n\nfun main() {\n\tprint(\"server\");\n}\nmain();\n",
            ),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/widget.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success(),
        "a module only the browser entry reaches is checked as browser:\n{text}"
    );
    assert!(
        !text.contains("has no field 'element'"),
        "the process overlay's `View` is not this module's:\n{text}"
    );
    // The build agrees, which is the whole complaint: it always did.
    let package = vilan_plain(&["check", dir.to_str().unwrap()]);
    assert!(package.status.success(), "{}", combined(&package));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_colors_a_node_only_module_by_the_entry_that_reaches_it() {
    // The mirror-image control, and the reason the fix cannot be "prefer
    // browser": the module is reached only from the NODE entry while
    // `default-entry` names the browser one, and it uses the process `View`'s
    // `tag`. Reachability answers node; a browser default — or the old node
    // default read as a lucky guess — would be the wrong instrument even where
    // it happens to agree.
    let dir = temp_project("e113_node_only");
    write_fullstack_package(
        &dir,
        "client",
        &[
            ("src/store.vl", PROCESS_ONLY_MODULE),
            (
                "src/client.vl",
                "import std::io::print;\n\nfun main() {\n\tprint(\"client\");\n}\nmain();\n",
            ),
            (
                "src/server.vl",
                "import std::io::print;\nimport pkg::store::markup;\n\n\
                 fun main() {\n\tprint(markup());\n}\nmain();\n",
            ),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/store.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success(),
        "a module only the node entry reaches is checked as node:\n{text}"
    );
    // Non-vacuous: the same file under the browser color is red, so the pin is
    // measuring the coloring and not the module's own innocence.
    let forced = vilan_plain(&[
        "check",
        "--platform",
        "browser",
        dir.join("src/store.vl").to_str().unwrap(),
    ]);
    assert!(
        !forced.status.success() && combined(&forced).contains("has no field 'tag'"),
        "{}",
        combined(&forced)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_checks_a_shared_module_under_every_leg_that_reaches_it() {
    // A module BOTH entries reach is compiled once per leg and must type-check
    // under each, so file mode checks it under each and reports the union — the
    // same verdict `vilan check .` gives. Answering from one color would pass a
    // file the build refuses, which is the E113 lie pointing the other way.
    let dir = temp_project("e113_shared");
    let reach = "import pkg::shared::labelled;\n\nfun main() {\n\tlabelled(\"app\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            // The mistake only the BROWSER leg can see (`tag` is the process
            // twin's field), in a module BOTH legs load — and `default-entry`
            // is the node one, so the leg that catches it is never the leg a
            // single-color answer would have picked.
            (
                "src/shared.vl",
                "import std::web::ui::{ View, view };\n\n\
                 export fun labelled(text: str): str {\n\tlet root = view(text);\n\t\
                 root.tag\n}\n",
            ),
            ("src/client.vl", reach),
            ("src/server.vl", reach),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/shared.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("has no field 'tag'"),
        "the browser leg's verdict on a shared module is reported too:\n{text}"
    );
    // Exactly what the package check says, from the leg that says it.
    let package = vilan_plain(&["check", dir.to_str().unwrap()]);
    assert!(
        !package.status.success() && combined(&package).contains("has no field 'tag'"),
        "{}",
        combined(&package)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_falls_back_to_the_default_entry_for_an_unreached_module() {
    // No entry loads it — a module in progress, or one whose importer was just
    // deleted. There is no reaching leg to ask, so the package's designated
    // `default-entry` answers, and moving that designation moves the color.
    let dir = temp_project("e113_unreached");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "client",
        &[
            ("src/orphan.vl", BROWSER_ONLY_MODULE),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let orphan = dir.join("src/orphan.vl");
    let browser_default = vilan_plain(&["check", orphan.to_str().unwrap()]);
    assert!(
        browser_default.status.success(),
        "`default-entry = \"client\"` colors an unreached module browser:\n{}",
        combined(&browser_default)
    );
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n\
         [entry.client]\ntarget = \"browser\"\n\n[entry.server]\n",
    );
    let node_default = vilan_plain(&["check", orphan.to_str().unwrap()]);
    assert!(
        !node_default.status.success()
            && combined(&node_default).contains("has no field 'element'"),
        "and moving the designation moves the color:\n{}",
        combined(&node_default)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── E119: a miss on an OVERLAID std type names the overlay and WHY ──
//
// E113 gets the colour right. That leaves the case where the colour is right
// and the author still cannot read the message: the platform selects `std`'s
// layer overlay, so it decides what `View` IS, and `struct 'View' has no field
// 'element'` says nothing about WHICH `View` or why this file is under it. The
// colour is a conclusion the author did not write — which entry reaches the
// file, or which one the manifest designates — so the reason has to be printed
// beside the type, and it comes from the same function that chose the colour.

#[test]
fn an_unreached_module_names_the_default_entry_fallback_it_took() {
    // The E119 report itself: nothing loads `orphan.vl`, so the designated
    // `default-entry` colours it — and the process twin's `View` has no
    // `element`. The refusal is correct; without the reason it reads as a
    // compiler mistake, because the file imports `std::web::ui` and uses it exactly
    // as the browser leg would.
    let dir = temp_project("e119_unreached_reason");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/orphan.vl", BROWSER_ONLY_MODULE),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/orphan.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("has no field 'element'"),
        "the miss itself is unchanged:\n{text}"
    );
    assert!(
        text.contains("`View` here is std's process twin"),
        "the overlay is named:\n{text}"
    );
    assert!(
        text.contains(
            "this file is analyzed under node: no entry reaches it (default-entry is `server`)"
        ),
        "and the fallback and the entry it designates:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reached_module_names_the_leg_that_reaches_it() {
    // The other half: a module BOTH legs load is reported under each, and the
    // browser leg's verdict is the one that fails. `client` is why this file is
    // being read as browser, and naming it is what tells the author which leg's
    // rules the line has to satisfy.
    let dir = temp_project("e119_reached_reason");
    let reach = "import pkg::shared::labelled;\n\nfun main() {\n\tlabelled(\"app\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            (
                "src/shared.vl",
                "import std::web::ui::{ View, view };\n\n\
                 export fun labelled(text: str): str {\n\tlet root = view(text);\n\t\
                 root.tag\n}\n",
            ),
            ("src/client.vl", reach),
            ("src/server.vl", reach),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/shared.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("`View` here is std's browser twin"),
        "the browser overlay is named:\n{text}"
    );
    assert!(
        text.contains("this file is analyzed under browser: the `client` entry reaches it"),
        "and the leg that put it there:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_explicit_platform_flag_is_its_own_reason() {
    // `--platform` overrides the colouring, so it is also the whole answer to
    // "why this platform" — reporting the file's own situation there would name
    // a rule that did not apply.
    let dir = temp_project("e119_flag_reason");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "client",
        &[
            ("src/orphan.vl", BROWSER_ONLY_MODULE),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let output = vilan_plain(&[
        "check",
        "--platform",
        "node",
        dir.join("src/orphan.vl").to_str().unwrap(),
    ]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("this file is analyzed under node: `--platform` was passed"),
        "the flag is the reason:\n{text}"
    );
    assert!(
        !text.contains("default-entry"),
        "and the designation it overrode is not offered as one:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_single_entry_package_names_its_target() {
    // The classic form: the package's own `target` colours every file under the
    // root, whatever reaches what. The author DID write this one, so the clause
    // is short — but it still says which of the four rules answered.
    let dir = temp_project("e119_single_entry_reason");
    write(&dir, "vilan.toml", "[package]\nname = \"solo\"\n");
    write(&dir, "src/widget.vl", BROWSER_ONLY_MODULE);
    write(
        &dir,
        "src/main.vl",
        "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n",
    );
    let output = vilan_plain(&["check", dir.join("src/widget.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains(
            "this file is analyzed under node: the package's `target` colors every file in it"
        ),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── F27 R6: and WHICH twin has the member the reader asked for ───────────
//
// E119 tells the reader which twin this type is and why the file is under it.
// The owner's question was the one fact left: `region.anchor` is not a typo and
// not a missing field — the OTHER twin has it. Three facts, all already known
// to the analyzer at the point it refuses: the platform in force, the reason it
// was chosen, and the twin that does declare the member.

#[test]
fn a_field_the_other_twin_declares_is_named_as_such() {
    // The owner's `conditional_value.vl` shape: a module nothing imports, a
    // `Region` that exists in both twins, and a field only the browser one has.
    let dir = temp_project("f27_twin_field");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/slot.vl", REGION_FIELD_MODULE),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("`Region` here is std's process twin")
            && text.contains("no entry reaches it (default-entry is `server`)"),
        "E119's two facts are unchanged:\n{text}"
    );
    assert!(
        text.contains("The `browser` twin of `std::web::ui` declares `anchor`"),
        "and the third one answers the question the reader actually asked:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_method_the_other_twin_declares_is_named_too() {
    // The METHOD half. `has no method` carried no overlay note at all before
    // F27 — only the un-callable-receiver arm beside it did — so a
    // browser-only method on an overlaid type refused with nothing to read.
    let dir = temp_project("f27_twin_method");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/slot.vl", REGION_METHOD_MODULE),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("has no method 'host'"),
        "{text}"
    );
    assert!(
        text.contains("`Region` here is std's process twin")
            && text.contains("The `browser` twin of `std::web::ui` declares `host`"),
        "the method miss gets the same three facts:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_neither_twin_declares_is_still_just_a_miss() {
    // The control: the third fact is only stated when it is a fact. A field no
    // twin has is a plain miss, and telling the reader about twins there would
    // be noise on top of a typo.
    let dir = temp_project("f27_twin_absent");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/slot.vl", REGION_TYPO_MODULE),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("has no field 'anchorr'"),
        "{text}"
    );
    assert!(
        text.contains("`Region` here is std's process twin"),
        "the overlay is still named:\n{text}"
    );
    assert!(
        !text.contains("twin of `std::web::ui` declares"),
        "but no twin is claimed to have it:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_users_own_type_gets_no_overlay_note() {
    // The control the note rests on: the overlay touches `std`'s LAYER modules
    // and nothing else, so an ordinary field mistake on the author's own struct
    // is an ordinary field mistake and must not be told about platforms.
    let dir = temp_project("e119_own_type_control");
    let entry = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            (
                "src/orphan.vl",
                "struct Box { width: i32 }\n\n\
                 export fun grow(): i32 {\n\tlet b = Box { width = 1 };\n\tb.height\n}\n",
            ),
            ("src/client.vl", entry),
            ("src/server.vl", entry),
        ],
    );
    let output = vilan_plain(&["check", dir.join("src/orphan.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("has no field 'height'"),
        "{text}"
    );
    assert!(
        !text.contains("twin") && !text.contains("analyzed under"),
        "a user struct has no overlay to name:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn package_mode_still_checks_every_leg() {
    // The invariant beside the fix: `vilan check .` is unchanged — one compile
    // per entry, under that entry's own target, and a mistake only ONE leg can
    // see still fails the command. E113 moved what file mode answers; it must
    // move nothing about what the package check does.
    let dir = temp_project("e113_package_mode");
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/widget.vl", BROWSER_ONLY_MODULE),
            (
                "src/client.vl",
                "import pkg::widget::attach;\n\nfun main() {\n\tattach();\n}\nmain();\n",
            ),
            (
                "src/server.vl",
                "import std::io::print;\nimport pkg::store::markup;\n\n\
                 fun main() {\n\tprint(markup());\n}\nmain();\n",
            ),
            // Reached only by the node leg, and BROKEN only under browser —
            // proof the node leg ran, since the browser leg never loads it.
            ("src/store.vl", PROCESS_ONLY_MODULE),
        ],
    );
    let clean = vilan_plain(&["check", dir.to_str().unwrap()]);
    assert!(
        clean.status.success(),
        "both legs check, each under its own target:\n{}",
        combined(&clean)
    );
    // Break the BROWSER leg alone: the node entry never loads `widget.vl`, so
    // only a per-leg check can catch this.
    write(
        &dir,
        "src/widget.vl",
        "import std::web::ui::{ View, view };\n\n\
         export fun attach(): View {\n\tlet root = view(\"div\");\n\troot.tag;\n\troot\n}\n",
    );
    let broken = vilan_plain(&["check", dir.to_str().unwrap()]);
    assert!(
        !broken.status.success() && combined(&broken).contains("has no field 'tag'"),
        "the browser leg's own mistake fails the package check:\n{}",
        combined(&broken)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_mode_does_not_ask_a_module_for_a_main() {
    // Found fixing E113, and the reason its verification could not be run:
    // file mode compiled every path it was handed as if it were the program, so
    // `vilan check src/widget.vl` on a clean module answered "Cannot execute
    // program without a main function" — a demand no module can meet. An ENTRY
    // still gets the demand, because an entry without `main` is a build that
    // cannot succeed.
    let dir = temp_project("e113_module_main");
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/widget.vl", BROWSER_ONLY_MODULE),
            (
                "src/client.vl",
                "import pkg::widget::attach;\n\nfun main() {\n\tattach();\n}\nmain();\n",
            ),
            (
                "src/server.vl",
                "import std::io::print;\n\nfun main() {\n\tprint(\"server\");\n}\nmain();\n",
            ),
        ],
    );
    let module = vilan_plain(&["check", dir.join("src/widget.vl").to_str().unwrap()]);
    let text = combined(&module);
    assert!(
        module.status.success() && !text.contains("without a main function"),
        "a module is not a program and is never asked for one:\n{text}"
    );
    // The entry keeps the demand.
    write(
        &dir,
        "src/server.vl",
        "import std::io::print;\n\nfun greet() {\n\tprint(\"server\");\n}\n",
    );
    let entry = vilan_plain(&["check", dir.join("src/server.vl").to_str().unwrap()]);
    let entry_text = combined(&entry);
    assert!(
        !entry.status.success() && entry_text.contains("without a main function"),
        "an entry that lost its `main` still says so:\n{entry_text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── F27 R1: the file says which platform it is analyzed under ─────────────
//
// R6 answered the owner's question on the spot; R1 is the line that makes the
// answer unnecessary. The owner's own case is a module nothing reaches in a
// package whose `default-entry` is the server: it takes the server's colour,
// and `default-entry` OUTRANKS inference, so R2's member evidence could not
// reach it. A declaration outranks both.

/// The owner's shape, declared. It reads `live`, the browser twin's other
/// field: `anchor` is std's `[internal]` end marker, which is no member
/// outside std (A149 S4) under either twin.
const DECLARED_REGION_MODULE: &str = "[platform(\"browser\")] mod self;\n\nimport std::web::ui::Region;\n\nexport fun live_of(region: Region) {\n\tregion.live;\n}\n";

/// The same body under a function FENCE — which, before R1, changed nothing
/// about how its body resolved.
const FENCED_REGION_MODULE: &str = "import std::web::ui::Region;\n\n[platform(\"browser\")]\nexport fun live_of(region: Region) {\n\tregion.live;\n}\n";

fn f27_package(tag: &str, slot: &str, server: &str) -> PathBuf {
    let dir = temp_project(tag);
    let client = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";
    write_fullstack_package(
        &dir,
        "server",
        &[
            ("src/slot.vl", slot),
            ("src/client.vl", client),
            ("src/server.vl", server),
        ],
    );
    dir
}

const PLAIN_SERVER: &str = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\nmain();\n";

#[test]
fn f27_a_declared_module_is_analyzed_under_its_platform_over_the_default_entry() {
    let dir = f27_package("f27_declared_module", DECLARED_REGION_MODULE, PLAIN_SERVER);
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success() && !text.contains("has no field"),
        "the declaration outranks `default-entry = \"server\"`:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f27_a_function_fence_resolves_its_body_under_its_platform() {
    let dir = f27_package("f27_fenced_module", FENCED_REGION_MODULE, PLAIN_SERVER);
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success() && !text.contains("has no field"),
        "the fence gains the declaration's resolution meaning:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f27_reaching_a_declared_module_from_a_server_entry_reports_the_chain() {
    // A module that types under both twins, so the only thing wrong with the
    // server reaching it is the reach.
    let declared =
        "[platform(\"browser\")] mod self;\n\nexport fun when_value(): str {\n\t\"x\"\n}\n";
    let server = "import std::io::print;\nimport pkg::slot::when_value;\n\nfun render(): str {\n\twhen_value()\n}\n\nfun main() {\n\tprint(render());\n}\nmain();\n";
    let dir = f27_package("f27_chain", declared, server);
    let output = vilan_plain(&["check", dir.join("src/server.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("`when_value` requires the `browser` platform its file declares")
            && text.contains("main → render → when_value"),
        "the colouring chain, from the server's `main`:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f27_a_bare_files_declaration_is_its_platform_on_the_terminal_too() {
    // No package at all: the CLI's `node` default used to answer, while the
    // editor inferred. A declaration is the one answer both give.
    let dir = temp_project("f27_bare_file");
    write(
        &dir,
        "slot.vl",
        "[platform(\"browser\")] mod self;\n\nimport std::web::ui::Region;\n\nfun live_of(region: Region) {\n\tregion.live;\n}\n\nfun main() {}\n",
    );
    let output = vilan_plain(&["check", dir.join("slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success() && !text.contains("has no field"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── F27 R3: platform-fenced twins join the legs that check the file ───────
//
// §8.4 item 1: a twin is compiled only under a platform its fence admits, so
// `vilan check` checks a file with twins under each twin's platform as well as
// its colour — otherwise the browser twin of a module a server colours would
// be checked by nothing.

/// A module holding `Slot` twins, each reading only its own platform's `View`
/// (std's own `ui.vl` twin pair, in userland). `{browser_value}` is what the
/// browser twin writes, so a pin can break THAT twin alone.
fn slot_twins_module(browser_value: &str) -> String {
    format!(
        "import std::web::ui;\nimport std::web::ui::{{ Slot, View }};\n\nexport struct Badge {{\n\tlabel: str,\n}}\n\n\
         [platform(\"browser\")]\nexport impl Badge with Slot {{\n\tfun place(own self, parent: View) {{\n\t\tparent.element.set_attribute(\"data-badge\", {browser_value});\n\t}}\n}}\n\n\
         [platform(\"@process\")]\nexport impl Badge with Slot {{\n\tfun place(own self, parent: View) {{\n\t\tui::set_attribute(parent.attributes, \"data-badge\", self.label);\n\t}}\n}}\n"
    )
}

#[test]
fn f27_r3_a_module_with_twins_is_checked_under_each_twins_platform() {
    let dir = f27_package(
        "f27_r3_twins_clean",
        &slot_twins_module("self.label"),
        PLAIN_SERVER,
    );
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        output.status.success(),
        "each twin analyzed under the platform its fence admits:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    // The server colours the module; only the browser leg the twin adds can
    // see the browser twin's mistake.
    let dir = f27_package(
        "f27_r3_twins_broken",
        &slot_twins_module("42"),
        PLAIN_SERVER,
    );
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("Expected str, but got i32"),
        "the browser twin is checked by the leg it adds:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f27_r3_a_bare_files_twins_add_their_legs_on_the_terminal_too() {
    let dir = temp_project("f27_r3_bare_twins");
    write(
        &dir,
        "slot.vl",
        &format!("{}\nfun main() {{}}\n", slot_twins_module("42")),
    );
    let output = vilan_plain(&["check", dir.join("slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        !output.status.success() && text.contains("Expected str, but got i32"),
        "the node default is the primary leg; the browser twin adds its own:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f27_the_twin_note_names_the_attribute_that_moves_the_file() {
    let dir = f27_package("f27_note_attribute", REGION_FIELD_MODULE, PLAIN_SERVER);
    let output = vilan_plain(&["check", dir.join("src/slot.vl").to_str().unwrap()]);
    let text = combined(&output);
    assert!(
        text.contains(
            "`[platform(\"browser\")] mod self;` at the top of the file analyzes it under that platform"
        ),
        "R6's note now names the line R1 added:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── F190: `[package] backend` chooses the emitter a bare command uses ──
//
// Which backend was SELECTED is read off `vilan build --stdout`, which prints
// the emitted program and builds nothing: Rust source opens `fn main()`, and
// the JavaScript bundle never does. Two pins build natively for real (one
// `run`, one `build`), sharing one cargo target directory so the runtime
// compiles once.

/// A package whose `main` prints `hello native`, with `package_keys` (each a
/// `key = value` line) under `[package]`.
fn backend_package(tag: &str, package_keys: &str) -> PathBuf {
    let dir = temp_project(tag);
    write(
        &dir,
        "vilan.toml",
        &format!("[package]\nname = \"app\"\n{package_keys}"),
    );
    write(
        &dir,
        "src/main.vl",
        "fun main() {\n\tprint(\"hello native\");\n}\n",
    );
    dir
}

/// Whether `vilan build --stdout` printed the native backend's Rust (and not
/// the JavaScript bundle).
fn printed_rust(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stdout).contains("fn main()")
}

/// `vilan <args>` run IN `dir`, building natively against this checkout's
/// runtime crate into one target directory shared by the native pins.
fn vilan_native_in(dir: &Path, args: &[&str]) -> Output {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("VILAN_RT", manifest.join("../vilan-rt"))
        .env(
            "CARGO_TARGET_DIR",
            support::scratch_root().join("workspace-backend-native"),
        )
        .output()
        .expect("run vilan")
}

#[test]
fn backend_rust_in_the_manifest_makes_a_bare_build_native() {
    let dir = backend_package("backend_rust_build", "backend = \"rust\"\n");
    let output = vilan_plain(&["build", "--stdout", dir.to_str().unwrap()]);
    assert!(
        output.status.success() && printed_rust(&output),
        "`backend = \"rust\"` and no flag: the native backend\n{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_backend_key_builds_javascript_as_before() {
    let dir = backend_package("backend_absent", "");
    let output = vilan_plain(&["build", "--stdout", dir.to_str().unwrap()]);
    assert!(
        output.status.success() && !printed_rust(&output),
        "no key, no flag: JavaScript\n{}",
        combined(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("hello native"),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backend_js_in_the_manifest_is_the_default_said_out_loud() {
    let dir = backend_package("backend_js", "backend = \"js\"\n");
    let output = vilan_plain(&["build", "--stdout", dir.to_str().unwrap()]);
    assert!(
        output.status.success() && !printed_rust(&output),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_backend_flag_overrides_the_manifest_toward_javascript() {
    let dir = backend_package("backend_flag_js", "backend = \"rust\"\n");
    let output = vilan_plain(&[
        "build",
        "--backend",
        "js",
        "--stdout",
        dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success() && !printed_rust(&output),
        "`--backend js` over `backend = \"rust\"`: JavaScript\n{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_backend_flag_overrides_the_manifest_toward_rust() {
    let dir = backend_package("backend_flag_rust", "backend = \"js\"\n");
    let output = vilan_plain(&[
        "build",
        "--backend",
        "rust",
        "--stdout",
        dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success() && printed_rust(&output),
        "`--backend rust` over `backend = \"js\"`: the native backend\n{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_backend_in_the_manifest_is_an_error_naming_the_two() {
    let dir = backend_package("backend_unknown", "backend = \"native\"\n");
    for command in ["build", "check"] {
        let output = vilan_plain(&[command, dir.to_str().unwrap()]);
        let text = combined(&output);
        assert!(
            !output.status.success()
                && text.contains(
                    "invalid `[package] backend`: unknown backend `native` (expected `js` or \
                     `rust`)"
                ),
            "`vilan {command}`:\n{text}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_of_a_native_package_addressed_by_path_builds_natively() {
    // The key is a fact about the package, and a file addressed by path
    // compiles as a file OF its package (G20).
    let dir = backend_package("backend_file_mode", "backend = \"rust\"\n");
    let file = dir.join("src/main.vl");
    let output = vilan_plain(&["build", "--stdout", file.to_str().unwrap()]);
    assert!(
        output.status.success() && printed_rust(&output),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_path_reads_the_backend_of_the_enclosing_package() {
    let dir = backend_package("backend_cwd", "backend = \"rust\"\n");
    let output = Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(["build", "--stdout"])
        .current_dir(dir.join("src"))
        .env("NO_COLOR", "1")
        .output()
        .expect("run vilan");
    assert!(
        output.status.success() && printed_rust(&output),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bare_file_with_no_manifest_still_builds_javascript() {
    let dir = temp_project("backend_bare_file");
    write(&dir, "main.vl", "fun main() {\n\tprint(\"bare\");\n}\n");
    let output = vilan_plain(&["build", "--stdout", dir.join("main.vl").to_str().unwrap()]);
    assert!(
        output.status.success() && !printed_rust(&output),
        "{}",
        combined(&output)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_native_package_with_entry_sections_is_refused_naming_the_key() {
    // The native backend builds ONE entry, and a package with
    // `[entry.<name>]` sections is a workspace of legs: the refusal names the
    // key that asked for it and the flag that overrides it, and the flag does.
    let dir = temp_project("backend_entries");
    write(
        &dir,
        "vilan.toml",
        "[package]\nname = \"app\"\nbackend = \"rust\"\n\n[entry.server]\ntarget = \"node\"\n",
    );
    write(&dir, "src/server.vl", "fun main() {\n\tprint(\"up\");\n}\n");
    let refused = vilan_plain(&["build", dir.to_str().unwrap()]);
    let text = combined(&refused);
    assert!(
        !refused.status.success()
            && text.contains("`backend = \"rust\"` (in ")
            && text.contains("builds ONE entry, not a workspace")
            && text.contains("pass `--backend js`"),
        "{text}"
    );
    let run = vilan_plain(&["run", dir.to_str().unwrap()]);
    assert!(
        !run.status.success() && combined(&run).contains("runs ONE entry, not a workspace"),
        "{}",
        combined(&run)
    );
    let overridden = vilan_plain(&["build", "--backend", "js", dir.to_str().unwrap()]);
    assert!(
        overridden.status.success() && dir.join("dist/server.mjs").is_file(),
        "`--backend js` builds the legs as JavaScript:\n{}",
        combined(&overridden)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_workspace_with_a_native_member_is_refused_naming_the_member() {
    // A `[project]` has no backend of its own; a member that asks for the
    // native one is named rather than quietly built as JavaScript.
    let dir = temp_project("backend_project_member");
    write(
        &dir,
        "vilan.toml",
        "[project]\npackages = [\"web\", \"desk\"]\n",
    );
    write(&dir, "web/vilan.toml", "[package]\nname = \"web\"\n");
    write(&dir, "web/src/main.vl", "fun main() {}\n");
    write(
        &dir,
        "desk/vilan.toml",
        "[package]\nname = \"desk\"\nbackend = \"rust\"\n",
    );
    write(&dir, "desk/src/main.vl", "fun main() {}\n");
    let refused = vilan_plain(&["build", dir.to_str().unwrap()]);
    let text = combined(&refused);
    assert!(
        !refused.status.success()
            && text.contains("`backend = \"rust\"` (in ")
            && text.contains("desk")
            && text.contains("builds ONE entry, not a workspace"),
        "{text}"
    );
    let overridden = vilan_plain(&["build", "--backend", "js", dir.to_str().unwrap()]);
    assert!(
        overridden.status.success(),
        "`--backend js` builds every member as JavaScript:\n{}",
        combined(&overridden)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_watch_and_inspect_name_the_manifest_key_when_it_chose_native() {
    // The JS dev loop and node's inspector do not exist natively; with the
    // key (and no flag) the refusal names the key, not a flag never typed.
    let dir = backend_package("backend_run_refusals", "backend = \"rust\"\n");
    // The refusal exits at once; if the key were NOT read, `run --watch`
    // would start the JavaScript dev loop and never exit. The deadline is
    // only that regression's failure mode, not an ordering this pin relies on.
    let mut child = Command::new(env!("CARGO_BIN_EXE_vilan"))
        .args(["run", "--watch", dir.to_str().unwrap()])
        .env("NO_COLOR", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run vilan");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while child.try_wait().expect("poll the child").is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("`vilan run --watch` did not refuse: it started a watch loop");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let watched = child.wait_with_output().expect("collect the output");
    let text = combined(&watched);
    assert!(
        !watched.status.success()
            && text.contains("`backend = \"rust\"` (in ")
            && text.contains("has no `--watch` yet"),
        "{text}"
    );
    let inspected = vilan_plain(&["run", "--inspect", dir.to_str().unwrap()]);
    let text = combined(&inspected);
    assert!(
        !inspected.status.success()
            && text.contains("`backend = \"rust\"` (in ")
            && text.contains("runs no node"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backend_rust_in_the_manifest_makes_a_bare_run_and_build_native() {
    // The two real native builds: `vilan run .` and `vilan build .` with no
    // flag, in the package directory — the owner's exact commands.
    let dir = backend_package("backend_rust_run", "backend = \"rust\"\n");
    let ran = vilan_native_in(&dir, &["run", "."]);
    assert!(
        ran.status.success() && String::from_utf8_lossy(&ran.stdout).contains("hello native"),
        "{}",
        combined(&ran)
    );
    assert!(
        dir.join("dist/native").is_dir(),
        "the native run built under dist/native/"
    );
    let _ = std::fs::remove_dir_all(dir.join("dist"));
    let built = vilan_native_in(&dir, &["build", "."]);
    assert!(
        built.status.success() && dir.join("dist/native").is_dir(),
        "{}",
        combined(&built)
    );
    assert!(
        !dir.join("src/main.mjs").exists() && !dir.join("main.mjs").exists(),
        "and no JavaScript bundle beside it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
