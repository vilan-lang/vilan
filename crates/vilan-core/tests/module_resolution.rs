//! Filesystem-backed tests for package-module resolution (P1): a `pkg::` module
//! resolves equivalently whether it's a flat `foo.vl` or a directory `foo/lib.vl`,
//! both existing is an ambiguity error, and the `none` platform gates out the
//! platform `std` layers. These need real files on disk (the loader reads them),
//! so each writes a throwaway package directory and analyzes against it.
//!
//! # No assertion in this suite reads a clock (N116)
//!
//! The suite runs eleven ways at once, under `nextest -j 32` with other lanes
//! building beside it, and a duration measured there is a measurement of the
//! machine. That is true of a WALL reading and it is true of the two CPU
//! clocks as well: `/proc/self/stat` is the whole PROCESS's CPU, so every
//! other test thread's work lands in it, and a thread clock at eight
//! microseconds is a handful of scheduler slices on caches somebody else owns.
//! M75's own bound went NEGATIVE under a parallel lane (`-10 ms` for the
//! delta a collision was supposed to cost), which is not a regression and not
//! a pass — it is noise wearing a millisecond label.
//!
//! So a performance claim in this suite is asserted over a COUNT the pass
//! itself produces — rows banked, bodies walked, candidates visited — which is
//! the property an index has and a scan does not, and which does not move when
//! the box is busy. The durations are still MEASURED and still PRINTED, tagged
//! with the load average, because a number to look at is worth having; what
//! they are not is a thing that can fail. A budget that genuinely must read a
//! clock lives behind `#[ignore]` and is asserted in release only
//! (`vilan-lsp`'s `keystroke::gate` is the worked example).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use vilan_core::manifest::PreludeSpec;

mod scratch;
use vilan_core::{
    EntryMode, Error, Layer, MacroLimits, PackageSpec, Platform, PlatformPattern, PreludeRepair,
    Workspace, analyze_source,
};

fn std_spec() -> PackageSpec {
    vilan_core::manifest::resolve_std(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std"),
    )
}

/// Writes `files` (relative path → contents) into a fresh temp package directory,
/// analyzes `entry` (also relative) against it as `pkg_root`, and returns the raw
/// diagnostics (message + span). The directory is removed before returning.
fn analyze_package_raw(files: &[(&str, &str)], entry: &str, platform: Platform) -> Vec<Error> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    errors
}

/// B456: writes `files` into a fresh package, compiles `entry` through the
/// whole pipeline and runs the result with `node`, returning its stdout — for
/// the pins whose claim is WHICH body a cross-module call reached.
fn run_package(files: &[(&str, &str)], entry: &str) -> String {
    run_node(&emit_package(files, entry, Platform::default()))
}

/// Writes `files` into a fresh package and compiles `entry` through the whole
/// pipeline for `platform`, returning the emitted JavaScript — for the pins
/// whose claim is about what a cross-module program EMITS (B519).
fn emit_package(files: &[(&str, &str)], entry: &str, platform: Platform) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_run_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    assert!(
        errors.is_empty(),
        "{:?}",
        errors.iter().map(|error| &error.msg).collect::<Vec<_>>()
    );
    let js = vilan_core::transform(
        &program.expect("a program"),
        &vilan_core::BuildOptions::default(),
    )
    .expect("the program emits");
    let _ = std::fs::remove_dir_all(&dir);
    js
}

/// Runs emitted JavaScript with `node` and returns its stdout; a failing run
/// fails the test with its stderr.
fn run_node(js: &str) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let script = scratch::root().join(format!(
        "vilan_modres_script_{}_{unique}.mjs",
        std::process::id()
    ));
    std::fs::write(&script, js).unwrap();
    let output = std::process::Command::new("node")
        .arg(&script)
        .output()
        .expect("run node");
    let _ = std::fs::remove_file(&script);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// As [`analyze_package_raw`], but just the diagnostic messages.
fn analyze_package(files: &[(&str, &str)], entry: &str, platform: Platform) -> Vec<String> {
    analyze_package_raw(files, entry, platform)
        .into_iter()
        .map(|error| error.msg)
        .collect()
}

/// As [`analyze_package_raw`], but the package lives ONLY in the open-document
/// overlay — nothing is written to disk, and the root never exists. This is the
/// editor's unsaved-buffer world, and the same world a compiler running without
/// a filesystem sees (D11 S1).
///
/// The root is per-call unique because the overlay is one process-wide map and
/// the test binary runs in parallel: two tests sharing `/overlay/foo.vl` would
/// resolve into each other. Entries are removed before returning for the same
/// reason.
fn analyze_overlay_package(files: &[(&str, &str)], entry: &str, platform: Platform) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = PathBuf::from(format!("/vilan_overlay_{}_{unique}", std::process::id()));
    let paths: Vec<PathBuf> = files
        .iter()
        .map(|(relative, contents)| {
            let path = root.join(relative);
            vilan_core::analyzer::set_document_overlay(&path, Some((*contents).to_string()));
            path
        })
        .collect();
    let entry_path = root.join(entry);
    let source = vilan_core::util::read_source(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &root,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    for path in &paths {
        vilan_core::analyzer::set_document_overlay(path, None);
    }
    errors.into_iter().map(|error| error.msg).collect()
}

const ENTRY: &str = "import std::io::print;\nimport pkg::foo::bar;\nfun main() { print(bar()); }\n";
const MODULE: &str = "fun bar(): i32 { 7 }\n";

/// D11 S1, and the LSP's unsaved-file bug: a module that exists ONLY as an open
/// buffer resolves. Before, `resolve_module_file` asked the disk alone, returned
/// `None` for a file the user had just created and not saved, and the caller
/// skipped the name — so `load_package_module`, the one place that ever read the
/// overlay, was never reached and the import diagnosed as missing.
#[test]
fn a_module_that_exists_only_in_the_overlay_resolves() {
    let errors = analyze_overlay_package(
        &[("main.vl", ENTRY), ("foo.vl", MODULE)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile with no file on disk, got: {errors:#?}"
    );
}

/// The nested form resolves overlay-only too — `resolve_module_file` probes two
/// candidate paths, and both must ask the overlay or the directory shape stays
/// editor-invisible while the flat one works.
#[test]
fn a_nested_overlay_module_resolves() {
    let errors = analyze_overlay_package(
        &[("main.vl", ENTRY), ("foo/lib.vl", MODULE)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected the directory form to resolve from the overlay, got: {errors:#?}"
    );
}

/// Precision: resolution did not become permissive. An import naming a module
/// that is in neither the overlay nor the disk still fails, so the new arm
/// answers "is it buffered", not "yes".
#[test]
fn an_absent_overlay_module_still_fails_to_resolve() {
    let errors = analyze_overlay_package(&[("main.vl", ENTRY)], "main.vl", Platform::default());
    assert!(
        errors.iter().any(|error| error.contains("bar")),
        "expected the missing module to still diagnose, got: {errors:#?}"
    );
}

/// The overlay is the file's CURRENT truth, so it outranks a stale disk copy —
/// the E6 rule, pinned here at the resolution layer rather than the LSP's.
/// The disk says `bar` returns 1; the buffer says 7. A clean compile that also
/// sees the buffer's value proves the overlay won, not merely that something
/// resolved.
#[test]
fn the_overlay_outranks_the_file_on_disk() {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!(
        "vilan_overlay_disk_{}_{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.vl"), ENTRY).unwrap();
    std::fs::write(dir.join("foo.vl"), "fun bar(): i32 { 1 }\n").unwrap();

    let buffered = dir.join("foo.vl");
    vilan_core::analyzer::set_document_overlay(&buffered, Some(MODULE.to_string()));
    let read_back = vilan_core::util::read_source(&buffered).unwrap();
    vilan_core::analyzer::set_document_overlay(&buffered, None);
    let from_disk = vilan_core::util::read_source(&buffered).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(read_back, MODULE, "the overlay must win over the disk copy");
    assert_eq!(
        from_disk, "fun bar(): i32 { 1 }\n",
        "clearing the overlay must restore disk truth"
    );
}

/// The BOM asymmetry, which the seam move could silently have erased: disk text
/// is BOM-stripped so spans index the source proper, and buffered text is
/// returned exactly as the client sent it (the client's line index is
/// authoritative, and VS Code already strips the BOM over the wire). Stripping
/// a buffer again here would shift every span in it by three bytes.
#[test]
fn a_buffer_keeps_its_byte_order_mark_while_a_disk_read_drops_one() {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_overlay_bom_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bom.vl");
    std::fs::write(&path, "\u{feff}fun bar(): i32 { 7 }\n").unwrap();

    let from_disk = vilan_core::util::read_source(&path).unwrap();
    vilan_core::analyzer::set_document_overlay(
        &path,
        Some("\u{feff}fun bar(): i32 { 7 }\n".to_string()),
    );
    let buffered = vilan_core::util::read_source(&path).unwrap();
    vilan_core::analyzer::set_document_overlay(&path, None);
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        !from_disk.starts_with('\u{feff}'),
        "a disk read must drop the BOM"
    );
    assert!(
        buffered.starts_with('\u{feff}'),
        "a buffer must be returned verbatim, BOM included"
    );
}

#[test]
fn flat_module_resolves() {
    let errors = analyze_package(
        &[("main.vl", ENTRY), ("foo.vl", MODULE)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn lib_module_resolves() {
    // The directory form `foo/lib.vl` resolves identically to the flat `foo.vl`.
    let errors = analyze_package(
        &[("main.vl", ENTRY), ("foo/lib.vl", MODULE)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn both_forms_is_ambiguous() {
    let errors = analyze_package(
        &[
            ("main.vl", ENTRY),
            ("foo.vl", MODULE),
            ("foo/lib.vl", MODULE),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.iter().any(|error| error.contains("ambiguous")),
        "expected an ambiguity error, got: {errors:#?}"
    );
}

#[test]
fn none_platform_rejects_reaching_platform_std() {
    // A `none` (pure-library) platform admits only base-layer code. Importing a
    // process-layer module is fine (coloring: imports are not the checkpoint);
    // REACHING it from the entry is the violation.
    let import_only = "import std::http;\nfun main() {}\n";
    let errors = analyze_package(&[("main.vl", import_only)], "main.vl", Platform::None);
    assert!(errors.is_empty(), "import alone is legal: {errors:#?}");

    let reaching = "import std::http::Server;\nfun main() { Server::builder(); }\n";
    let errors = analyze_package(&[("main.vl", reaching)], "main.vl", Platform::None);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("requires the `@process` platform its file declares")),
        "expected a platform-coloring violation, got: {errors:#?}"
    );
}

#[test]
fn none_platform_allows_base_std() {
    // Base std (e.g. `print`) is universal — a `none` platform still type-checks it.
    let entry = "import std::io::print;\nfun main() { print(1); }\n";
    let errors = analyze_package(&[("main.vl", entry)], "main.vl", Platform::None);
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

// --- Multi-package workspaces (P2) -----------------------------------------

/// A dependency package for [`analyze_workspace`]: how the entry imports it
/// (`import_name`) and its files (relative path → contents, including a `lib.vl`).
struct Dep {
    import_name: &'static str,
    files: &'static [(&'static str, &'static str)],
}

/// Analyzes an entry program against a set of dependency packages (P2). The entry
/// lives in its own `app/` directory; each dependency in `<import_name>/`. Builds
/// the `Workspace` (entry depends on every dep, each a base-only pure library) and
/// returns the diagnostics. Dependencies are not interdependent here (the loader's
/// transitive edges are exercised through `lib.vl` seeding within a dep).
fn analyze_workspace(entry: &str, deps: &[Dep], platform: Platform) -> Vec<String> {
    analyze_workspace_files(&[("main.vl", entry)], deps, platform)
}

/// As [`analyze_workspace`], but the entry package may have sibling module files
/// (relative path → contents); `main.vl` among them is the entry.
fn analyze_workspace_files(
    entry_files: &[(&str, &str)],
    deps: &[Dep],
    platform: Platform,
) -> Vec<String> {
    with_workspace(entry_files, deps, platform, |_program, errors| {
        errors
            .into_iter()
            .map(|error| {
                format!(
                    "{}{}",
                    error.msg,
                    error
                        .note
                        .map(|note| format!(" || NOTE: {}", note.msg))
                        .unwrap_or_default()
                )
            })
            .collect()
    })
}

/// Lays the workspace of [`analyze_workspace_files`] out on disk, analyzes its
/// entry, and hands the analysis to `then` while the files still exist (so a
/// caller can emit from it), removing the tree afterwards.
fn with_workspace<R>(
    entry_files: &[(&str, &str)],
    deps: &[Dep],
    platform: Platform,
    then: impl FnOnce(Option<vilan_core::Program<'static>>, Vec<Error>) -> R,
) -> R {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_ws_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    for (relative, contents) in entry_files {
        let path = app_dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = app_dir.join("main.vl");

    let mut packages = Vec::new();
    let mut entry_dependencies = Vec::new();
    for (index, dep) in deps.iter().enumerate() {
        let dep_root = root.join(dep.import_name);
        for (relative, contents) in dep.files {
            let path = dep_root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
        packages.push(PackageSpec {
            base_root: dep_root,
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        });
        entry_dependencies.push((dep.import_name.to_string(), index));
    }
    let workspace = Workspace {
        packages,
        entry_dependencies,
        macro_limits: MacroLimits::default(),
        entry_prelude: Default::default(),
        ..Workspace::default()
    };

    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app_dir,
        &entry_path,
        Some(platform),
        &workspace,
    );
    let answer = then(program, errors);
    let _ = std::fs::remove_dir_all(&root);
    answer
}

#[test]
fn cross_package_import_resolves() {
    let entry =
        "import std::io::print;\nimport common::greeting;\nfun main() { print(greeting()); }\n";
    let common = Dep {
        import_name: "common",
        files: &[("lib.vl", "fun greeting(): str { \"hi\" }\n")],
    };
    let errors = analyze_workspace(entry, &[common], Platform::default());
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn cross_package_submodule_resolves() {
    // `common::shape::area` descends into a submodule of the dependency, whose own
    // `pkg::` self-reference (from `lib.vl`) stays within `common`.
    let entry =
        "import std::io::print;\nimport common::shape::area;\nfun main() { print(area(2)); }\n";
    let common = Dep {
        import_name: "common",
        files: &[
            ("lib.vl", "import pkg::shape::area;\n"),
            ("shape.vl", "fun area(side: i32): i32 { side * side }\n"),
        ],
    };
    let errors = analyze_workspace(entry, &[common], Platform::default());
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn dependency_pkg_self_reference_is_isolated() {
    // The dependency's `pkg::helper` must resolve to ITS OWN `helper`, not the
    // entry's same-named module. The entry also has a `helper` with a different
    // signature; if `pkg::` leaked across packages, one side would mistype.
    let entry = concat!(
        "import std::io::print;\n",
        "import pkg::helper::entry_value;\n",
        "import common::greeting;\n",
        "fun main() { print(entry_value()); print(greeting()); }\n",
    );
    let common = Dep {
        import_name: "common",
        files: &[
            (
                "lib.vl",
                "import pkg::helper::dep_value;\nfun greeting(): i32 { dep_value() }\n",
            ),
            ("helper.vl", "fun dep_value(): i32 { 1 }\n"),
        ],
    };
    // The entry's own `pkg::helper` sibling lives next to the entry.
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_wsiso_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("main.vl"), entry).unwrap();
    std::fs::write(app_dir.join("helper.vl"), "fun entry_value(): i32 { 9 }\n").unwrap();
    let dep_root = root.join("common");
    for (relative, contents) in common.files {
        let path = dep_root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: dep_root,
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("common".to_string(), 0)],
        macro_limits: MacroLimits::default(),
        entry_prelude: Default::default(),
        ..Workspace::default()
    };
    let entry_path = app_dir.join("main.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app_dir,
        &entry_path,
        Some(Platform::default()),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&root);
    let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn a_workspace_dependency_edge_named_std_is_refused() {
    // E88 (defensive since L12): a manifest declaring a dependency named `std`
    // is refused up front, but a programmatically built `Workspace` (wasm,
    // embedders, this very harness) could still stage one — and the analyzer
    // bound it OVER the standard library (`resolve_import_root` checks
    // dependency edges first) while the IDE's completion answered the stdlib:
    // one name, two resolvers, two answers. The `analyze` funnel now reports
    // the edge and drops it, so `std::` keeps meaning the standard library
    // for every resolver.
    let entry = "import std::io::print;\nfun main() { print(\"hi\") }\n";
    let imposter = Dep {
        import_name: "std",
        files: &[("lib.vl", "fun shadow(): str { \"shadow\" }\n")],
    };
    let errors = analyze_workspace(entry, &[imposter], Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`std` is a reserved package name")),
        "expected the reserved-name refusal, got: {errors:#?}"
    );
    // Dropped, not fatal: `std::io::print` still resolves to the real standard
    // library, so the refusal is the only diagnostic.
    assert_eq!(
        errors.len(),
        1,
        "`std::io::print` must keep resolving to the standard library: {errors:#?}"
    );
}

#[test]
fn a_workspace_dependency_edge_named_pkg_is_refused() {
    // The other root the world itself owns. Unlike `std`, a `pkg` edge was
    // never consulted (`resolve_import_root` answers the importing package's
    // own namespace first), so pre-refusal the declaration was silently dead —
    // now it is loud, matching the manifest layer's L12 refusal.
    let entry = "fun main() {}\n";
    let imposter = Dep {
        import_name: "pkg",
        files: &[("lib.vl", "fun shadow(): str { \"shadow\" }\n")],
    };
    let errors = analyze_workspace(entry, &[imposter], Platform::default());
    assert_eq!(
        errors.len(),
        1,
        "expected exactly the reserved-name refusal, got: {errors:#?}"
    );
    assert!(
        errors[0].contains("`pkg` is a reserved package name"),
        "expected the reserved-name refusal, got: {errors:#?}"
    );
}

#[test]
fn unknown_dependency_name_errors() {
    // The entry imports a package it doesn't declare — resolution finds no such
    // root and reports it (rather than silently resolving against another package).
    let entry = "import other::thing;\nfun main() {}\n";
    let common = Dep {
        import_name: "common",
        files: &[("lib.vl", "fun greeting(): str { \"hi\" }\n")],
    };
    let errors = analyze_workspace(entry, &[common], Platform::default());
    assert!(
        !errors.is_empty(),
        "expected an unresolved-import error for `other`"
    );
}

// --- Cross-platform import error recovery (P3) -----------------------------

#[test]
fn cross_platform_std_import_does_not_cascade() {
    // A browser build of a Node program: the two cross-platform imports are reported,
    // but `std::http`/`std::fs` still load for typing, so `Server`,
    // `read_file_to_str`, etc. resolve and there's no unresolved-name cascade.
    let entry = concat!(
        "import std::http::{ Server, Response };\n",
        "import std::fs::read_file_to_str;\n",
        "fun main() {\n",
        "    let data = read_file_to_str(\"x.txt\");\n",
        "    let server = Server::builder().port(3000).build();\n",
        "    server.start();\n",
        "}\n",
    );
    let errors = analyze_package(&[("main.vl", entry)], "main.vl", Platform::Browser);
    assert!(
        errors
            .iter()
            .any(|e| e
                .contains("`read_file_to_str` requires the `@process` platform its file declares")),
        "missing the fs boundary violation: {errors:#?}"
    );
    assert!(
        errors.iter().any(
            |e| e.contains("requires the `@process` platform its file declares")
                && e.contains("main → builder")
        ),
        "missing the http boundary violation: {errors:#?}"
    );
    assert!(
        !errors.iter().any(|e| e.contains("cannot find")),
        "expected no cascade, got: {errors:#?}"
    );
}

#[test]
fn cross_platform_diagnostic_is_spanned() {
    // The violation anchors at the user CALL SITE (not EMPTY_SPAN at 0..0, and
    // not the import — proposal/platform-coloring.md §3.6).
    let entry = "import std::http::Server;\nfun main() { Server::builder(); }\n";
    let errors = analyze_package_raw(&[("main.vl", entry)], "main.vl", Platform::Browser);
    let http = errors
        .iter()
        .find(|e| {
            e.msg
                .contains("requires the `@process` platform its file declares")
        })
        .expect("a platform-coloring violation");
    let range = http.span.into_range();
    assert!(
        range.start < range.end && range.start > 0,
        "expected a real call span, got {range:?}"
    );
}

#[test]
fn cross_platform_transitive_import_not_reported() {
    // Importing `std::http` reports `http` once; the modules it pulls in
    // transitively (std-internal) load but are not separately gated.
    let entry = "import std::http::Server;\nfun main() { Server::builder(); }\n";
    let errors = analyze_package(&[("main.vl", entry)], "main.vl", Platform::Browser);
    let violations = errors
        .iter()
        .filter(|e| e.contains("cannot run on"))
        .count();
    assert_eq!(
        violations, 1,
        "one violation at the boundary, not one per function inside the layer: {errors:#?}"
    );
    assert!(errors.iter().any(|e| e.contains("main → builder")));
}

/// A154: the moved-module refusal anchors at the OLD module's own segment —
/// `dom`, `rpc_server`, or the `web` of `std::web::Signal` — which is exactly
/// the span the editor's fix (`moved_std_module_fix`) replaces.
#[test]
fn a154_the_moved_module_refusal_anchors_at_the_old_segment() {
    for (entry, segment) in [
        ("import std::dom::create_element;\nfun main() {}\n", "dom"),
        (
            "import std::{ rpc_server::Server };\nfun main() {}\n",
            "rpc_server",
        ),
        ("import std::web::Signal;\nfun main() {}\n", "web"),
    ] {
        let errors = analyze_package_spanned(&[("main.vl", entry)], "main.vl", Platform::Browser);
        let (message, file, range) = errors
            .iter()
            .find(|(message, ..)| message.contains(" moved to `std::"))
            .unwrap_or_else(|| panic!("a moved-module refusal for {entry:?}: {errors:?}"));
        assert_eq!(file, "main.vl");
        assert_eq!(&entry[range.clone()], segment, "{message}");
        let fix = vilan_core::parsing::moved_std_module_fix(
            entry,
            message,
            vilan_core::Span::from(range.clone()),
        )
        .expect("the refusal carries its fix");
        let mut fixed = entry.to_string();
        fixed.replace_range(fix.span.into_range(), &fix.replacement);
        let after = analyze_package(&[("main.vl", &fixed)], "main.vl", Platform::Browser);
        assert!(
            after
                .iter()
                .all(|message| !message.contains(" moved to `std::")),
            "the fixed import resolves: {fixed:?} {after:?}"
        );
    }
}

#[test]
fn platform_modules_load_for_typing_under_opposite_platform() {
    // Loading a cross-platform std module purely to type-check it must not introduce
    // spurious errors beyond the single cross-platform diagnostic (P3 Q5 sweep).
    for (module, platform) in [
        ("http", Platform::Browser),
        ("fs", Platform::Browser),
        ("process", Platform::Browser),
        ("web::dom", Platform::default()),
        ("web::ui", Platform::default()),
    ] {
        let entry = format!("import std::{module};\nfun main() {{}}\n");
        let errors = analyze_package(&[("main.vl", &entry)], "main.vl", platform);
        assert!(
            errors.is_empty(),
            "`std::{module}` under {platform:?}: importing without reaching is legal \
             (elision), and loading-for-typing introduces no errors: {errors:#?}"
        );
    }
}

// --- Library platform layers (L1) ------------------------------------------

/// Sets up a library `plat` with layers — a base module `shared`, a `process`-layer
/// `nodeonly`, and a `clock` present in both layers (process returns `i32`, browser
/// `str`) — and an empty base `lib.vl`. Analyzes `entry` (which imports from `plat`)
/// for `platform`, returning the diagnostics.
fn analyze_layered(entry: &str, platform: Platform) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_layer_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let entry_path = app.join("main.vl");
    std::fs::write(&entry_path, entry).unwrap();

    let plat = root.join("plat");
    let put = |rel: &str, contents: &str| {
        let path = plat.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    put("src/lib.vl", "");
    put("src/shared.vl", "fun shared(): i32 { 0 }\n");
    put("src/process/nodeonly.vl", "fun nodeonly(): i32 { 1 }\n");
    put("src/process/clock.vl", "fun clock(): i32 { 1 }\n");
    put("src/browser/clock.vl", "fun clock(): str { \"x\" }\n");

    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: plat.join("src"),
            layers: vec![
                Layer {
                    name: "process".to_string(),
                    // The `@process` family (node + deno), like real `std`.
                    patterns: PlatformPattern::parse("@process").unwrap(),
                    root: plat.join("src/process"),
                },
                Layer {
                    name: "browser".to_string(),
                    patterns: vec![PlatformPattern::Browser],
                    root: plat.join("src/browser"),
                },
            ],
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("plat".to_string(), 0)],
        macro_limits: MacroLimits::default(),
        entry_prelude: Default::default(),
        ..Workspace::default()
    };
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app,
        &entry_path,
        Some(platform),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&root);
    errors
        .into_iter()
        .map(|error| {
            format!(
                "{}{}",
                error.msg,
                error
                    .note
                    .map(|note| format!(" || NOTE: {}", note.msg))
                    .unwrap_or_default()
            )
        })
        .collect()
}

#[test]
fn base_module_available_for_all_platforms() {
    let entry = "import plat::shared::shared;\nfun main() { shared() }\n";
    assert!(analyze_layered(entry, Platform::default()).is_empty());
    assert!(analyze_layered(entry, Platform::Browser).is_empty());
}

#[test]
fn layer_module_available_only_for_its_platform() {
    let entry = "import plat::nodeonly::nodeonly;\nfun main() { nodeonly() }\n";
    assert!(
        analyze_layered(entry, Platform::default()).is_empty(),
        "the process-layer module is available for a node build"
    );
    let browser = analyze_layered(entry, Platform::Browser);
    assert!(
        browser
            .iter()
            .any(|e| e.contains("requires the `process` layer of `plat`")
                && e.contains("cannot run on `browser`")),
        "expected a platform-coloring violation for browser, got: {browser:#?}"
    );
    assert!(
        !browser.iter().any(|e| e.contains("cannot find")),
        "the module still loads for typing (no cascade): {browser:#?}"
    );
}

#[test]
fn varying_module_resolves_the_platform_version() {
    // `clock` is `i32` in the process layer, `str` in the browser layer. Passing it
    // to an `i32` parameter type-checks for node and fails for browser — proving the
    // build platform's version loaded (the P4 case, structurally).
    let entry = concat!(
        "import plat::clock::clock;\n",
        "fun need_int(n: i32) {}\n",
        "fun main() { need_int(clock()) }\n",
    );
    assert!(
        analyze_layered(entry, Platform::default()).is_empty(),
        "node `clock` is i32"
    );
    assert!(
        !analyze_layered(entry, Platform::Browser).is_empty(),
        "browser `clock` is str — a type mismatch, proving the browser version loaded"
    );
}

#[test]
fn base_lib_reexporting_a_layer_module_errors() {
    // A library whose base `lib.vl` re-exports `nodeonly` (a process-layer module):
    // the public surface must be platform-agnostic, so this is a Q4 violation.
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_q4_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let entry_path = app.join("main.vl");
    std::fs::write(
        &entry_path,
        "import plat::shared::shared;\nfun main() { shared() }\n",
    )
    .unwrap();
    let plat = root.join("plat");
    let put = |rel: &str, contents: &str| {
        let path = plat.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    put("src/lib.vl", "export import pkg::nodeonly::nodeonly;\n");
    put("src/shared.vl", "fun shared(): i32 { 0 }\n");
    put("src/process/nodeonly.vl", "fun nodeonly(): i32 { 1 }\n");
    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: plat.join("src"),
            layers: vec![Layer {
                name: "process".to_string(),
                patterns: vec![PlatformPattern::Node { version: None }],
                root: plat.join("src/process"),
            }],
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("plat".to_string(), 0)],
        macro_limits: MacroLimits::default(),
        entry_prelude: Default::default(),
        ..Workspace::default()
    };
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app,
        &entry_path,
        Some(Platform::default()),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&root);
    let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("re-exports") && e.contains("nodeonly")),
        "expected a base-lib re-export error, got: {errors:#?}"
    );
}

// --- Deno joins `@process` (a second process runtime) ----------------------

/// The current `deno` platform (parsed so a test needn't name the version).
fn deno() -> Platform {
    Platform::parse("deno").expect("deno is a supported platform")
}

#[test]
fn process_layer_std_is_reachable_for_deno() {
    // `std::http` lives in the `process` layer (serves `@process`). Deno is in
    // `@process`, so the import resolves with no cross-platform error — its
    // `node:`-compat bindings are portable across the family (proposal §5).
    let entry = "import std::http::Server;\nfun main() { Server::builder(); }\n";
    let errors = analyze_package(&[("main.vl", entry)], "main.vl", deno());
    assert!(
        errors.is_empty(),
        "std::http should be reachable for deno: {errors:#?}"
    );
}

#[test]
fn browser_layer_std_is_cross_platform_for_deno() {
    // The browser layer doesn't serve deno: reaching a browser-layer function
    // from a deno build is a coloring violation (pattern matching, not names).
    let entry = "import std::web::router::navigate;\nfun main() { navigate(\"/x\"); }\n";
    let errors = analyze_package(&[("main.vl", entry)], "main.vl", deno());
    assert!(
        errors
            .iter()
            .any(|e| e.contains("requires the `browser` platform its file declares")),
        "reaching the browser module should violate for deno: {errors:#?}"
    );
}

#[test]
fn layered_process_module_serves_deno() {
    // The `plat` fixture's `process` layer declares `@process`, so `nodeonly` is
    // available for a deno build and `clock` resolves to the process version (i32),
    // exactly as for node — one layer, the whole family.
    assert!(
        analyze_layered(
            "import plat::nodeonly::nodeonly;\nfun main() { nodeonly() }\n",
            deno()
        )
        .is_empty(),
        "the process-layer module should be available for deno"
    );
    let clock = concat!(
        "import plat::clock::clock;\n",
        "fun need_int(n: i32) {}\n",
        "fun main() { need_int(clock()) }\n",
    );
    assert!(
        analyze_layered(clock, deno()).is_empty(),
        "deno resolves the process `clock` (i32), like node"
    );
}

// --- Platform contract check (§4.2 completeness) ----------------------------

/// Writes a library tree under a fresh temp dir — `base` files in `src/`, `process`
/// files in `src/process` (a layer serving `@process`), `browser` files in
/// `src/browser` — then runs the structural platform contract check over it and
/// returns the violation messages.
fn contract_violations(
    base: &[(&str, &str)],
    process: &[(&str, &str)],
    browser: &[(&str, &str)],
) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_contract_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let put = |dir: &std::path::Path, files: &[(&str, &str)]| {
        std::fs::create_dir_all(dir).unwrap();
        for (name, contents) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    };
    let src = root.join("src");
    put(&src, base);
    put(&src.join("process"), process);
    put(&src.join("browser"), browser);
    let spec = PackageSpec {
        base_root: src.clone(),
        layers: vec![
            Layer {
                name: "process".to_string(),
                patterns: PlatformPattern::parse("@process").unwrap(),
                root: src.join("process"),
            },
            Layer {
                name: "browser".to_string(),
                patterns: vec![PlatformPattern::Browser],
                root: src.join("browser"),
            },
        ],
        dependencies: Vec::new(),
        surface: true,
        member: false,
        prelude: Default::default(),
    };
    let violations = vilan_core::analyzer::check_library_contract(&spec)
        .into_iter()
        .map(|error| error.msg)
        .collect();
    let _ = std::fs::remove_dir_all(&root);
    violations
}

#[test]
fn a_library_contract_check_keeps_the_position_in_prose() {
    // E100's other half. `vilan check <library>` walks a package's modules
    // without registering any of them as a source and renders MESSAGES only, so
    // there is no file for a span to index into — the file and the position stay
    // in the text, which is exactly what every module parse error used to do.
    // The mid-edit unclosed `(` at end of input (B446: `fun broken( {` is a
    // located demand at the `{` now, not an unclosed opener).
    let violations =
        contract_violations(&[("lib.vl", ""), ("broken.vl", "fun broken(\n")], &[], &[]);
    assert!(
        violations.iter().any(|violation| {
            violation.contains("parse error in")
                && violation.contains("broken.vl")
                && violation.contains("line 1, column 11")
        }),
        "{violations:?}"
    );
}

/// A154: std's layered modules sit under namespaces (`src/browser/web/ui.vl`
/// is `web::ui`), and the contract walked a root's TOP level only — so a module
/// nested in a layer was never checked at all. A nested browser module reaching
/// a process-only module is the violation a flat one always was, and a nested
/// one staying in its served set is clean.
#[test]
fn a154_a_module_nested_in_a_layer_is_held_to_the_contract() {
    let violations = contract_violations(
        &[("lib.vl", "")],
        &[("net/server.vl", "fun serve(): i32 { 1 }\n")],
        &[(
            "web/widget.vl",
            "import pkg::net::server::serve;\nfun widget(): i32 { serve() }\n",
        )],
    );
    assert!(
        violations
            .iter()
            .any(|violation| violation.contains("`web::widget` imports `pkg::net::server")),
        "the nested browser module's reach into the process layer is a violation: \
         {violations:#?}"
    );
    let clean = contract_violations(
        &[("lib.vl", ""), ("util.vl", "fun util(): i32 { 1 }\n")],
        &[],
        &[(
            "web/widget.vl",
            "import pkg::util::util;\nfun widget(): i32 { util() }\n",
        )],
    );
    assert!(clean.is_empty(), "{clean:#?}");
}

#[test]
fn contract_ok_when_each_module_stays_within_its_served_set() {
    // A base module importing a base sibling (available everywhere) and a process
    // module importing a process sibling (available across `@process`) — both within
    // the platforms their own layer serves.
    let violations = contract_violations(
        &[
            ("lib.vl", ""),
            ("util.vl", "fun util(): i32 { 1 }\n"),
            (
                "core.vl",
                "import pkg::util::util;\nfun core(): i32 { util() }\n",
            ),
        ],
        &[
            ("feature.vl", "fun feature(): i32 { 1 }\n"),
            (
                "service.vl",
                "import pkg::feature::feature;\nfun service(): i32 { feature() }\n",
            ),
        ],
        &[],
    );
    assert!(
        violations.is_empty(),
        "expected no contract violations, got: {violations:#?}"
    );
}

#[test]
fn contract_flags_base_module_reaching_into_a_layer() {
    // A base module serves every host, so importing a process-only module breaks the
    // contract for the platforms the process layer doesn't serve (the browser).
    let violations = contract_violations(
        &[
            ("lib.vl", ""),
            (
                "core.vl",
                "import pkg::feature::feature;\nfun core(): i32 { feature() }\n",
            ),
        ],
        &[("feature.vl", "fun feature(): i32 { 1 }\n")],
        &[],
    );
    assert!(
        violations
            .iter()
            .any(|m| m.contains("core") && m.contains("feature") && m.contains("browser")),
        "expected a completeness violation naming `browser`, got: {violations:#?}"
    );
}

#[test]
fn contract_flags_process_module_reaching_into_the_browser_layer() {
    // A process module serves `@process` (node/deno/bun), so importing a browser-only
    // module isn't available for any of them — a violation, even though neither
    // module is in the base.
    let violations = contract_violations(
        &[("lib.vl", "")],
        &[(
            "service.vl",
            "import pkg::widget::widget;\nfun service(): i32 { widget() }\n",
        )],
        &[("widget.vl", "fun widget(): i32 { 1 }\n")],
    );
    assert!(
        violations
            .iter()
            .any(|m| m.contains("service") && m.contains("widget")),
        "expected a violation for the process→browser import, got: {violations:#?}"
    );
}

/// F28: a base file that DECLARES its platform (`[platform("@process")] mod
/// self;`) promises that platform, exactly as the layer directory it replaces
/// did — so it may import a process-layer module, and importing a
/// browser-layer one is still the violation.
#[test]
fn f28_contract_holds_a_declared_base_file_to_its_own_platform() {
    let clean = contract_violations(
        &[
            ("lib.vl", ""),
            (
                "service.vl",
                "[platform(\"@process\")] mod self;\n\nimport pkg::feature::feature;\nfun service(): i32 { feature() }\n",
            ),
        ],
        &[("feature.vl", "fun feature(): i32 { 1 }\n")],
        &[],
    );
    assert!(clean.is_empty(), "{clean:#?}");
    let violations = contract_violations(
        &[
            ("lib.vl", ""),
            (
                "service.vl",
                "[platform(\"@process\")] mod self;\n\nimport pkg::widget::widget;\nfun service(): i32 { widget() }\n",
            ),
        ],
        &[],
        &[("widget.vl", "fun widget(): i32 { 1 }\n")],
    );
    assert!(
        violations
            .iter()
            .any(|m| m.contains("service") && m.contains("widget") && m.contains("node")),
        "{violations:#?}"
    );
}

#[test]
fn contract_ignores_item_reexports_and_typos() {
    // `pkg::helper` here names an item re-exported through resolution, not a module
    // file — the contract check leaves it to ordinary name resolution.
    let violations = contract_violations(
        &[("lib.vl", "export import pkg::missing::thing;\n")],
        &[],
        &[],
    );
    assert!(
        violations.is_empty(),
        "a non-module `pkg::` ref isn't a contract concern: {violations:#?}"
    );
}

// --- Derives in imported modules (bug #1) -----------------------------------

#[test]
fn derive_in_an_imported_module_resolves() {
    // `[derive(Json)]` in an imported `pkg::` module synthesizes `to_json`/`from_json`
    // there, visible to the importer — derive expansion is no longer entry-file-only.
    let entry = concat!(
        "import std::json::{ Json, FromJson };\n",
        "import std::result::Result::{ self, Ok, Err };\n",
        "import pkg::contract::User;\n",
        "fun main() {\n",
        "    let user = User { id = 1, name = \"Ada\" };\n",
        "    let back: Result<User, str> = User::from_json(user.to_json());\n",
        "    back is Ok(let u) && u.name == \"Ada\"\n",
        "}\n",
    );
    let contract = "[derive(Json)]\nstruct User {\n    id: i32,\n    name: str,\n}\n";
    let errors = analyze_package(
        &[("main.vl", entry), ("contract.vl", contract)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "a derived type from an imported module should round-trip, got: {errors:#?}"
    );
}

#[test]
fn a149_s3_a_storable_derive_in_an_imported_module_resolves_and_keys_its_map() {
    // A149 S3: `[derive(Storable)]` in an imported module — the shape kolt's
    // `account.vl` and `store.vl` are — expands there with its own imports, and
    // its map field is a keyed node the importer writes and watches by key. The
    // derive's output names `Storable` through `std::reactive::store`, where the
    // module's own `Storable` is the derive macro beside the re-exported trait:
    // before B547 that was "'Storable' is not a trait" when the derive's module
    // is the first to load `std::reactive::store` (the entry imports none of it
    // here, as kolt's does not), and the output named `store_core` to step
    // around it. B547's std side reverted the step: red on a compiler without
    // B547's fix. The entry's import of `Store` comes AFTER the model's, so the
    // model still loads the module first; it is there because `at` is
    // `store.vl`'s extension of `Store` (B688: the calling file must reach it).
    let entry = concat!(
        "import std::io::print;\n",
        "import std::reactive::{ Owner, Signal, Source, run_with_owner };\n",
        "import pkg::model::board;\n",
        "import std::reactive::store::Store;\n",
        "fun main() {\n",
        "    let store = board();\n",
        "    let owner = Owner::new();\n",
        "    run_with_owner(owner, || {\n",
        "        store.cards.at(1).effect_on_change(|card| print(i\"1 is {card.unwrap_or(\"-\")}\"));\n",
        "        store.cards.at(2).effect_on_change(|card| print(i\"2 is {card.unwrap_or(\"-\")}\"));\n",
        "    });\n",
        "    store.cards.insert(2, \"two\");\n",
        "    store.cards.remove(1);\n",
        "    owner.dispose();\n",
        "}\n",
        "main();\n",
    );
    let model = concat!(
        "import std::hash_map::HashMap;\n",
        "import std::reactive::store::{ Storable, Store };\n",
        "\n",
        "export *;\n",
        "\n",
        "[derive(Storable)]\n",
        "struct Board {\n",
        "    title: str,\n",
        "    cards: HashMap<i32, str>,\n",
        "}\n",
        "\n",
        "fun board(): Store<Board> {\n",
        "    mut cards: HashMap<i32, str> = HashMap::new();\n",
        "    cards.insert(1, \"one\");\n",
        "    Store::new(Board { title = \"b\", cards })\n",
        "}\n",
    );
    assert_eq!(
        run_package(&[("main.vl", entry), ("model.vl", model)], "main.vl"),
        "2 is two\n1 is -\n"
    );
}

#[test]
fn derive_in_a_dependency_library_resolves() {
    // The contract-library pattern: a `[derive(Json)]` type in a dependency library's
    // `lib.vl`, used by the app — the derive expands in the dependency too.
    let entry = concat!(
        "import std::json::{ Json, FromJson };\n",
        "import std::result::Result::{ self, Ok, Err };\n",
        "import common::User;\n",
        "fun main() {\n",
        "    let user = User { id = 1, name = \"Ada\" };\n",
        "    let back: Result<User, str> = User::from_json(user.to_json());\n",
        "    back is Ok(let u) && u.name == \"Ada\"\n",
        "}\n",
    );
    let common = Dep {
        import_name: "common",
        files: &[(
            "lib.vl",
            "[derive(Json)]\nstruct User {\n    id: i32,\n    name: str,\n}\n",
        )],
    };
    let errors = analyze_workspace(entry, &[common], Platform::default());
    assert!(
        errors.is_empty(),
        "a derived type from a dependency library should round-trip, got: {errors:#?}"
    );
}

// --- B519: a macro-generated module-level `let` outside the entry ------------
//
// A macro expansion walks under its own child scope (so the expansion's
// imports stay its own) and hoists its definitions into the module scope by
// name. `Program::module_level_bindings` found a module's `let`s by their
// DECLARING scope, which for a generated one is the expansion's — so outside
// the entry file (whose bindings are read off the hoisted names instead) a
// generated module-level `let` was no module-level binding at all: never
// declared, while the generated code that reads it was emitted. A134's
// `[service(Client)]` writes one per handle stub (`__mirrors_<Client>_<m>`), and
// a service declared in an imported module threw `ReferenceError` at its first
// handle-stub call.

/// Every `__mirrors_*` identifier `js` names, and the subset it DECLARES
/// (`const`/`let`/`var` immediately before the name).
fn mirror_tables(
    js: &str,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    let mut used = std::collections::BTreeSet::new();
    let mut declared = std::collections::BTreeSet::new();
    for (start, _) in js.match_indices("__mirrors_") {
        let name: String = js[start..]
            .chars()
            .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
            .collect();
        let before = js[..start].trim_end();
        if ["const", "let", "var"]
            .iter()
            .any(|keyword| before.ends_with(keyword))
        {
            declared.insert(name.clone());
        }
        used.insert(name);
    }
    (used, declared)
}

const B519_STORE: &str = concat!(
    "import std::reactive::{ Signal, SignalCell };\n",
    "\n",
    "export *;\n",
    "\n",
    "[service(MirClient)]\n",
    "struct MirStore {\n",
    "    count: SignalCell<i32>,\n",
    "}\n",
    "\n",
    "impl MirStore {\n",
    "    [rpc]\n",
    "    fun get_count(self): SignalCell<i32> {\n",
    "        self.count\n",
    "    }\n",
    "}\n",
);

const B519_CLIENT_MAIN: &str = concat!(
    "fun main() {\n",
    "    match MirClient::connect(\"/\", json_codec()) {\n",
    "        Ok(let client) => {\n",
    "            let count = client.get_count();\n",
    "            print(count.get());\n",
    "        }\n",
    "        Err(let failure) => print(\"no\"),\n",
    "    }\n",
    "}\n",
);

/// The owner's shape, reduced: a `[service(Client)]` in an IMPORTED module and
/// a client entry calling a handle stub. The browser bundle declares every
/// mirror table it reads. The single-file layout is the control (it was always
/// declared there).
#[test]
fn b519_a_service_in_an_imported_module_declares_every_mirror_table_it_uses() {
    let imported_entry = format!(
        "import std::io::print;\nimport std::json::json_codec;\nimport std::reactive::Source;\nimport pkg::store::MirClient;\n\n{B519_CLIENT_MAIN}"
    );
    let single_file = format!(
        "import std::io::print;\nimport std::json::json_codec;\nimport std::reactive::Source;\n{}\n{B519_CLIENT_MAIN}",
        B519_STORE.replace("export *;\n", "")
    );
    for (layout, files) in [
        (
            "imported",
            vec![
                ("client.vl", imported_entry.as_str()),
                ("store.vl", B519_STORE),
            ],
        ),
        ("single file", vec![("client.vl", single_file.as_str())]),
    ] {
        let js = emit_package(&files, "client.vl", Platform::Browser);
        let (used, declared) = mirror_tables(&js);
        assert!(
            used.contains("__mirrors_MirClient_get_count"),
            "{layout}: the stub must read its table (else this pin is vacuous): {used:?}"
        );
        let dangling: Vec<&String> = used.difference(&declared).collect();
        assert!(
            dangling.is_empty(),
            "{layout}: the bundle reads mirror tables it never declares: {dangling:?}"
        );
    }
}

/// The macro that writes a module-level `let` beside a function reading it —
/// the shape of B519 with no `std::rpc` in it, so the pins below are about
/// generated bindings rather than about one generator.
const B519_TABLE_MACRO: &str = concat!(
    "macro fun tabled(item: Item): Source {\n",
    "    import macro_std::source;\n",
    "    import macro_std::meta::{ Item, Source };\n",
    "\n",
    "    source(\"let __made: List<i32> = [1, 2, 3];\\nfun made_len(): usize {\\n__made.len()\\n}\\n\")\n",
    "}\n",
);

const B519_TABLE_SEED: &str = "[tabled]\nstruct Seed {\n    unused: i32,\n}\n";

/// The general case: any macro's module-level `let` in an imported module is
/// that module's binding, and the program that reads it runs.
#[test]
fn b519_a_macro_generated_let_in_an_imported_module_is_declared_and_runs() {
    let table = format!("export *;\n\n{B519_TABLE_MACRO}\n{B519_TABLE_SEED}");
    let entry = "import std::io::print;\nimport pkg::table::made_len;\n\nfun main() {\n    print(made_len());\n}\n";
    assert_eq!(
        run_package(&[("main.vl", entry), ("table.vl", &table)], "main.vl").trim(),
        "3"
    );
}

/// The same cause inside the entry file: a generated `let` placed into an
/// inline `mod` (B201) belongs to that module's body scope, which the entry's
/// own names never reached.
#[test]
fn b519_a_macro_generated_let_in_an_inline_mod_is_declared_and_runs() {
    let entry = format!(
        "import std::io::print;\n\n{B519_TABLE_MACRO}\nmod inner {{\n    export *;\n\n{B519_TABLE_SEED}}}\n\nfun main() {{\n    print(inner::made_len());\n}}\n"
    );
    assert_eq!(run_package(&[("main.vl", &entry)], "main.vl").trim(), "3");
}

/// And in a dependency library's `lib.vl`, whose generated items walk into the
/// dependency's namespace scope.
#[test]
fn b519_a_macro_generated_let_in_a_dependency_library_is_declared_and_runs() {
    let lib: &'static str =
        Box::leak(format!("export *;\n\n{B519_TABLE_MACRO}\n{B519_TABLE_SEED}").into_boxed_str());
    let files: &'static [(&'static str, &'static str)] = Box::leak(Box::new([("lib.vl", lib)]));
    let common = Dep {
        import_name: "common",
        files,
    };
    let entry = "import std::io::print;\nimport common::made_len;\n\nfun main() {\n    print(made_len());\n}\n";
    let js = with_workspace(
        &[("main.vl", entry)],
        &[common],
        Platform::default(),
        |program, errors| {
            assert!(
                errors.is_empty(),
                "{:?}",
                errors.iter().map(|error| &error.msg).collect::<Vec<_>>()
            );
            vilan_core::transform(
                &program.expect("a program"),
                &vilan_core::BuildOptions::default(),
            )
            .expect("the program emits")
        },
    );
    assert_eq!(run_node(&js).trim(), "3");
}

// --- Diagnostic source attribution (backlog E1) --------------------------------

/// As [`analyze_package_raw`], but returns `(message, source-file name, note's
/// source-file name)` triples — the attribution the LSP publishes by. The note's
/// file is `None` when the note carries no source of its own, which means "the
/// diagnostic's own file".
fn analyze_package_attributed(
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> Vec<(String, String, Option<String>)> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_attr_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, _errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let program = program.expect("analysis should produce a program");
    let attributed = program
        .diagnostics
        .iter()
        .zip(program.diagnostic_sources.iter())
        .map(|(error, source)| {
            let file_of = |source| {
                program
                    .source_path(source)
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "<none>".to_string())
            };
            let note_file = error
                .note
                .as_ref()
                .and_then(|note| note.source)
                .map(file_of);
            (error.msg.clone(), file_of(*source), note_file)
        })
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    attributed
}

/// Like [`analyze_package_attributed`], but keeping each diagnostic's SPAN as
/// `(message, file, start..end)`. A module diagnostic's position is only
/// meaningful together with the file it indexes into, so the two are read
/// together (E100).
fn analyze_package_spanned(
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> Vec<(String, String, std::ops::Range<usize>)> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_span_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, _errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let program = program.expect("analysis should produce a program");
    let spanned = program
        .diagnostics
        .iter()
        .zip(program.diagnostic_sources.iter())
        .map(|(error, source)| {
            let file = program
                .source_path(*source)
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "<none>".to_string());
            (error.msg.clone(), file, error.span.into_range())
        })
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    spanned
}

/// The 1-based line an offset falls on — what a reader sees, and the whole
/// point of a span the loader kept.
fn line_of(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count() + 1
}

// A type error INSIDE an imported module is attributed to that module's file,
// not the entry — the root cause of the LSP's vanishing-diagnostics bug (the
// error was mapped through the entry's line index and disappeared).
#[test]
fn a_type_error_in_an_imported_module_is_attributed_to_that_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import std::io::print;\nimport pkg::broken::answer;\nfun main() { print(answer()); }\n",
            ),
            ("broken.vl", "fun answer(): i32 {\n\t\"not a number\"\n}\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    let mismatch = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("Expected i32"))
        .expect("the return mismatch should be reported");
    assert_eq!(
        mismatch.1, "broken.vl",
        "the error belongs to the module that contains it: {attributed:?}"
    );
}

// An unresolved name inside a module attributes there; an unresolved name in
// the entry attributes to the entry — side by side in one program.
#[test]
fn name_errors_attribute_to_their_own_files() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import pkg::helper::greet;\nfun main() {\n\tgreet();\n\tmissing_in_entry();\n}\n",
            ),
            ("helper.vl", "fun greet() {\n\tmissing_in_helper();\n}\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    let helper_error = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("missing_in_helper"))
        .expect("the helper's name error should be reported");
    assert_eq!(helper_error.1, "helper.vl", "{attributed:?}");
    let entry_error = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("missing_in_entry"))
        .expect("the entry's name error should be reported");
    assert_eq!(entry_error.1, "main.vl", "{attributed:?}");
}

// A module that fails to PARSE attributes its parse diagnostics to its own
// file, so the editor can surface them there.
#[test]
fn module_parse_errors_attribute_to_the_broken_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import pkg::util::util;\nfun main() { let _ = util(); }\n",
            ),
            // An unclosed `(` at end of input (see the B446 note below).
            ("util.vl", "fun util(): i32 { 1 }\nfun broken(\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    let parse_error = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("expected a matching `)`"))
        .expect("the module parse error should be reported");
    assert_eq!(parse_error.1, "util.vl", "{attributed:?}");
}

// --- E100: a module-load parse error carries its own span -------------------
//
// The loader rendered `line N, column M` into the message and pushed an EMPTY
// span, so the same syntax error that anchors at its true position in the ENTRY
// file anchored at 1:1 in an imported one — with the position readable only as
// prose. The measured cost was 798 errors from one bad generator character, all
// at line 1 of an 18k-line generated file and out of source order. The span now
// rides all the way from the parser, and the module's `SourceId` (already
// attributed) is what gives it a file.

#[test]
fn a_module_parse_error_anchors_at_its_true_position() {
    let helper = "fun a(): i32 { 1 }\nfun b(): i32 { 2 }\nfun broken( {\nfun c(): i32 { 3 }\n";
    let spanned = analyze_package_spanned(
        &[
            (
                "main.vl",
                "import pkg::util::a;\nfun main() { let _ = a(); }\n",
            ),
            ("util.vl", helper),
        ],
        "main.vl",
        Platform::default(),
    );
    // B446: the parameter list's located demand, at the `{` it found where a
    // name or its `)` goes (it said "unclosed `(`" at the opener while the
    // binder recorded nothing).
    let (message, file, range) = spanned
        .iter()
        .find(|(message, ..)| message.contains("found '{' expected a name or ')'"))
        .expect("the module parse error should be reported");
    assert_eq!(file, "util.vl", "{spanned:?}");
    assert_ne!(*range, 0..0, "an empty span is the bug: {spanned:?}");
    assert_eq!(
        line_of(helper, range.start),
        3,
        "the error is on line 3 of the module: {message} at {range:?}"
    );
    assert_eq!(
        &helper[range.clone()],
        "{",
        "the span covers the `{{` found in the parameter list: {spanned:?}"
    );
}

#[test]
fn several_parse_errors_in_one_module_keep_distinct_spans() {
    // The 798-error shape in miniature: a generated module holds many, and each
    // needs its own place. They arrive in source order, which is what
    // `normalize_diagnostic_order` sorts by once a span exists to sort on.
    // B318 §2.3 took `#` as the import reach marker, so it LEXES: the second
    // un-lexable byte is a second `@`, which is the one the `css` block still
    // refuses. The pin is about two errors keeping distinct spans, and it is
    // unchanged.
    let helper = "fun a(): i32 { 1 }\nfun b(): i32 { 2 @ }\nfun c(): i32 { 3 }\nfun d(): i32 { 4 @ }\nfun e(): i32 { 5 }\n";
    let spanned = analyze_package_spanned(
        &[
            (
                "main.vl",
                "import pkg::util::a;\nfun main() { let _ = a(); }\n",
            ),
            ("util.vl", helper),
        ],
        "main.vl",
        Platform::default(),
    );
    let parse_errors: Vec<_> = spanned
        .iter()
        .filter(|(message, ..)| message.contains("is not a vilan token"))
        .collect();
    assert_eq!(parse_errors.len(), 2, "{spanned:?}");
    let lines: Vec<usize> = parse_errors
        .iter()
        .map(|(_, _, range)| line_of(helper, range.start))
        .collect();
    assert_eq!(lines, vec![2, 4], "{spanned:?}");
    assert!(
        parse_errors[0].2.start < parse_errors[1].2.start,
        "source order, not hash order: {spanned:?}"
    );
    assert!(
        parse_errors.iter().all(|(_, file, _)| file == "util.vl"),
        "{spanned:?}"
    );
}

#[test]
fn a_module_parse_error_is_the_parsers_own_error_unaltered() {
    // One mechanism, however the error flows out of the loader. The entry file
    // builds its diagnostic straight from the parser — `error.span`, and
    // `parsing::render(error)` as the message — and a loaded module now does
    // exactly the same, so the two are comparable against the same source of
    // truth rather than against each other.
    // B446: the fixture is the mid-edit `fun broken(` at end of input — an
    // unclosed `(` and nothing else. `fun broken( {` used to be one too, until
    // the parameter list's binder recorded what it wanted: it is now the
    // located "found '{' expected a name or ')'" plus the `{` left unclosed.
    let broken = "fun util(): i32 { 1 }\nfun broken(\n";
    let (_tree, parse_errors) = vilan_core::parsing::parse(broken);
    assert_eq!(parse_errors.len(), 1, "the fixture holds one parse error");
    let expected_message = vilan_core::parsing::render(&parse_errors[0]);
    let expected_span = parse_errors[0].span.into_range();

    let spanned = analyze_package_spanned(
        &[
            (
                "main.vl",
                "import pkg::util::util;\nfun main() { let _ = util(); }\n",
            ),
            ("util.vl", broken),
        ],
        "main.vl",
        Platform::default(),
    );
    let module_error = spanned
        .iter()
        .find(|(message, ..)| *message == expected_message)
        .unwrap_or_else(|| panic!("expected {expected_message:?} verbatim; got {spanned:?}"));
    assert_eq!(module_error.1, "util.vl", "{spanned:?}");
    assert_eq!(module_error.2, expected_span, "{spanned:?}");
}

// --- E102: the seen set keys on the REASON as well as the place ---------------
//
// E100's dedup exists because one module reaches the loader through several
// seams and the cache hands each seam the same errors. It keyed `(path, span)`,
// where the code it replaced keyed the full rendered message — so two DISTINCT
// errors at one offset collapsed into one and the second was never reported.
// A stray `"` is exactly that shape: the LEXER refuses the unterminated string
// and the PARSER, over the token stream that survives, refuses the statement
// that has no terminator, both spanning the same one character.

#[test]
fn two_distinct_module_errors_at_one_offset_are_both_reported() {
    let helper = "fun answer(): i32 { 1 }\"\nfun other(): i32 { 2 }\n";
    // The fixture's premise, checked against the parser itself rather than
    // assumed: two errors, distinct reasons, one shared span.
    let (_tree, parse_errors) = vilan_core::parsing::parse(helper);
    assert_eq!(parse_errors.len(), 2, "the fixture holds two parse errors");
    assert_eq!(
        parse_errors[0].span.into_range(),
        parse_errors[1].span.into_range(),
        "the two errors share one span, which is the whole point"
    );
    assert_ne!(
        vilan_core::parsing::render(&parse_errors[0]),
        vilan_core::parsing::render(&parse_errors[1]),
        "and they are distinct errors"
    );

    let spanned = analyze_package_spanned(
        &[
            (
                "main.vl",
                "import pkg::util::answer;\nfun main() { let _ = answer(); }\n",
            ),
            ("util.vl", helper),
        ],
        "main.vl",
        Platform::default(),
    );
    let at_the_offset: Vec<_> = spanned
        .iter()
        .filter(|(_, file, range)| file == "util.vl" && *range == (23..24))
        .collect();
    assert_eq!(
        at_the_offset.len(),
        2,
        "both errors at the offset survive the dedup: {spanned:?}"
    );
    assert!(
        at_the_offset
            .iter()
            .any(|(message, ..)| message.contains("a string cannot span lines")),
        "the lexer's refusal: {spanned:?}"
    );
    assert!(
        at_the_offset
            .iter()
            .any(|(message, ..)| message.contains("expected `;` to end this statement")),
        "the parser's refusal: {spanned:?}"
    );
}

#[test]
fn the_same_module_error_reached_through_two_seams_is_reported_once() {
    // The other half of the same key: widening it must not undo E100's dedup.
    // `util.vl` reaches the loader twice — once directly and once through the
    // re-export in `bridge.vl` — and its errors are still reported once each.
    let helper = "fun answer(): i32 { 1 }\"\nfun other(): i32 { 2 }\n";
    let spanned = analyze_package_spanned(
        &[
            (
                "main.vl",
                "import pkg::util::answer;\nimport pkg::bridge::relay;\n\
                 fun main() { let _ = answer(); let _ = relay(); }\n",
            ),
            ("util.vl", helper),
            (
                "bridge.vl",
                "import pkg::util::other;\nfun relay(): i32 { other() }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let at_the_offset: Vec<_> = spanned
        .iter()
        .filter(|(_, file, range)| file == "util.vl" && *range == (23..24))
        .collect();
    assert_eq!(
        at_the_offset.len(),
        2,
        "two distinct errors, each once — not four: {spanned:?}"
    );
}

// --- E82: the post-fixpoint (`finalize_build`) checks attribute like every
// other check. That pass ran after the per-constraint attribution wrap with
// `current_source_id` parked at the entry, so ALL of its diagnostics claimed
// the entry file while their spans indexed the module that wrote the code —
// the exact harm E1/E16 exist to stop, one pass over. One pin per probed
// shape: the derive refusal (the generated-code form, re-anchored at the
// attribute in the DERIVING file), the plain operator refusal, the non-bool
// condition, the uniterable for-each, and the out-of-range literal.

#[test]
fn a_derive_refusal_in_a_module_is_attributed_to_the_deriving_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import std::io::print;\nimport pkg::page::{ Widget, Opaque };\n\
                 fun main() {\n\tlet w = Widget { item = Opaque { x = 1 } };\n\tprint(w.item.x);\n}\n",
            ),
            (
                "page.vl",
                "[derive(PartialEq)]\nstruct Widget { item: Opaque }\n\nstruct Opaque { x: i32 }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let refusal = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("does not implement the `PartialEq` operator"))
        .expect("the derive refusal should be reported");
    assert!(
        refusal.0.contains("in code generated by this attribute:"),
        "{attributed:?}"
    );
    assert_eq!(refusal.1, "page.vl", "{attributed:?}");
}

#[test]
fn an_operator_refusal_in_a_module_is_attributed_to_that_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import std::io::print;\nimport pkg::helper::check;\nfun main() { print(check()); }\n",
            ),
            (
                "helper.vl",
                "struct Pair { a: i32 }\n\nfun check(): bool {\n\
                 \tlet left = Pair { a = 1 };\n\tlet right = Pair { a = 2 };\n\
                 \tleft == right\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let refusal = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("does not implement the `PartialEq` operator"))
        .expect("the operator refusal should be reported");
    assert_eq!(refusal.1, "helper.vl", "{attributed:?}");
}

#[test]
fn a_condition_error_in_a_module_is_attributed_to_that_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import std::io::print;\nimport pkg::helper::check;\nfun main() { print(check()); }\n",
            ),
            (
                "helper.vl",
                "fun check(): bool {\n\tlet n = 3;\n\tif n {\n\t\tret true;\n\t}\n\tfalse\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let condition = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("but a condition must be `bool`"))
        .expect("the condition error should be reported");
    assert_eq!(condition.1, "helper.vl", "{attributed:?}");
}

#[test]
fn an_uniterable_for_each_in_a_module_is_attributed_to_that_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import pkg::helper::run;\nfun main() { run(); }\n",
            ),
            (
                "helper.vl",
                "import std::io::print;\n\nstruct Cursor { items: List<i32> }\n\n\
                 fun run() {\n\tlet cursor = Cursor { items = [1] };\n\
                 \tfor item in cursor {\n\t\tprint(item);\n\t}\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let uniterable = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("cannot iterate `Cursor`"))
        .expect("the uniterable for-each should be reported");
    assert_eq!(uniterable.1, "helper.vl", "{attributed:?}");
}

#[test]
fn an_out_of_range_literal_in_a_module_is_attributed_to_that_module() {
    let attributed = analyze_package_attributed(
        &[
            (
                "main.vl",
                "import std::io::print;\nimport pkg::helper::level;\nfun main() { print(level()); }\n",
            ),
            (
                "helper.vl",
                "fun level(): i8 {\n\tlet n: i8 = 200;\n\tn\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let out_of_range = attributed
        .iter()
        .find(|(msg, ..)| msg.contains("out of range for `i8`"))
        .expect("the literal range error should be reported");
    assert_eq!(out_of_range.1, "helper.vl", "{attributed:?}");
}

// --- E.10: resolution is scoped by the import root -----------------------------
// A local module may share a std module's name: `pkg::` resolves only the entry
// package's modules and `std::` only std's, so the two never collide. (Before the
// fix, std and entry modules registered into one shared `pkg` namespace — last
// writer won, and the loser's items became unreachable.)

#[test]
fn local_module_sharing_a_std_name_resolves_for_both_roots() {
    // `json` is one of std's always-loaded core modules — the strongest collision:
    // std's `json` registers whether or not the program imports it.
    let entry = "import std::io::print;\nimport std::json::encode_json;\nimport pkg::json::stamp;\n\
                 \nfun main() { print(stamp()); print(encode_json(7)); }\n";
    let errors = analyze_package(
        &[
            ("main.vl", entry),
            ("json.vl", "fun stamp(): str { \"local\" }\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn local_module_sharing_a_layered_std_name_resolves_for_both_roots() {
    // The original E.10 report: a local `ui.vl` alongside `std::web::ui` (which lives
    // in std's browser layer), both imported by the same program.
    let entry = "import std::web::ui::view;\nimport pkg::ui::screen;\n\nfun main() { screen(); }\n";
    let errors = analyze_package(
        &[
            ("main.vl", entry),
            ("ui.vl", "fun screen(): str { \"local\" }\n"),
        ],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn local_module_sharing_a_primitive_hosts_name_keeps_the_captures() {
    // `string.vl` hosts the `str` primitive. A local module of the same name must
    // not displace it in the analyzer's capture map — `"abc".len()` still types.
    let entry = "import std::io::print;\nimport pkg::string::shout;\n\
                 \nfun main() { print(shout()); print(\"abc\".len()); }\n";
    let errors = analyze_package(
        &[
            ("main.vl", entry),
            ("string.vl", "fun shout(): str { \"loud\" }\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn local_io_module_does_not_displace_std_io() {
    // `io.vl` hosts `print`/`panic`; the entry's own `io.vl` must not shadow it.
    let entry = "import std::io::print;\nimport pkg::io::log_line;\n\
                 \nfun main() { print(log_line(\"x\")); }\n";
    let errors = analyze_package(
        &[
            ("main.vl", entry),
            ("io.vl", "fun log_line(message: str): str { message }\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn pkg_root_does_not_alias_std_modules() {
    // The flip side of root-scoped resolution: `pkg::` reaches only the entry
    // package's own modules. A std module with no local counterpart is not
    // addressable through it (it used to be, as an accident of the shared map).
    let entry = "import pkg::time::now;\n\nfun main() { }\n";
    let errors = analyze_package(&[("main.vl", entry)], "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|msg| msg == "cannot find 'time' in the imported path"),
        "expected the root-scoped miss, got: {errors:#?}"
    );
}

#[test]
fn workspace_entry_local_module_sharing_a_std_name_resolves() {
    // The with-dependencies path: the entry is `packages[0]`, std is a later
    // package — the collision must resolve identically, alongside a dep import.
    let entry = "import std::io::print;\nimport std::json::encode_json;\n\
                 import pkg::json::stamp;\nimport common::greeting;\n\
                 \nfun main() { print(stamp()); print(encode_json(7)); print(greeting()); }\n";
    let common = Dep {
        import_name: "common",
        files: &[("lib.vl", "fun greeting(): str { \"hi\" }\n")],
    };
    let errors = analyze_workspace_files(
        &[
            ("main.vl", entry),
            ("json.vl", "fun stamp(): str { \"local\" }\n"),
        ],
        &[common],
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn compiling_a_std_file_directly_resolves_its_pkg_imports() {
    // A std file opened as the entry (`compiling_std`, e.g. from an editor): its
    // `pkg::` imports are std's own siblings and must resolve within the std
    // namespace — the entry source maps to the std package.
    let std_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std/src");
    let entry_path = std_root.join("time.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &std_root,
        &entry_path,
        Some(Platform::default()),
        &Workspace::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean std-self compile, got: {errors:#?}"
    );
}

/// A dependency namespace's display name must be interned, not re-leaked per
/// analysis: the LSP leak harness's fixtures are dependency-free (its
/// `display` term is vacuously zero there), so the plateau is pinned here,
/// where a dependency actually exists (the E23 sweep's coverage gap). The
/// first analysis must also RECORD the leak — if the site stops firing, this
/// pin has gone vacuous and says so.
#[test]
fn dependency_display_names_intern_across_analyses() {
    use vilan_core::leak_tally::{self, LeakSite};

    let entry =
        "import std::io::print;\nimport internpin::greeting;\nfun main() { print(greeting()); }\n";
    let dep = Dep {
        import_name: "internpin",
        files: &[("lib.vl", "fun greeting(): str { \"hi\" }\n")],
    };
    leak_tally::reset();
    let errors = analyze_workspace(entry, &[dep], Platform::default());
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
    assert!(
        leak_tally::bytes(LeakSite::DisplayName) > 0,
        "the first analysis of a dependency workspace recorded no display-name \
         leak — the site moved and this pin is vacuous"
    );
    let dep = Dep {
        import_name: "internpin",
        files: &[("lib.vl", "fun greeting(): str { \"hi\" }\n")],
    };
    leak_tally::reset();
    let errors = analyze_workspace(entry, &[dep], Platform::default());
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
    assert_eq!(
        leak_tally::bytes(LeakSite::DisplayName),
        0,
        "re-analyzing the same dependency workspace re-leaked its namespace \
         display name — the intern is not deduping"
    );
}

/// The SYNTHESIZED-MEMBER path — a backed enum's `value()`/`parse()` and a
/// bare-lowered enum's `Hashable` impl, the members the language gives an enum
/// with no macro anywhere in it — must parse its generated text through the
/// content cache: an unchanged program's re-analysis reuses the tree instead of
/// re-leaking one. Pinned here rather than in the LSP leak harness because it
/// needs a hand-built std spec, and this file already owns those fixtures (the
/// E23 sweep's coverage gap).
///
/// The subject was `[derive(PartialEq)]` with no macro in scope until N79,
/// which deleted the Rust derive generators that path ran on. The MECHANISM is
/// unchanged — the same per-scope bucket, the same `flush_synthesized_members`,
/// the same `parse_cached` — so the pin moves to the one generator still
/// filling that bucket rather than going with the generators.
#[test]
fn synthesized_enum_members_parse_through_the_content_cache() {
    use vilan_core::leak_tally::{self, LeakSite};

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_synthesized_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // A std whose loader-forced modules are empty stubs: a backed enum's
    // `value()`/`parse()` and its `Hashable` impl are synthesized regardless —
    // no macro is consulted for them, which is what makes this path the one
    // that still fills the bucket. (The generated prelude's imports then fail
    // to resolve against the stubs — irrelevant here: the leak this pins
    // happens at the parse, before resolution.)
    let std_src = root.join("std").join("src");
    std::fs::create_dir_all(&std_src).unwrap();
    for module in [
        "boolean", "list", "null", "promise", "compare", "default", "debug", "json", "hash",
    ] {
        std::fs::write(std_src.join(format!("{module}.vl")), "").unwrap();
    }
    let fixture_std = PackageSpec {
        base_root: std_src,
        layers: Vec::new(),
        dependencies: Vec::new(),
        surface: true,
        member: false,
        prelude: Default::default(),
    };
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let entry_path = app_dir.join("main.vl");
    let source = "enum SynthesizedPin { Low = 0, Mid, High }\n";
    std::fs::write(&entry_path, source).unwrap();
    let leaked: &'static str = Box::leak(source.to_string().into_boxed_str());

    let analyze = || {
        let (_program, _errors) = analyze_source(
            leaked,
            &fixture_std,
            &app_dir,
            &entry_path,
            Some(Platform::default()),
            &Workspace::default(),
        );
    };
    leak_tally::reset();
    analyze();
    assert!(
        leak_tally::bytes(LeakSite::MacroParseText) > 0,
        "the fixture never synthesized anything — no generated text was parsed, \
         and this pin is vacuous"
    );
    leak_tally::reset();
    analyze();
    let releaked =
        leak_tally::bytes(LeakSite::MacroParseText) + leak_tally::bytes(LeakSite::MacroParseAst);
    assert_eq!(
        releaked, 0,
        "the synthesized enum members re-leaked {releaked} B on an unchanged \
         re-analysis — `flush_synthesized_members` is not parsing through the \
         content cache"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// M7 (`leak-soak.md` §7): `analyze_source_reclaimable` is `analyze_source`
/// with the entry tree's handle attached — the handle recorded exactly what
/// the `EntryAst` site shows, and reclaiming it once the program is dropped
/// nets the site to zero while the gross record stands. The plain
/// `analyze_source` keeps the leak: nothing is released.
#[test]
fn the_reclaimable_entry_analysis_hands_back_the_tree_it_leaked() {
    use vilan_core::leak_tally::{self, LeakSite};

    let source: &'static str = "import std::io::print;\n\nfun main() {\n\tprint(\"reclaim\");\n}\n";
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let std = std_spec();
            leak_tally::reset();
            let vilan_core::AnalyzedEntry {
                program,
                diagnostics,
                ast,
                owned_modules,
            } = vilan_core::analyze_source_reclaimable(
                source,
                &std,
                Path::new("."),
                Path::new("reclaim_probe.vl"),
                Some(Platform::default()),
                &Workspace::default(),
            );
            assert!(
                diagnostics.is_empty(),
                "expected a clean compile, got: {diagnostics:#?}"
            );
            let program = program.expect("a clean compile yields a program");
            let ast = ast.expect("a parsed entry yields its tree handle");
            assert!(
                owned_modules.is_empty(),
                "`analyze_source_reclaimable` did not opt in to owned overlay \
                 modules, so it must own none"
            );
            let recorded = leak_tally::bytes(LeakSite::EntryAst);
            assert!(
                recorded > 0,
                "no entry tree was recorded — the pin is vacuous"
            );
            assert_eq!(
                ast.bytes(),
                recorded,
                "the handle must carry exactly what the site recorded, so a reclaim nets to zero"
            );
            assert_eq!(ast.site(), LeakSite::EntryAst);
            assert_eq!(
                leak_tally::outstanding(LeakSite::EntryAst),
                recorded as isize
            );
            drop(program);
            // SAFETY: the program — the tree's only borrower — was dropped on
            // the line above; this thread holds no other reference into it.
            unsafe { ast.reclaim() };
            assert_eq!(leak_tally::released(LeakSite::EntryAst), recorded);
            assert_eq!(leak_tally::outstanding(LeakSite::EntryAst), 0);
            assert_eq!(
                leak_tally::bytes(LeakSite::EntryAst),
                recorded,
                "the gross record stands"
            );

            // The wrapper keeps the leak.
            leak_tally::reset();
            let (_program, _errors) = analyze_source(
                source,
                &std,
                Path::new("."),
                Path::new("reclaim_probe.vl"),
                Some(Platform::default()),
                &Workspace::default(),
            );
            assert!(leak_tally::bytes(LeakSite::EntryAst) > 0);
            assert_eq!(
                leak_tally::released(LeakSite::EntryAst),
                0,
                "`analyze_source` must leave its tree leaked — the macro world's nested compile \
                 and every other caller rely on that"
            );
        })
        .expect("spawn worker")
        .join()
        .expect("worker panicked");
}

/// A macro world's blanked entry is analysed through the same pipeline, and its
/// tree used to land at `EntryAst` beside the real entry's. It records at
/// `MacroWorldAst` now (bounded by `WORLDS`, like the world's text and program),
/// so `EntryAst` is exactly the top-level entry's tree: a macro-defining entry
/// records the SAME `EntryAst` bytes cold (world compiled) and warm (world
/// cached), and the world's tree shows up once, at its own site.
#[test]
fn a_macro_worlds_tree_records_at_its_own_site_not_the_entrys() {
    use vilan_core::leak_tally::{self, LeakSite};

    let source: &'static str = "import std::io::print;\n\n\
        macro fun twice(arguments: Arguments): Source {\n\
        \timport macro_std::source;\n\
        \timport macro_std::meta::{ Arguments, Source };\n\
        \tsource(\"2\")\n\
        }\n\n\
        fun main() {\n\tlet value = macro twice(1);\n\tprint(value);\n}\n";
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let std = std_spec();
            let analyze = || {
                leak_tally::reset();
                let (program, errors) = analyze_source(
                    source,
                    &std,
                    Path::new("."),
                    Path::new("world_site_probe.vl"),
                    Some(Platform::default()),
                    &Workspace::default(),
                );
                assert!(
                    errors.is_empty(),
                    "expected a clean compile, got: {errors:#?}"
                );
                assert!(program.is_some());
                (
                    leak_tally::bytes(LeakSite::EntryAst),
                    leak_tally::bytes(LeakSite::MacroWorldAst),
                )
            };
            let (cold_entry, cold_world) = analyze();
            let (warm_entry, warm_world) = analyze();
            assert!(
                cold_entry > 0,
                "no entry tree recorded — the pin is vacuous"
            );
            assert!(
                cold_world > 0,
                "the cold analysis compiled no macro world (or its tree recorded elsewhere) — \
                 the pin is vacuous"
            );
            assert_eq!(
                warm_world, 0,
                "the world was recompiled on a warm, unchanged analysis — `WORLDS` missed"
            );
            assert_eq!(
                cold_entry, warm_entry,
                "`EntryAst` must be the entry's own tree alone: the cold analysis recorded \
                 {cold_entry} B and the warm one {warm_entry} B, so the world's tree is \
                 leaking into the entry's site"
            );
        })
        .expect("spawn worker")
        .join()
        .expect("worker panicked");
}

/// M9 (`leak-soak.md` §7.9.4) with M23's claim: the opted-in entry point
/// (`analyze_source_owning_overlay_modules`) parses an overlay-served module
/// into ANALYSIS-OWNED allocations — no growth at either process-global cache
/// site — and the base world built over them CLAIMS them, so a second
/// analysis of the same content is served that world and parses nothing.
/// Every claim released, the balance nets to zero. The non-opted entry points
/// keep today's behavior byte for byte: the same overlaid load goes through
/// `parse_clean_cached` exactly as before (§7.9.4c — the CLI, the wasm front
/// end, and every transient reader must not switch), and they are never
/// served a CLAIMED world, having nowhere to keep its claims.
#[test]
fn an_opted_in_analysis_owns_overlay_served_modules_and_reclaims_them() {
    use vilan_core::leak_tally::{self, LeakSite};

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_m9_core_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry_path = dir.join("main.vl");
    let helper_path = dir.join("helper.vl");
    std::fs::write(
        &entry_path,
        "import pkg::helper::value;\n\nfun main() {\n\tlet doubled = value() * 2;\n}\n",
    )
    .unwrap();
    std::fs::write(&helper_path, "export fun value(): i32 {\n\t1\n}\n").unwrap();
    let overlaid = "export fun value(): i32 {\n\t22222\n}\n".to_string();
    let overlaid_bytes = overlaid.len();
    vilan_core::analyzer::set_document_overlay(&helper_path, Some(overlaid));

    let source: &'static str = Box::leak(
        std::fs::read_to_string(&entry_path)
            .unwrap()
            .into_boxed_str(),
    );
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let std = std_spec();
            let analyze_owning = || {
                vilan_core::analyze_source_owning_overlay_modules(
                    source,
                    &std,
                    &dir,
                    &entry_path,
                    Some(Platform::default()),
                    &Workspace::default(),
                )
            };
            // Warmup: fill the process-global caches with std's parses (and
            // the disk helper), so the measured window below reads only what
            // the OVERLAY loads do. Its base world is cleared before the
            // window opens (M23 stores one now), so `first` below is a MISS
            // and really does parse the overlay.
            let _ = analyze_owning();
            vilan_core::analyzer::base_cache_clear();
            leak_tally::reset();
            let first = analyze_owning();
            assert!(
                first.diagnostics.is_empty(),
                "expected a clean compile, got: {:#?}",
                first.diagnostics
            );
            assert!(first.program.is_some());
            assert_eq!(
                first.owned_modules.len(),
                1,
                "the analysis owns exactly the one overlay-served module it loaded"
            );
            assert_eq!(
                leak_tally::bytes(LeakSite::ParseCleanCacheText),
                0,
                "the overlaid content must not reach the process-global clean cache"
            );
            assert_eq!(leak_tally::bytes(LeakSite::ModuleErrorText), 0);
            assert_eq!(
                leak_tally::bytes(LeakSite::OwnedModuleText),
                overlaid_bytes,
                "the owned copy records the overlaid text to the byte"
            );

            // M23: the world the first analysis built was STORED and claims
            // that copy, so a second opted-in analysis of the same content
            // hits it — it holds a claim on the same allocation and parses
            // nothing. (Before M23 the store was refused and this analysis
            // paid the whole pre-entry world again.)
            let second = analyze_owning();
            assert_eq!(
                second.owned_modules.len(),
                1,
                "the hitting analysis must hold its own claim on the copy the \
                 stored world served it"
            );
            assert_eq!(
                leak_tally::bytes(LeakSite::OwnedModuleText),
                overlaid_bytes,
                "M23: the second analysis is served the stored world's copy \
                 and parses nothing — a claim, not a second copy"
            );
            let (claims, claim_bytes) = vilan_core::analyzer::base_cache_overlay_claims();
            assert_eq!(
                (claims, claim_bytes),
                (1, overlaid_bytes),
                "the stored world holds exactly one claim, on the overlaid \
                 module's text"
            );

            // Reclaim in the owner's order: program first, then the handles.
            for analyzed in [first, second] {
                drop(analyzed.program);
                if let Some(ast) = analyzed.ast {
                    // SAFETY: the program — the tree's only borrower — was
                    // dropped on the line above.
                    unsafe { ast.reclaim() };
                }
                // SAFETY: as above. Only this analysis's claims are given
                // back; the stored world's keeps the allocation alive.
                unsafe { analyzed.owned_modules.reclaim() };
            }
            assert_eq!(
                leak_tally::outstanding(LeakSite::OwnedModuleText),
                overlaid_bytes as isize,
                "the stored world's claim is the one still outstanding — M23's \
                 retention, and what M24's budget bounds"
            );
            vilan_core::analyzer::base_cache_clear();
            assert_eq!(leak_tally::outstanding(LeakSite::OwnedModuleText), 0);
            assert_eq!(leak_tally::outstanding(LeakSite::OwnedModuleAst), 0);
            assert_eq!(leak_tally::outstanding(LeakSite::OwnedModuleErrors), 0);
            assert_eq!(
                leak_tally::bytes(LeakSite::OwnedModuleText),
                overlaid_bytes,
                "the gross record stands after the reclaim"
            );

            // The NON-opted path, same overlay: the process-global cache is
            // used exactly as before — the §7.5 leak is the recorded,
            // deliberate behavior for every caller that does not opt in.
            // (M23: it is also never served a CLAIMED base world, having no
            // scope to keep the claims in — so it really does load.)
            leak_tally::reset();
            let (program, errors) = analyze_source(
                source,
                &std,
                &dir,
                &entry_path,
                Some(Platform::default()),
                &Workspace::default(),
            );
            assert!(errors.is_empty(), "expected a clean compile: {errors:#?}");
            assert!(program.is_some());
            assert_eq!(
                leak_tally::bytes(LeakSite::OwnedModuleText),
                0,
                "a non-opted analysis must own nothing"
            );
            assert_eq!(
                leak_tally::bytes(LeakSite::ParseCleanCacheText),
                overlaid_bytes,
                "a non-opted analysis must keep serving the overlay through \
                 `parse_clean_cached`, byte for byte as today"
            );

            vilan_core::analyzer::set_document_overlay(&helper_path, None);
            let _ = std::fs::remove_dir_all(&dir);
        })
        .expect("spawn worker")
        .join()
        .expect("worker panicked");
}

/// M9 through a DEPENDENCY package (`leak-soak.md` §7.9.4): the multi-package
/// workspace is exactly where an overlay-served module reaches a stored base
/// world, so the mechanism must hold there too — the dependency's overlaid
/// module (loaded through its surface's `pkg::` self-reference) is
/// analysis-owned, exactly one copy, reclaimed to zero once the program
/// drops. (The per-scope path memo itself is pinned at the loader,
/// `analyzer::path_tests::an_active_scope_serves_a_repeat_load_from_its_memo`
/// — no analysis seam loads one module twice today.)
#[test]
fn a_dependency_packages_overlaid_module_is_owned_and_reclaimed() {
    use vilan_core::leak_tally::{self, LeakSite};

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_m9_memo_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("main.vl"),
        "import common::greeting;\n\nfun main() {\n\tlet _x = greeting();\n}\n",
    )
    .unwrap();
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("main.vl"),
        "import common::greeting;\n\nfun main() { let _ = greeting(); }\n",
    )
    .unwrap();
    let dep_root = root.join("common");
    std::fs::create_dir_all(&dep_root).unwrap();
    std::fs::write(
        dep_root.join("lib.vl"),
        "import pkg::helper::dep_value;\nfun greeting(): i32 { dep_value() }\n",
    )
    .unwrap();
    let dep_helper = dep_root.join("helper.vl");
    std::fs::write(&dep_helper, "fun dep_value(): i32 { 1 }\n").unwrap();
    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: dep_root,
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("common".to_string(), 0)],
        macro_limits: MacroLimits::default(),
        entry_prelude: Default::default(),
        ..Workspace::default()
    };
    let overlaid = "fun dep_value(): i32 { 424242 }\n".to_string();
    let overlaid_bytes = overlaid.len();
    vilan_core::analyzer::set_document_overlay(&dep_helper, Some(overlaid));
    let entry_path = app_dir.join("main.vl");
    let source: &'static str = Box::leak(
        std::fs::read_to_string(&entry_path)
            .unwrap()
            .into_boxed_str(),
    );
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let std = std_spec();
            let analyze_owning = || {
                vilan_core::analyze_source_owning_overlay_modules(
                    source,
                    &std,
                    &app_dir,
                    &entry_path,
                    Some(Platform::default()),
                    &workspace,
                )
            };
            let _warmup = analyze_owning();
            // M23: the warmup's base world is stored and claims its copy, so
            // clear it — the measured analysis below must MISS and really
            // parse the overlay for the byte assertion to mean anything.
            vilan_core::analyzer::base_cache_clear();
            leak_tally::reset();
            let analyzed = analyze_owning();
            assert!(
                analyzed.diagnostics.is_empty(),
                "expected a clean compile, got: {:#?}",
                analyzed.diagnostics
            );
            assert_eq!(
                analyzed.owned_modules.len(),
                1,
                "the dependency's overlaid module must be parsed and owned once"
            );
            assert_eq!(
                leak_tally::bytes(LeakSite::OwnedModuleText),
                overlaid_bytes,
                "the owned copy records the overlaid text to the byte"
            );
            drop(analyzed.program);
            if let Some(ast) = analyzed.ast {
                // SAFETY: the program was dropped on the line above.
                unsafe { ast.reclaim() };
            }
            // SAFETY: as above. This releases only this analysis's claim.
            unsafe { analyzed.owned_modules.reclaim() };
            assert_eq!(
                leak_tally::outstanding(LeakSite::OwnedModuleText),
                overlaid_bytes as isize,
                "M23: the base world stored for this analysis claims the copy, \
                 so the analysis's own release does not free it"
            );
            vilan_core::analyzer::base_cache_clear();
            assert_eq!(leak_tally::outstanding(LeakSite::OwnedModuleText), 0);

            vilan_core::analyzer::set_document_overlay(&dep_helper, None);
            let _ = std::fs::remove_dir_all(&root);
        })
        .expect("spawn worker")
        .join()
        .expect("worker panicked");
}

// --- B112: a post-`build()` check attributes to its span's own file ------------
//
// The checks that run after `build()` push into one diagnostics vector with no
// file walk to inherit an attribution mark from, so every one of them defaulted
// to `current_source_id` — which `analyze` leaves at the entry. A written
// `List<Guard>` inside an IMPORTED module therefore claimed the entry file, and
// the editor drew the label over whatever the entry happened to hold at the
// module's offsets (the harm E16/E1 exist to stop).
//
// A single-file program cannot see any of this: every user diagnostic in one is
// `SourceId(0)`, so a check attributing to the wrong file is indistinguishable
// from one attributing to the right file. That is why these live here rather
// than beside the single-source pins in the `inference` suite — the same reason B74's
// cross-module duplicate does.

/// The `resource Guard` preamble the resource-rule cases share, since a `Guard`
/// declaration is most of each of them.
const GUARD_PREAMBLE: &str = "import std::io::print;\nimport std::drop::Drop;\n\
    [resource] struct Guard { label: str }\n\
    impl Guard with Drop { fun drop(&mut self) { print(self.label); } }\n";

fn guarded(body: &str) -> String {
    format!("{GUARD_PREAMBLE}{body}")
}

/// The one diagnostic containing `message`, and the file it was attributed to.
#[track_caller]
fn attributed_to(files: &[(&str, &str)], message: &str) -> (String, Option<String>) {
    let attributed = analyze_package_attributed(files, "main.vl", Platform::default());
    let found = attributed
        .iter()
        .find(|(text, ..)| text.contains(message))
        .unwrap_or_else(|| panic!("no diagnostic contains {message:?}; got {attributed:#?}"));
    (found.1.clone(), found.2.clone())
}

// The filed shape: a WRITTEN `List<Guard>` inside an imported user module. R10's
// tier 1 collects the application at `walk_type_node` and reports it long after
// the walk, so the file has to ride along with the span.
#[test]
fn b112_a_written_container_resource_in_a_module_attributes_to_that_module() {
    let (file, _) = attributed_to(
        &[
            (
                "main.vl",
                "import pkg::store::keep;\nfun main() { keep(); }\n",
            ),
            (
                "store.vl",
                &guarded("fun keep() {\n\tmut arr: List<Guard> = [];\n}\n"),
            ),
        ],
        "`List` cannot hold the resource `Guard`",
    );
    assert_eq!(
        file, "store.vl",
        "R10 must report in the file that wrote it"
    );
}

// Every post-`build()` family, one row each: the violation is written in the
// MODULE, and the diagnostic must name the module. Plant-proven as a table —
// making `attribute_diagnostics_to_anchor` a no-op turns every row red, so no
// row is passing on the entry's account.
#[test]
fn b112_every_post_build_check_attributes_to_the_module_it_fired_in() {
    let call_go = "import pkg::m::go;\nfun main() { go(); }\n";
    // (the check family, the module's source, the entry's source, the message)
    let cases: Vec<(&str, String, &str, &str)> = vec![
        (
            "R10, written application",
            guarded("fun go() {\n\tmut arr: List<Guard> = [];\n}\n"),
            call_go,
            "`List` cannot hold the resource `Guard`",
        ),
        (
            "R10, inferred type",
            guarded("fun go() {\n\tmut arr = [Guard { label = \"one\" }];\n}\n"),
            call_go,
            "`List` cannot hold the resource `Guard`",
        ),
        (
            "R10, native-method receiver",
            guarded("fun go() {\n\tlet n = [Guard { label = \"one\" }].len();\n}\n"),
            call_go,
            "`List` cannot hold the resource `Guard`",
        ),
        (
            "R1, use after move",
            guarded(
                "fun sink(own g: Guard) {}\nfun go() {\n\tlet g = Guard { label = \"one\" };\n\
                 \tsink(g);\n\tsink(g);\n}\n",
            ),
            call_go,
            "after it was moved",
        ),
        (
            "R12, resource into `any`",
            guarded(
                "fun show(v: any) {}\nfun go() {\n\tlet g = Guard { label = \"one\" };\n\
                 \tshow(g);\n}\n",
            ),
            call_go,
            "cannot be used where `any` is expected",
        ),
        (
            "the `mut` resource parameter reject",
            guarded("fun take(mut g: Guard) {}\nfun go() {}\n"),
            call_go,
            "a resource never copies",
        ),
        (
            "`Drop` on a non-resource",
            "import std::io::print;\nimport std::drop::Drop;\nstruct Plain { n: i32 }\n\
             impl Plain with Drop { fun drop(&mut self) { print(\"x\"); } }\nfun go() {}\n"
                .to_string(),
            call_go,
            "implements `Drop` but is not a resource",
        ),
        (
            "view escape",
            "fun go(): List<&i32> {\n\tlet v = 1;\n\t[&v]\n}\n".to_string(),
            call_go,
            "a view cannot escape its scope",
        ),
        (
            "readonly mutation",
            "fun go() {\n\tlet n = 1;\n\tn = 2;\n}\n".to_string(),
            call_go,
            "cannot mutate immutable 'n'",
        ),
        (
            "the async view-parameter rule",
            "async fun tick() { let _beat = 1; }\n\
             async fun go(value: &mut i32) {\n\tawait tick();\n\tvalue += 1;\n}\n"
                .to_string(),
            "import pkg::m::go;\nfun main() {\n\tmut a = 5;\n\tgo(&mut a);\n}\n",
            "an async function cannot take '&mut' parameters",
        ),
        (
            "the Wire boundary",
            "[derive(Wire)]\nstruct Holder {\n\tcallback: |i53| i53,\n}\n".to_string(),
            "import pkg::m::Holder;\nfun main() { }\n",
            "of `[derive(Wire)]` type `Holder` is `|i53| i53`, which is not Wire",
        ),
        (
            "the Hashable boundary",
            "import std::hash::Hashable;\n[derive(Hashable)]\n\
             struct Handler { name: str, callback: || void }\n"
                .to_string(),
            "import pkg::m::Handler;\nfun main() { }\n",
            "which is not `Hashable`",
        ),
        (
            "the `[rpc]` signature rule",
            "struct Password { hash: str }\nstruct Service {}\n\
             impl Service {\n\t[rpc] fun store(self, secret: Password) {}\n}\n"
                .to_string(),
            "import pkg::m::Service;\nfun main() { }\n",
            "parameter `secret` of `[rpc]` method `store` is `Password`, which is not Wire",
        ),
        (
            "the `[expose]` rule",
            "import std::reactive::{ Signal, SignalCell };\nstruct Password { hash: str }\n\
             struct Session {\n\t[expose] secret: SignalCell<Password>,\n}\n"
                .to_string(),
            "import pkg::m::Session;\nfun main() { }\n",
            "is `[expose]`d, but its element `Password` is not Wire",
        ),
        (
            "the tuple-spread rule",
            "import std::io::print;\nfun forward(items: (i32, i32)): i32 { items.0 }\n\
             fun go() {\n\tlet pair = (1, 2);\n\tprint(forward(..pair));\n}\n"
                .to_string(),
            call_go,
            "`..` splices a tuple's elements into a tuple construction",
        ),
        // The `external` backed-return row retired at the merge: backed-enums
        // §9's ratified lift DELETED that refusal (the trap arm covers the
        // boundary now), so its program compiles by design and there is no
        // diagnostic left to attribute.
    ];
    // Every row is checked before anything is asserted, so a plant that breaks
    // attribution reports which families it broke rather than only the first.
    let mut wrong: Vec<String> = Vec::new();
    for (family, module, entry, message) in cases {
        let (file, _) = attributed_to(&[("main.vl", entry), ("m.vl", &module)], message);
        if file != "m.vl" {
            wrong.push(format!("{family}: attributed to {file}, want m.vl"));
        }
    }
    assert!(
        wrong.is_empty(),
        "a module's violation must name the module:\n{}",
        wrong.join("\n")
    );
}

// The other half of the claim: the ENTRY's own post-`build()` violations are
// unchanged. Both files break the same rule in one program, and each diagnostic
// goes home — a fix that simply moved everything off the entry would fail here.
#[test]
fn b112_the_entrys_own_violations_still_attribute_to_the_entry() {
    let attributed = analyze_package_attributed(
        &[
            // `Guard` is declared in a third module both files import. It used
            // to live in the entry, with `store.vl` reaching it through
            // `pkg::main::Guard` — which only ever resolved because the loader
            // then loaded the entry AS a module and quietly dropped the entry
            // walk with it (B226). Nothing here turns on WHERE the resource is
            // declared; the claim is that each file's own violation goes home.
            ("guard.vl", &guarded("")),
            (
                "main.vl",
                "import pkg::guard::Guard;\nimport pkg::store::keep;\n\
                 fun main() {\n\tkeep();\n\tmut mine: List<Guard> = [];\n}\n",
            ),
            (
                "store.vl",
                "import pkg::guard::Guard;\nfun keep() {\n\tmut theirs: List<Guard> = [];\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    let files: Vec<&str> = attributed
        .iter()
        .filter(|(message, ..)| message.contains("cannot hold the resource `Guard`"))
        .map(|(_, file, _)| file.as_str())
        .collect();
    assert!(
        files.contains(&"main.vl") && files.contains(&"store.vl"),
        "each spelling reports in its own file: {attributed:#?}"
    );
}

// A cross-file NOTE pair, with neither end in the entry: the conformance
// mismatch is written in `impls.vl` and the trait it violates is declared in
// `traits.vl`. The note's `source` means "the diagnostic's own file" when it is
// `None`, so it had to stop being compared against `current_source_id` — that
// was the same thing as the diagnostic's file only while every post-`build()`
// diagnostic claimed the entry.
#[test]
fn b112_a_cross_file_note_names_the_file_it_points_into() {
    let (file, note_file) = attributed_to(
        &[
            (
                "main.vl",
                "import pkg::impls::Cat;\nfun main() { let c = Cat { n = 1 }; }\n",
            ),
            ("traits.vl", "trait Greet { fun greet(self): str; }\n"),
            (
                "impls.vl",
                "import pkg::traits::Greet;\nstruct Cat { n: i32 }\n\
                 impl Cat with Greet { fun greet(self): i32 { 1 } }\n",
            ),
        ],
        "match the declared return type",
    );
    assert_eq!(file, "impls.vl", "the impl's mistake is the impl's file");
    assert_eq!(
        note_file.as_deref(),
        Some("traits.vl"),
        "and the note names the file the trait is declared in"
    );
}

// The same pair for R11, whose primary is the INSTANTIATION and whose note is in
// the generic BODY: two different modules, and neither is the entry.
#[test]
fn b112_an_r11_violation_splits_across_the_caller_and_the_generic() {
    let (file, note_file) = attributed_to(
        &[
            (
                "main.vl",
                "import pkg::caller::run;\nfun main() { run(); }\n",
            ),
            (
                "generic.vl",
                "import std::io::print;\nfun twice<T>(own value: T) {\n\tlet a = value;\n\
                 \tlet b = value;\n\tprint(\"x\");\n}\n",
            ),
            (
                "caller.vl",
                &guarded(
                    "import pkg::generic::twice;\nfun run() {\n\
                     \ttwice(Guard { label = \"one\" });\n}\n",
                ),
            ),
        ],
        "is not move-clean when instantiated with a resource",
    );
    assert_eq!(file, "caller.vl", "the instantiation is the caller's");
    assert_eq!(
        note_file.as_deref(),
        Some("generic.vl"),
        "and the note points into the generic body's own file"
    );
}

// --- The import-path enumeration primitives (E57) ---------------------------
//
// Import-path completion has to answer about modules the program has NOT
// loaded, so it reads the package tree directly: `modules_in_root` lists what an
// origin holds, `module_source_file` resolves one name through the loader's own
// root order, and `module_importables` reads a module's importable names through
// the loader's own content-keyed parse cache. These pin that trio against the
// REAL std tree — the same source of truth the loader resolves from — rather
// than a fixture, because a hardcoded module list is exactly the failure mode.

/// The std module names an import may reach for `platform`, deduped in the
/// loader's own root order (an earlier root shadows a later one).
fn std_module_names(platform: Platform) -> Vec<String> {
    let spec = std_spec();
    let mut names: Vec<String> = Vec::new();
    for root in spec.search_roots(platform) {
        for (name, _path) in vilan_core::analyzer::modules_in_root(root) {
            if name != "lib" && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// A module that exists only in the document overlay lists under its root
/// (K9, `playground-completion.md` §6): the playground has no filesystem, so
/// `import std::|` can only enumerate std this way, and in the editor an
/// unsaved new sibling completes as `import pkg::<name>` before it is saved.
/// Both module forms list, `lib.vl` lists as `lib` like the disk listing
/// does, a nested file is not a module, and a name also on disk is not
/// listed twice.
#[test]
fn an_overlay_module_lists_under_its_root() {
    let root = PathBuf::from(format!("/vilan_overlay_listing_{}", std::process::id()));
    let flat = root.join("flat.vl");
    let nested = root.join("nested").join("lib.vl");
    let surface = root.join("lib.vl");
    let deep = root.join("nested").join("deeper").join("deep.vl");
    let elsewhere =
        PathBuf::from(format!("/vilan_overlay_elsewhere_{}", std::process::id())).join("other.vl");
    for path in [&flat, &nested, &surface, &deep, &elsewhere] {
        vilan_core::analyzer::set_document_overlay(path, Some("fun f() {}\n".to_string()));
    }
    let listed = vilan_core::analyzer::modules_in_root(&root);
    for path in [&flat, &nested, &surface, &deep, &elsewhere] {
        vilan_core::analyzer::set_document_overlay(path, None);
    }
    let names: Vec<&str> = listed.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["flat", "lib", "nested"],
        "the overlay's modules under the root, sorted: {listed:?}"
    );
    let nested_path = &listed
        .iter()
        .find(|(name, _)| name == "nested")
        .expect("nested is listed")
        .1;
    assert!(
        nested_path.ends_with("nested/lib.vl"),
        "a directory module lists its lib.vl: {nested_path:?}"
    );
}

#[test]
fn the_std_listing_comes_from_the_std_tree() {
    let names = std_module_names(Platform::default());
    for expected in ["json", "math", "option", "list", "string"] {
        assert!(
            names.contains(&expected.to_string()),
            "`std::{expected}` is a std module: {names:?}"
        );
    }
    // F28: a module that declares its platform (`src/fs.vl`, `@process`)
    // lists like any other.
    assert!(
        names.contains(&"fs".to_string()),
        "a platform-declared module lists under its own name: {names:?}"
    );
    assert!(
        !names.contains(&"lib".to_string()),
        "the package surface `lib.vl` is not a module: {names:?}"
    );
}

#[test]
fn module_source_file_resolves_through_the_loaders_root_order() {
    let spec = std_spec();
    let platform = Platform::default();
    let roots = spec.search_roots(platform);
    let json = vilan_core::analyzer::module_source_file(&roots, "json")
        .expect("`std::json` resolves to a file");
    assert!(json.ends_with("json.vl"), "resolved {json:?}");
    assert_eq!(
        vilan_core::analyzer::module_source_file(&roots, "no_such_std_module"),
        None,
        "a name that is not a module resolves to nothing"
    );
}

#[test]
fn module_importables_reads_a_modules_declarations_on_demand() {
    let spec = std_spec();
    let roots = spec.search_roots(Platform::default());
    let path = vilan_core::analyzer::module_source_file(&roots, "json").expect("std::json");
    let importables = vilan_core::analyzer::module_importables(&path);
    let named = |name: &str| importables.iter().find(|item| item.name == name).cloned();
    let names: Vec<&str> = importables.iter().map(|item| item.name).collect();

    let json = named("Json").unwrap_or_else(|| panic!("`Json` is declared in json.vl: {names:?}"));
    assert_eq!(json.kind, vilan_core::analyzer::ImportableKind::Trait);
    // An `external struct` / `external fun` is importable like any other
    // declaration — `import std::json::JsonValue` is the common case.
    assert_eq!(
        named("JsonValue").map(|item| item.kind),
        Some(vilan_core::analyzer::ImportableKind::Struct),
        "an external struct is importable: {names:?}"
    );
    // An enum carries its variants, so a further segment
    // (`std::json::JsonKind::Number`) has something to complete against.
    let kind = named("JsonKind").expect("`JsonKind` is an enum in json.vl");
    assert_eq!(kind.kind, vilan_core::analyzer::ImportableKind::Enum);
    assert!(
        kind.variants.contains(&"Number") && kind.variants.contains(&"Object"),
        "JsonKind's variants: {:?}",
        kind.variants
    );
    // json.vl's own implementation imports are NOT published through it.
    assert!(
        named("Shared").is_none(),
        "a module's own `import` is not importable through it: {names:?}"
    );
}

#[test]
fn module_importables_publishes_a_modules_reexports() {
    // `std/src/prelude.vl` declares nothing at all — it is entirely
    // `export import`, and those leaves are exactly the names the base prelude
    // makes ambient. This is also the query `seed_preludes` rests on: the
    // ambient set is a module's IMPORTABLES, read syntactically.
    //
    // It used to read `lib.vl`, whose re-exports were the `std::print` /
    // `std::panic` short-name ALIASES. The alias sweep (prelude.md §10.2)
    // deleted those, and `lib.vl` now publishes nothing — pinned below.
    let spec = std_spec();
    let importables = vilan_core::analyzer::module_importables(&spec.base_root.join("prelude.vl"));
    let names: Vec<&str> = importables.iter().map(|item| item.name).collect();
    for expected in ["print", "Option", "Some", "None", "Result", "Ok", "Err"] {
        assert!(
            names.contains(&expected),
            "the base prelude's surface is missing `{expected}`: {names:?}"
        );
    }
    assert!(
        importables
            .iter()
            .all(|item| item.kind == vilan_core::analyzer::ImportableKind::Reexport),
        "every one of them is a re-export: {names:?}"
    );
}

#[test]
fn stds_package_root_publishes_nothing_after_the_alias_sweep() {
    // Thirteen aliases lived in `std/src/lib.vl` to let a caller write
    // `std::print` instead of `std::io::print`. The prelude serves that, so
    // they are gone — and `prelude = "std"` is refused by the manifest partly
    // because accepting it would now mean a silently EMPTY prelude.
    let spec = std_spec();
    let importables = vilan_core::analyzer::module_importables(&spec.base_root.join("lib.vl"));
    assert!(
        importables.is_empty(),
        "std's root must publish nothing: {:?}",
        importables.iter().map(|item| item.name).collect::<Vec<_>>()
    );
}

#[test]
fn the_web_preludes_surface_is_its_members_and_its_ambient_modules() {
    // §5.2/§5.3: three members and two MODULES, published by the one
    // mechanism — `export import pkg::web::style;` publishes the module `style`
    // exactly as `export import pkg::reactive::Signal;` publishes a member.
    let spec = std_spec();
    let importables =
        vilan_core::analyzer::module_importables(&spec.base_root.join("web").join("prelude.vl"));
    let names: Vec<&str> = importables.iter().map(|item| item.name).collect();
    for expected in [
        "print",
        "Option",
        "Some",
        "None",
        "Result",
        "Ok",
        "Err",
        "Signal",
        "view",
        "View",
        "style",
        "ui",
        // B535 (ruled): the base set's `Iterator`, and the collection pipes'
        // sealers, so a `memo` at the end of a collection pipe needs no import.
        "Iterator",
        "CollPipe",
        "SetPipe",
        // A99's slot values, bare, and A119's `when_some` with them: the
        // owner's spelling in a hole is `{when_some(selected, ..)}`, so a
        // conditional form left behind `ui::` would put back the import this
        // set exists to delete.
        "when",
        "when_some",
        "swap",
        "each",
        "each_values",
        "each_by",
    ] {
        assert!(
            names.contains(&expected),
            "the web prelude's surface is missing `{expected}`: {names:?}"
        );
    }
}

#[test]
fn module_importables_of_an_unreadable_file_is_empty() {
    // A module that fails to load answers EMPTY. An editor query degrades; it
    // never fails, and it never panics.
    assert!(
        vilan_core::analyzer::module_importables(&PathBuf::from("/no/such/module.vl")).is_empty()
    );
}

// --- The prelude (prelude.md §5, §7, §9) ---------------------------------
//
// The prelude is a RESOLUTION SCOPE, never synthesized file-head imports
// (§9.2). That distinction is the whole risk of the feature and it is what
// these pins exist to hold: in this compiler an explicit import BEATS a
// same-file declaration, so a prelude spliced in as imports would silently
// replace a file's own `fun print` / `enum Signal` with std's. Every shadowing
// pin below goes red the moment the implementation drifts that way.

/// Analyzes `entry` against a package whose manifest declares `prelude`, with
/// `files` written beside it. Returns the diagnostic messages.
fn analyze_under_prelude(
    prelude: PreludeSpec,
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> Vec<String> {
    analyze_under_prelude_repaired(prelude, PreludeRepair::default(), files, entry, platform)
}

/// [`analyze_under_prelude`] with the front end's declared prelude REPAIR
/// (E120) — which control the web-set steer sends the reader to.
fn analyze_under_prelude_repaired(
    prelude: PreludeSpec,
    repair: PreludeRepair,
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_prelude_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let workspace = Workspace {
        entry_prelude: prelude,
        prelude_repair: repair,
        ..Workspace::default()
    };
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&dir);
    errors.into_iter().map(|error| error.msg).collect()
}

/// [`analyze_under_prelude`]'s single-file twin that answers the WARNINGS of a
/// clean analysis (B535: what B515 says about a trait method the file did not
/// import), panicking on any error.
fn warnings_under_prelude(prelude: PreludeSpec, entry: &str, platform: Platform) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!(
        "vilan_prelude_warnings_{}_{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry_path = dir.join("main.vl");
    std::fs::write(&entry_path, entry).unwrap();
    let leaked: &'static str = Box::leak(entry.to_string().into_boxed_str());
    let workspace = Workspace {
        entry_prelude: prelude,
        ..Workspace::default()
    };
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&dir);
    let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    assert!(
        errors.is_empty(),
        "expected a clean analysis, got: {errors:#?}"
    );
    program
        .expect("a clean analysis produces a program")
        .warnings
        .into_iter()
        .map(|warning| warning.msg)
        .collect()
}

fn base_prelude() -> PreludeSpec {
    PreludeSpec::Module(vilan_core::manifest::DEFAULT_PRELUDE.to_string())
}

fn web_prelude() -> PreludeSpec {
    PreludeSpec::Module(vilan_core::manifest::WEB_PRELUDE.to_string())
}

#[test]
fn the_base_prelude_binds_its_seven_names_with_no_import() {
    // §5.1. The `Option` case is the argument for the whole feature: the
    // language MANUFACTURES an `Option` here (a view-returning lookup, a lang
    // item) and before the prelude refused to let the user take it apart,
    // because they had not imported names they never wrote.
    let entry = "fun main() {\n\
        \tlet found = [1, 2, 3].get(1);\n\
        \tmatch found {\n\
        \t\tSome(let n) => print(\"some\"),\n\
        \t\tNone => print(\"none\"),\n\
        \t}\n\
        \tlet outcome: Result<i32, str> = Ok(1);\n\
        \tmatch outcome {\n\
        \t\tOk(let v) => print(\"ok\"),\n\
        \t\tErr(let e) => print(e),\n\
        \t}\n\
        }\n";
    let errors = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn a_local_declaration_shadows_a_prelude_name_silently() {
    // §9.1/§9.2, and the single most important pin in this file. An explicit
    // import beats a same-file declaration in this compiler, so a prelude
    // implemented as synthesized imports would make this file's own `print`
    // DEAD CODE — silently. It must be the file's own, with no diagnostic.
    let entry = "import std::io;\n\
        fun print(message: str): void { io::print(message); }\n\
        fun main() { print(\"mine\"); }\n";
    let errors = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "a local declaration must win over the prelude, silently: {errors:#?}"
    );
}

#[test]
fn a_local_type_declaration_shadows_a_web_prelude_name_silently() {
    // The estate's one real collision (`vilan/test/match-patterns.vl` declares
    // `enum Signal`), staged against the set that actually binds the name.
    let entry = "enum Signal { Quit, Finished }\n\
        fun main() {\n\
        \tlet s = Signal::Quit;\n\
        \tmatch s { Signal::Quit => print(\"q\"), Signal::Finished => print(\"f\") }\n\
        }\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "the file's own `enum Signal` must win over the web prelude's: {errors:#?}"
    );
}

#[test]
fn an_explicit_import_shadows_a_prelude_name_silently() {
    // The prelude is the WEAKEST scope, so re-importing what it already binds
    // is a no-op rather than a redeclaration error — which is what makes the
    // whole estate's 419 now-redundant import statements keep compiling (§12).
    let entry = "import std::io::print;\n\
        import std::option::Option::{ self, None, Some };\n\
        fun main() {\n\
        \tlet found: Option<i32> = Some(1);\n\
        \tmatch found { Some(let n) => print(\"s\"), None => print(\"n\") }\n\
        }\n";
    let errors = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn a_module_files_own_declaration_shadows_the_prelude_too() {
    // The entry file and a module file are seeded at DIFFERENT points — the
    // entry before its walk (so ordering alone protects it), a module after
    // its walk and after its imports (so the seed must yield with
    // `or_insert`). A prelude that plain-`insert`s would leave this module's
    // own `fun print` dead while every entry-file shadowing pin stayed green,
    // which is exactly how that gap was found.
    // The module's own `print` takes an `i32` and RETURNS one, so a prelude
    // that clobbered it would not merely call the wrong function — it would
    // fail to type. That is deliberate: the real defect here is a miscompile,
    // and an analyze-only harness can only see it if the shadowed signature
    // disagrees.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::helper::speak;\nfun main() { speak(); }\n",
            ),
            (
                "helper.vl",
                "fun print(count: i32): i32 { count + 1 }\n\
export fun speak(): void {\n\
\tlet next: i32 = print(1);\n\
}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "a module's own declaration must win over the prelude: {errors:#?}"
    );
    // And the same for an explicit import inside a module file.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::helper::pick;\nfun main() { print(\"x\"); }\n",
            ),
            (
                "helper.vl",
                "import std::option::Option::{ self, None, Some };\n\
export fun pick(): Option<i32> { Some(1) }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn prelude_false_leaves_the_ambient_names_unbound() {
    // §10.1's posture, and the path std itself takes. The steer still points
    // at the real module path, which is what the alias sweep leaves behind.
    let errors = analyze_under_prelude(
        PreludeSpec::Off,
        &[("main.vl", "fun main() { print(\"hi\"); }\n")],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("cannot find 'print' in this scope")),
        "{errors:#?}"
    );
}

#[test]
fn the_prelude_reaches_a_packages_modules_not_only_its_entry() {
    // The entry walks in the global scope and a module walks in its own, so
    // the two are seeded at different points; a prelude that reached only one
    // of them would pass every single-file pin here.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::helper::pick;\nfun main() { print(\"x\"); }\n",
            ),
            ("helper.vl", "export fun pick(): Option<i32> { Some(1) }\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn the_web_prelude_binds_signal_view_and_the_ambient_modules() {
    // §5.3: three members and two modules. `style::Display` is the dissolution
    // of §3.4's collision — the CSS enum reached through the ambient MODULE,
    // with bare `Display` left to `std::display::Display` alone.
    let entry = "fun card(): View { view(\"div\") }\n\
        fun main() {\n\
        \tlet count = Signal::new(0);\n\
        \tlet shown = style::Display::Flex;\n\
        \tlet gap = style::space(4);\n\
        \tprint(\"web\");\n\
        }\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

// --- B270: a desugar's std reference is scope-independent ------------------
//
// The `css` block's seed and element syntax's callee used to be BARE names
// resolved at the site, and the web prelude is exactly where that broke: it
// makes `style` an ambient MODULE, so every `css { … }` in an application
// package reported "`style` is a module, not a value; qualify through it" —
// the form was unusable in the packages it was designed for. The seed is a
// `Node::StdItem`, resolved through `std`'s own namespace, and the loader
// seeds `std::web::style` off the reference itself.

#[test]
fn b270_a_css_block_compiles_under_the_web_preludes_ambient_style_module() {
    // The owner's repro (kolt channel.vl:71), reduced. `style::Length::rem` in
    // the same file is the control: the ambient MODULE is untouched and still
    // qualifies, which the interim workaround (a per-file
    // `import std::web::style::{ Length, style };`) cost the file.
    let entry = "let card = const css { display(\"flex\"); };\n\
        fun main() {\n\
        \tlet gap = style::Length::rem(1);\n\
        \tprint(card.class_list());\n\
        }\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn b270_a_local_style_binding_does_not_capture_a_block_under_a_prelude() {
    // Hygiene under the prelude too: a local binding wins for the NAME, and
    // wins nothing at all for the desugar's seed.
    let entry = "fun main() {\n\
        \tlet style = 1;\n\
        \tlet card = const css { display(\"flex\"); };\n\
        \tprint(card.class_list());\n\
        \tprint(i\"{style}\");\n\
        }\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn an_ambient_module_is_beaten_by_an_explicit_member_import() {
    // §4.1/§13.11, and the reason the `style` module costs the estate nothing:
    // `std::web::style::style` is a FUNCTION whose name equals its module's, and 60
    // call sites write it bare. Each carries this import, which outranks the
    // ambient module — so `style()` keeps meaning the builder.
    let entry = "import std::web::style::style;\n\
import std::web::style::Style;\n\
fun styled(): Style { style() }\n\
fun main() { print(\"styled\"); }\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn shadowing_an_ambient_module_costs_that_files_qualified_spelling() {
    // The other half of the pin above, and a consequence worth pinning rather
    // than discovering: a name has ONE binding, so a file that imports the
    // FUNCTION `style` no longer reaches the MODULE `style` — `style::Display`
    // stops resolving there. This costs the estate nothing (its 60 `style()`
    // call sites import the enums they use explicitly and never write
    // `style::…`), and it is the ordinary shadowing rule rather than anything
    // the prelude adds. Recorded in prelude.md §4.1.
    let entry = "import std::web::style::style;\n\
fun main() {\n\
\tlet shown = style::Display::Flex;\n\
\tprint(\"styled\");\n\
}\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("is not a module") && e.contains("Display")),
        "{errors:#?}"
    );
}

#[test]
fn the_ambient_module_carries_the_style_cluster_when_nothing_shadows_it() {
    // The admission argument for an ambient MODULE (§5.2): one name in the
    // bare namespace buys a whole namespace. `Display` here is the CSS enum
    // through `style::`, which is how §3.4's collision dissolves — bare
    // `Display` stays `std::display::Display`'s alone.
    let entry = "fun main() {\n\
\tlet shown = style::Display::Flex;\n\
\tlet gap = style::space(4);\n\
\tlet builder = style::style();\n\
\tprint(\"cluster\");\n\
}\n";
    let errors = analyze_under_prelude(
        web_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn the_base_prelude_does_not_bind_the_web_sets_names() {
    // The two sets are genuinely different scopes: a base-prelude package
    // reaching for `Signal` gets a diagnostic, not a silent bind.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[(
            "main.vl",
            "fun main() { let s = Signal::new(0); print(\"x\"); }\n",
        )],
        "main.vl",
        Platform::Browser,
    );
    assert!(errors.iter().any(|e| e.contains("Signal")), "{errors:#?}");
}

/// B535 (ruled): `Iterator` is in the BASE prelude, so an iterator chain
/// resolves with the trait in scope and no import — and B515's warning, which
/// becomes a refusal in v0.45.0, says nothing about it. Under the web set too,
/// which re-states the base set.
#[test]
fn b535_an_iterator_chain_needs_no_import_under_either_std_prelude() {
    let entry = "fun main() {\n\
        \tlet evens = [1, 2, 3, 4].iter().filter(|n| n % 2 == 0).map(|n| n * 10).to_list();\n\
        \tlet total = [1, 2, 3].iter().fold(0, |sum, n| sum + n);\n\
        \tprint(evens.len() + total.as_usize());\n\
        }\n";
    for prelude in [base_prelude(), web_prelude()] {
        let warnings = warnings_under_prelude(prelude, entry, Platform::default());
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains("does not import")),
            "an iterator chain must not lean on another module's import: {warnings:#?}"
        );
    }
}

/// B535 (ruled): the collection pipes' sealers, `CollPipe` and `SetPipe`, are
/// in the WEB prelude, so `memo` at the end of a collection or set pipe needs no
/// import there; the base set does not carry them, and there the import is
/// still what B515 asks for.
#[test]
fn b535_a_collection_pipes_memo_needs_no_import_under_the_web_prelude() {
    let entry = "import std::hash_map::HashMap;\n\
        import std::reactive::{ HashMapCell, SignalCell, comp };\n\
        \n\
        fun main() {\n\
        \tlet numbers: SignalCell<List<i32>> = SignalCell::new([1, 2, 3, 4]);\n\
        \tlet stock: HashMapCell<str, i32> = HashMapCell::of([(\"pens\", 3)].to_map());\n\
        \tlet ((evens, short), _scope) = comp(|| (\n\
        \t\tnumbers.coll().filter(|n| n % 2 == 0).memo(),\n\
        \t\tstock.keys().memo()\n\
        \t));\n\
        \tprint(evens.get().len());\n\
        \tprint(short.get().len());\n\
        }\n";
    let web = warnings_under_prelude(web_prelude(), entry, Platform::default());
    assert!(
        web.iter()
            .all(|warning| !warning.contains("does not import")),
        "under the web set both sealers are in scope: {web:#?}"
    );
    // Refused since v0.45.0 (B535's flip): a warning for one release.
    let base = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::default(),
    );
    for sealer in ["`CollPipe`", "`SetPipe`"] {
        assert!(
            base.iter()
                .any(|error| error.contains("does not import") && error.contains(sealer)),
            "the base set does not carry {sealer}, so B535 still asks for its import: {base:#?}"
        );
    }
}

#[test]
fn a_dependency_resolves_under_its_own_prelude_not_the_consumers() {
    // §7, the composability rule: two packages that disagree about what
    // `Signal` means must both keep compiling in one build. The consumer takes
    // the WEB set; the dependency declares none of its own, so it takes the
    // base one — `Some` resolves inside it and `Signal` must not.
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_preliso_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("main.vl"),
        "import common::greeting;\nfun main() { let s = Signal::new(0); print(\"app\"); }\n",
    )
    .unwrap();
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("main.vl"),
        "import common::greeting;\n\nfun main() { let _ = greeting(); }\n",
    )
    .unwrap();
    let dep_root = root.join("common");
    std::fs::create_dir_all(&dep_root).unwrap();
    std::fs::write(
        dep_root.join("lib.vl"),
        // Its own base prelude gives it `Option`/`Some`; the consumer's web
        // prelude must NOT give it `Signal`.
        "export fun greeting(): Option<i32> { Some(1) }\nfun leak(): i32 { let s = Signal::new(0); 0 }\n",
    )
    .unwrap();
    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: dep_root,
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("common".to_string(), 0)],
        macro_limits: MacroLimits::default(),
        entry_prelude: web_prelude(),
        ..Workspace::default()
    };
    let entry_path = app_dir.join("main.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app_dir,
        &entry_path,
        Some(Platform::Browser),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&root);
    let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    assert!(
        errors.iter().any(|e| e.contains("Signal")),
        "the consumer's web prelude must not reach into the dependency: {errors:#?}"
    );
    assert!(
        !errors
            .iter()
            .any(|e| e.contains("'Some'") || e.contains("'Option'")),
        "the dependency's OWN base prelude must still bind: {errors:#?}"
    );
}

#[test]
fn a_web_set_name_steers_to_the_manifest_key_not_to_an_import() {
    // §11.4 determination 1. A base-prelude package reaching for `Signal` is
    // the one new confusion two sets create, and the repair is a manifest
    // line — so the ordinary "import it first" steer would send the user the
    // wrong way. This arm fires ahead of it.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[(
            "main.vl",
            "fun main() { let s = Signal::new(0); print(\"x\"); }\n",
        )],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        errors.iter().any(|e| {
            e.contains("in the prelude of the web set")
                && e.contains("prelude = \"std::web::prelude\"")
        }),
        "{errors:#?}"
    );
}

/// The playground arm of the same steer (E120). WHICH repair the message names
/// is a fact about the front end, not about the program — a `vilan.toml` line
/// is advice a pasted buffer cannot take — so the front end declares it and the
/// analyzer owns both wordings. The manifest arm above is this one's control:
/// same program, same prelude, default repair, unchanged sentence.
#[test]
fn a_toggle_front_end_steers_at_the_prelude_toggle_not_the_manifest() {
    let errors = analyze_under_prelude_repaired(
        base_prelude(),
        PreludeRepair::Toggle,
        &[(
            "main.vl",
            "fun main() { let s = Signal::new(0); print(\"x\"); }\n",
        )],
        "main.vl",
        Platform::Browser,
    );
    let steer = errors
        .iter()
        .find(|error| error.contains("in the prelude of the web set"))
        .unwrap_or_else(|| panic!("{errors:#?}"));
    assert!(
        steer.contains("switch the playground's prelude to the web set"),
        "{steer}"
    );
    // The one-name import beside it, so the reader who wants exactly this name
    // has a repair that does not change what the rest of the buffer means.
    assert!(steer.contains("import std::reactive::Signal;"), "{steer}");
    assert!(
        !steer.contains("vilan.toml"),
        "there is no manifest to edit: {steer}"
    );
}

#[test]
fn a_name_in_neither_std_prelude_keeps_the_ordinary_import_steer() {
    // The arm must be narrow: `HashMap` is in no prelude, so the B4 import steer
    // still answers, and the LSP quickfix it drives still fires.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[(
            "main.vl",
            "fun main() { let m: HashMap<str, i32> = HashMap::new(); print(\"x\"); }\n",
        )],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("import it first (`import std::hash_map::HashMap;`)")),
        "{errors:#?}"
    );
}

#[test]
fn a_package_already_on_the_web_set_never_gets_the_web_steer() {
    // "You are not on the web set" is only true when it is true. On `std::web::prelude`
    // a genuinely missing name gets the ordinary steer.
    let errors = analyze_under_prelude(
        web_prelude(),
        &[(
            "main.vl",
            "fun main() { let m: HashMap<str, i32> = HashMap::new(); print(\"x\"); }\n",
        )],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        !errors
            .iter()
            .any(|e| e.contains("in the prelude of the web set")),
        "{errors:#?}"
    );
}

#[test]
fn a_module_carried_web_name_gets_no_web_steer() {
    // The web set carries `style` and `ui` as MODULES, so switching preludes
    // does not make the bare name a value — the "both work" promise fails
    // exactly there (audit run 6, F2). A value-position miss on `style` must
    // fall through to the ordinary machinery (the css note beside the css
    // desugar names the import that actually compiles: `std::web::style::style`).
    let errors = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", "fun main() { let s = style(); }\n")],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("cannot find 'style' in this scope")),
        "the ordinary miss still reports: {errors:?}",
    );
    assert!(
        !errors.iter().any(|e| e.contains("web set")),
        "no web-set steer for a module-carried name: {errors:?}",
    );
}

#[test]
fn a_module_carried_web_name_reaches_its_types_by_qualifying() {
    // B172, and the reason it was load-bearing rather than cosmetic. The web
    // set carries `style` as a MODULE, so a web-set user reached every VALUE in
    // `std::web::style` (`style::style()`, `style::Display::Flex`) and no TYPE in
    // it: `style::Style` was a PARSE error in every type position, and both web
    // templates carried a forced `import std::web::style::Style;` to get around it.
    // A qualified path is a type now, so the prelude's module name is enough.
    let errors = analyze_under_prelude(
        web_prelude(),
        &[(
            "main.vl",
            "fun card(): style::Style {\n\
             \tstyle::style().padding(style::space(4))\n\
             }\n\
             fun main() {\n\
             \tlet _card = const card();\n\
             }\n",
        )],
        "main.vl",
        Platform::Browser,
    );
    assert!(errors.is_empty(), "{errors:#?}");
}

#[test]
fn the_base_seven_never_steer_toward_the_web_set() {
    // Both sets carry them, so a `prelude = false` package missing `print`
    // must be told to import it, not to switch sets.
    let errors = analyze_under_prelude(
        PreludeSpec::Off,
        &[("main.vl", "fun main() { print(\"x\"); }\n")],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("import it first (`import std::io::print;`)")),
        "{errors:#?}"
    );
    assert!(!errors.iter().any(|e| e.contains("web set")), "{errors:#?}");
}

// --- The alias sweep (prelude.md §10.2) ----------------------------------

#[test]
fn the_removed_std_print_alias_names_the_prelude_and_the_real_path() {
    // `std::print` will be typed from muscle memory for a long time. The
    // generic "cannot find 'print' in the imported path" names neither the
    // removal nor either way forward; this arm names both.
    let errors = analyze_under_prelude(
        base_prelude(),
        // The import line below is THE SUBJECT of this pin — the removed
        // alias must be spelled to draw its curated removal message. A
        // fixture sweep deleting `import std::print;` lines must skip this
        // one (it did not, once, at the Order 22 integration).
        &[(
            "main.vl",
            "import std::print;\nfun main() { print(\"x\"); }\n",
        )],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.iter().any(|e| {
            e.contains("`std::print` was removed")
                && e.contains("in the default prelude")
                && e.contains("std::io::print")
        }),
        "{errors:#?}"
    );
}

#[test]
fn a_removed_alias_the_prelude_does_not_carry_names_only_its_real_path() {
    // `panic`, `assert` and `Default` are in neither std prelude, so telling
    // the user "no import needed" would be false.
    for (line, expected) in [
        (
            "import std::panic;",
            "`std::panic` was removed: its module path is `std::io::panic`",
        ),
        (
            "import std::assert;",
            "`std::assert` was removed: its module path is `std::io::assert`",
        ),
        (
            "import std::Default;",
            "`std::Default` was removed: its module path is `std::default::Default`",
        ),
    ] {
        let source = format!("{line}\nfun main() {{ }}\n");
        let errors = analyze_under_prelude(
            base_prelude(),
            &[("main.vl", &source)],
            "main.vl",
            Platform::default(),
        );
        assert!(
            errors.iter().any(|e| e.contains(expected)),
            "{line}: {errors:#?}"
        );
    }
}

#[test]
fn a_removed_primitive_alias_says_the_name_is_already_in_scope() {
    // The numerics and `str` are §4.7 primitives, ambient with no prelude at
    // all — so steering toward an import would point at something that was
    // never needed. Their aliases had zero uses in the whole estate.
    for name in ["i32", "u32", "f64", "BigInt", "str"] {
        let source = format!("import std::{name};\nfun main() {{ }}\n");
        let errors = analyze_under_prelude(
            base_prelude(),
            &[("main.vl", &source)],
            "main.vl",
            Platform::default(),
        );
        assert!(
            errors.iter().any(|e| {
                e.contains(&format!("`std::{name}` was removed"))
                    && e.contains("is a primitive and is always in scope")
            }),
            "{name}: {errors:#?}"
        );
    }
}

#[test]
fn the_real_module_paths_still_resolve_after_the_sweep() {
    // The sweep deleted the SHORT spellings, not the names. Every alias's real
    // home must still import cleanly — this is what the estate migrated onto.
    let entry = "import std::io::print;\n\
import std::io::panic;\n\
import std::default::Default;\n\
import std::string::str;\n\
import std::number::u32;\n\
fun main() { print(\"x\"); }\n";
    let errors = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", entry)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "expected a clean compile, got: {errors:#?}"
    );
}

#[test]
fn a_deeper_std_path_is_not_mistaken_for_a_removed_alias() {
    // The arm must fire only directly under `std`'s root: a typo inside a real
    // module keeps the ordinary message.
    let errors = analyze_under_prelude(
        base_prelude(),
        &[("main.vl", "import std::io::prnt;\nfun main() { }\n")],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("cannot find 'prnt' in the imported path")),
        "{errors:#?}"
    );
}

#[test]
fn b212_the_same_type_name_in_two_modules_is_allowed() {
    // The control B212's duplicate rule is scoped by: a module IS a namespace,
    // and it owns its own scope, so `shapes::N` and `colors::N` are two types
    // the program can name apart. The rule counts what ONE module declares —
    // which is why it needs a real second FILE to check, a module being one
    // source file (`spec/names.md`).
    let errors = analyze_package(
        &[
            ("shapes.vl", "struct N { a: i32 }\n"),
            ("colors.vl", "struct N { b: str }\n"),
            (
                "main.vl",
                "import std::io::print;\n\
                 import pkg::shapes;\n\
                 import pkg::colors;\n\
                 fun main() {\n\
                 \tprint((shapes::N { a = 1 }).a);\n\
                 \tprint((colors::N { b = \"two\" }).b);\n\
                 }\n\
                 main();\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "two modules may each declare `N`; got: {errors:#?}"
    );
}

#[test]
fn b212_one_module_declaring_a_name_twice_is_refused_on_disk_too() {
    // The same rule through the real loader, so the check is not an artifact of
    // the single-source harness: the module scope a file walks into is the one
    // the duplicate rule reads.
    let errors = analyze_package(
        &[
            ("shapes.vl", "struct N { a: i32 }\nstruct N { b: str }\n"),
            (
                "main.vl",
                "import pkg::shapes::N;\nfun main() { }\nmain();\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("'N' is already declared in this module")),
        "{errors:#?}"
    );
}

/// As [`analyze_package_raw`], but keeps the analyzed program's WARNINGS beside
/// its diagnostics. A self-import (B226) compiles clean and warns, and the
/// warning lives on the program the other helpers drop.
fn analyze_package_with_warnings(
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> (Vec<String>, Vec<String>) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_selfimport_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let warnings = program
        .map(|program| {
            program
                .warnings
                .into_iter()
                .map(|warning| warning.msg)
                .collect()
        })
        .unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    (
        errors.into_iter().map(|error| error.msg).collect(),
        warnings,
    )
}

#[test]
fn an_entry_self_import_keeps_the_entrys_derive_expansion() {
    // B226: `import pkg::main::..` inside the ENTRY resolved back to the entry
    // file, which the loader then loaded as a MODULE — and an entry that is a
    // module skips both the entry-as-program walk and the entry's own macro /
    // derive expansion. The `[derive(PartialEq)]` below was expanded nowhere,
    // and the program failed with "does not implement the `PartialEq`
    // operator" over a type that plainly derives it.
    let (errors, warnings) = analyze_package_with_warnings(
        &[(
            "main.vl",
            "import pkg::main::Tab;\n\n[derive(PartialEq)]\nenum Tab { Messages, Other }\n\n\
             fun main() {\n\tlet same = Tab::Messages == Tab::Other;\n}\n",
        )],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "the entry's derive must survive its own self-import, got: {errors:#?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("`pkg::main` is this program's own entry file")),
        "and the no-op import must be told about: {warnings:#?}"
    );
}

#[test]
fn an_entry_self_import_of_a_function_keeps_the_entry_walk() {
    // The same defect seen through the item table rather than the derive: a
    // self-imported FUNCTION lost the whole entry walk, so `main` itself
    // vanished. Here the program must still analyze clean.
    let (errors, warnings) = analyze_package_with_warnings(
        &[(
            "main.vl",
            "import pkg::main::helper;\n\nfun helper(): i32 { 1 }\n\n\
             fun main() {\n\tlet value = helper();\n}\n",
        )],
        "main.vl",
        Platform::default(),
    );
    assert!(errors.is_empty(), "expected a clean compile: {errors:#?}");
    assert_eq!(warnings.len(), 1, "exactly one telling: {warnings:#?}");
}

#[test]
fn an_import_cycle_back_into_the_entry_is_refused_at_the_import() {
    // The cycle form of B226 (`main` -> `views` -> `main`). The entry is the
    // PROGRAM, not a module of its package, so a sibling cannot import from
    // it — and before the fix the loader answered by loading the entry as a
    // module, which silently cost the entry its walk and its derives. The
    // refusal must name the real problem, at the sibling's import, and the
    // entry's own derive must no longer be the thing that fails.
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::views::render;\n\n[derive(PartialEq)]\nenum Tab { Messages, Other }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::main::Tab;\n\nfun render(): bool { Tab::Messages == Tab::Other }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`pkg::main` is this program's entry file")),
        "the cycle must be refused where it is written: {errors:#?}"
    );
    assert!(
        !errors
            .iter()
            .any(|error| error.contains("does not implement the `PartialEq` operator")),
        "and never as a lost derive on the entry's own type: {errors:#?}"
    );
}

#[test]
fn a_non_entry_self_import_stays_clean() {
    // The control, and the latent form a real package carries: a MODULE that
    // imports its own name. It always worked — the module is loaded once and
    // the import is a no-op — and it must keep working silently, with no
    // refusal and no telling. Only the entry's self-import is a telling,
    // because only the entry is not a module.
    let (errors, warnings) = analyze_package_with_warnings(
        &[
            (
                "main.vl",
                "import pkg::sidebar::Tab;\n\nfun main() {\n\tlet same = Tab::Messages == Tab::Other;\n}\n",
            ),
            (
                // B318: `main.vl` imports `Tab`, so the module marks it — the
                // one-line codemod, beside the self-import the pin is about.
                "sidebar.vl",
                "export *;\n\nimport pkg::sidebar::Tab;\n\n\
                 [derive(PartialEq)]\nenum Tab { Messages, Other }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(errors.is_empty(), "expected a clean compile: {errors:#?}");
    assert!(
        warnings.is_empty(),
        "a non-entry self-import says nothing: {warnings:#?}"
    );
}

// ── B239: an OPEN MODULE FILE analyzed as the entry ─────────────────────────
//
// The editor, and `vilan check src/views.vl`, analyze the file in front of them
// AS the entry, because a file is all they were given. That file is usually one
// of the package's MODULES, and its siblings import it — the owner's kolt shape:
// `views.vl` imports `channel.vl`, `channel.vl` imports `pkg::views::{
// button_style, icon }`, a legitimate module cycle under the real entries.
//
// B226 refused that cycle, because for a DECLARED entry it is one: the entry is
// the program, not a module, and a sibling resolves its imports before the entry
// walks. In file mode neither half holds, and the refusal cost the owner seven
// errors in the editor over code `vilan check .` compiled clean. The front end
// now says which situation it is ([`EntryMode`]), and file mode takes the
// monolithic order — everything resolves once, after the entry walk, so
// `pkg::<open file>` names the scope the entry walked into.

/// [`EntryMode::OpenFile`] carrying the package's declared-entry module names
/// (B240). `&[]` is the answer for a caller with no manifest to read, and is
/// what every B239 pin below wants: nothing in those packages is declared.
fn open_file(declared_entries: &[&str]) -> EntryMode {
    EntryMode::OpenFile {
        declared_entries: declared_entries
            .iter()
            .map(|name| name.to_string())
            .collect(),
    }
}

/// [`EntryMode::Declared`] carrying the same set (B250): the package's declared
/// programs are refused on this leg too, so both surfaces read one fact.
fn declared(declared_entries: &[&str]) -> EntryMode {
    EntryMode::Declared {
        declared_entries: declared_entries
            .iter()
            .map(|name| name.to_string())
            .collect(),
    }
}

/// As [`analyze_package_raw`], but the analysis is told what KIND of entry it
/// was handed (B239) and keeps the program's warnings beside its diagnostics.
fn analyze_package_as(
    files: &[(&str, &str)],
    entry: &str,
    entry_mode: EntryMode,
) -> (Vec<String>, Vec<String>) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_openfile_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let workspace = Workspace {
        entry_mode,
        ..Workspace::default()
    };
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(Platform::default()),
        &workspace,
    );
    let warnings = program
        .map(|program| {
            program
                .warnings
                .into_iter()
                .map(|warning| warning.msg)
                .collect()
        })
        .unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    (
        errors.into_iter().map(|error| error.msg).collect(),
        warnings,
    )
}

/// The kolt shape, as three files: the open module `views.vl` and the sibling
/// `channel.vl` that imports it back, plus the declared entry `client.vl` that
/// reaches them both. `views.vl` carries a `[derive]` (so the entry's own
/// expansion is on the line) and an inherent `impl` the sibling reaches through
/// the cycle (so method resolution across it is too).
/// The kolt shape, as three files: the open module `views.vl` and the sibling
/// `channel.vl` that imports it back, plus the declared entry `client.vl` that
/// reaches them both. `views.vl` carries a `[derive]` (so the entry's own
/// expansion is on the line) and an inherent `impl` the sibling reaches through
/// the cycle (so method resolution across it is too).
// B318: `views` and `channel` are imported by their siblings, so each carries
// the one-line `export *;` the estate's codemod writes — without it every
// cross-file name here is a plain reach of a private item and the pins that
// assert silence would be asserting the absence of a warning that is correct.
const B239_FILES: &[(&str, &str)] = &[
    (
        "views.vl",
        "export *;\n\nimport pkg::channel::render;\n\n\
         [derive(PartialEq)]\nenum Tab { Messages, Other }\n\n\
         struct Style { padding: i32 }\n\n\
         impl Style {\n\tfun flex_row(self): Style {\n\t\t\
         Style { padding = self.padding + 1 }\n\t}\n}\n\n\
         fun button_style(): Style { Style { padding = 1 } }\n\n\
         fun icon(name: str): str { name }\n\n\
         fun shown(): bool { Tab::Messages == Tab::Other }\n\n\
         fun total(): i32 { render() }\n",
    ),
    (
        "channel.vl",
        "export *;\n\nimport pkg::views::{ Style, button_style, icon };\n\n\
         fun render(): i32 {\n\tlet base = button_style().flex_row();\n\t\
         let label = icon(\"x\");\n\tbase.padding\n}\n",
    ),
    (
        "client.vl",
        "import pkg::views::{ shown, total };\n\n\
         fun main() {\n\tlet reported = shown();\n\tlet count = total();\n}\n",
    ),
];

#[test]
fn b239_an_open_module_file_stays_importable_by_its_siblings() {
    // The regression, in one analysis: `views.vl` opened as the entry while its
    // sibling `channel.vl` imports `pkg::views`. Before, that import hit B226's
    // "is this program's entry file … it cannot be imported", `channel` lost
    // every name it took from `views`, and the misses cascaded — seven of them
    // in the owner's app, over a package `vilan check .` compiled clean.
    //
    // It must be an ordinary module cycle: the imports resolve, the inherent
    // method declared in the open file is reachable through the cycle, and the
    // open file's own `[derive]` still expands (it is walked as the program,
    // which is what B226 bought and what this must not give back).
    let (errors, warnings) = analyze_package_as(B239_FILES, "views.vl", open_file(&[]));
    assert!(
        errors.is_empty(),
        "an open module file is still the module its siblings import: {errors:#?}"
    );
    assert!(
        warnings.is_empty(),
        "and nothing about the situation is worth a telling: {warnings:#?}"
    );
}

#[test]
fn b239_the_same_package_from_its_declared_entry_is_clean_too() {
    // The control that the shape itself is legal: analyzed from `client.vl`,
    // the entry a manifest would declare, `views` and `channel` are two modules
    // in a cycle and nothing is special about either. If this ever reddens, the
    // pin above is measuring the wrong thing.
    let (errors, warnings) = analyze_package_as(B239_FILES, "client.vl", EntryMode::default());
    assert!(
        errors.is_empty(),
        "the declared entry compiles the same package: {errors:#?}"
    );
    assert!(warnings.is_empty(), "silently: {warnings:#?}");
}

#[test]
fn b239_a_cycle_back_into_a_declared_entry_is_still_refused() {
    // B226 stands where it was written. A DECLARED entry is the program, not a
    // module: a sibling resolves its imports before the entry walks, so there is
    // nothing there to import, and the refusal must still say so at the import.
    let (errors, _warnings) = analyze_package_as(
        &[
            (
                "client.vl",
                "import pkg::views::render;\n\nfun helper(): i32 { 3 }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::client::helper;\n\nfun render(): i32 { helper() }\n",
            ),
        ],
        "client.vl",
        EntryMode::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`pkg::client` is this program's entry file")),
        "the declared-entry cycle keeps B226's refusal: {errors:#?}"
    );
}

#[test]
fn b239_an_open_module_files_self_import_says_nothing() {
    // The self-import telling is the entry's, and only the entry's. B226 warns
    // that `import pkg::main::..` inside the ENTRY brings the file into itself;
    // a MODULE that imports its own name has always been a silent no-op
    // (`a_non_entry_self_import_stays_clean`), and an open module file is one —
    // the editor must not invent a warning `vilan check .` never prints.
    let (errors, warnings) = analyze_package_as(
        &[(
            "views.vl",
            "import pkg::views::Tab;\n\n[derive(PartialEq)]\nenum Tab { Messages, Other }\n\n\
             fun shown(): bool { Tab::Messages == Tab::Other }\n",
        )],
        "views.vl",
        open_file(&[]),
    );
    assert!(errors.is_empty(), "expected a clean compile: {errors:#?}");
    assert!(
        warnings.is_empty(),
        "a module that imports its own name says nothing: {warnings:#?}"
    );
}

#[test]
fn b239_an_open_module_file_needs_no_main() {
    // A module has no `main` and nothing may ask it for one (E113's rule, which
    // file mode already keeps). Stated here because the fix walks the open file
    // as the PROGRAM, and a program walk is exactly what used to demand one.
    let (errors, _warnings) = analyze_package_as(
        &[
            (
                "views.vl",
                "import pkg::channel::render;\n\nfun label(): i32 { render() }\n",
            ),
            (
                "channel.vl",
                "import pkg::views::label;\n\nfun render(): i32 { 7 }\n\n\
                 fun twice(): i32 { label() + label() }\n",
            ),
        ],
        "views.vl",
        open_file(&[]),
    );
    assert!(
        errors.is_empty(),
        "no `main`, and none demanded: {errors:#?}"
    );
}

// ── B236: the entry-cycle refusal reports ONCE ───────────────────────────────

#[test]
fn b236_the_entry_cycle_refusal_reports_exactly_once() {
    // B226 refuses the sibling's `import pkg::main::Tab` at the import, and
    // that is the whole mistake. What followed it was the same mistake read
    // three more ways: the import's own walk into the entry's (empty) scope
    // ("cannot find 'Tab' in the imported path"), and then every use of the
    // name the import never bound ("cannot find type 'Tab'", twice). Four
    // reports over one edit, three of them naming a type the author can see
    // declared in the file the refusal already pointed at.
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::views::render;\n\n[derive(PartialEq)]\nenum Tab { Messages, Other }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::main::Tab;\n\nfun render(): bool { Tab::Messages == Tab::Other }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert_eq!(
        errors.len(),
        1,
        "one cycle, one report — no cascade over the names it did not bind: {errors:#?}"
    );
    assert!(
        errors[0].contains("`pkg::main` is this program's entry file"),
        "and the one report is the refusal at the import: {errors:#?}"
    );
}

#[test]
fn b236_a_value_use_of_a_refused_entry_import_stands_down_too() {
    // The value-position twin of the same cascade: the sibling imports a
    // FUNCTION from the entry, so the follow-on is "cannot find 'helper' in
    // this scope" at the call rather than "cannot find type". One mistake,
    // one report, whichever position the name is read in.
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::views::render;\n\nfun helper(): i32 { 3 }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::main::helper;\n\nfun render(): i32 { helper() }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert_eq!(errors.len(), 1, "one cycle, one report: {errors:#?}");
    assert!(
        errors[0].contains("`pkg::main` is this program's entry file"),
        "{errors:#?}"
    );
}

#[test]
fn b236_the_stand_down_covers_only_what_the_refusal_accounts_for() {
    // The control. The stand-down is keyed on the FILE that wrote the refused
    // import and the NAMES that import would have brought in — nothing wider.
    // A real miss in the same file, of a name no refused import mentions, is
    // still the author's own mistake and is still reported.
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::views::render;\n\nfun helper(): i32 { 3 }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::main::helper;\n\nfun render(): i32 { helper() + missing() }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`pkg::main` is this program's entry file")),
        "the refusal stands: {errors:#?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("cannot find 'missing' in this scope")),
        "and an unrelated miss in the same file is still reported: {errors:#?}"
    );
}

// ── B240: file mode's residues after B239 ────────────────────────────────────

#[test]
fn b240_the_entry_refusal_is_pushed_once_per_import_statement() {
    // (a) The refusal is the IMPORT's, and `import pkg::client::{ helper,
    // other }` is one import. Every leaf of it carries the module segment's own
    // span, so the loop pushed one error PER NAME, all at the same span — the
    // CLI folds identical spans and showed one, the editor's raw diagnostics do
    // not and showed two squiggles on one word.
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::views::render;\n\nfun helper(): i32 { 3 }\n\nfun other(): i32 { 4 }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::main::{ helper, other };\n\n\
                 fun render(): i32 { helper() + other() }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert_eq!(
        errors.len(),
        1,
        "one import statement, one refusal (B236 covers the names it did not bind): {errors:#?}"
    );
    assert!(
        errors[0].contains("`pkg::main` is this program's entry file"),
        "{errors:#?}"
    );
}

#[test]
fn b240_two_separate_imports_of_the_entry_are_two_refusals() {
    // The control for that dedup, and the reason it is keyed on the SPAN rather
    // than on the module name: two `import` statements are two mistakes, each
    // written somewhere the reader has to look.
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::views::render;\n\nfun helper(): i32 { 3 }\n\nfun other(): i32 { 4 }\n\n\
                 fun main() {\n\tlet shown = render();\n}\n",
            ),
            (
                "views.vl",
                "import pkg::main::helper;\nimport pkg::main::other;\n\n\
                 fun render(): i32 { helper() + other() }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert_eq!(errors.len(), 2, "one per import statement: {errors:#?}");
}

#[test]
fn b240_file_mode_refuses_an_import_of_a_sibling_that_is_a_declared_entry() {
    // (b) The open file is a MODULE and its own siblings may import it (B239) —
    // but the package's OTHER declared programs are still programs, and file
    // mode could not see which files those were. `views.vl` importing
    // `pkg::client::helper` was clean in the editor while `vilan check .` —
    // whose `client` leg compiles that same file as the entry — refused it.
    // The manifest's declared-entry set rides on `EntryMode` now, so the two
    // surfaces agree.
    let files: &[(&str, &str)] = &[
        (
            "client.vl",
            "import pkg::views::render;\n\nfun helper(): i32 { 3 }\n\n\
             fun main() {\n\tlet shown = render();\n}\n",
        ),
        (
            "views.vl",
            "import pkg::client::helper;\n\nfun render(): i32 { helper() }\n",
        ),
    ];
    let (file_mode, _) = analyze_package_as(files, "views.vl", open_file(&["client"]));
    assert!(
        file_mode
            .iter()
            .any(|error| error.contains("`pkg::client` is this program's entry file")),
        "file mode refuses the import of a declared entry: {file_mode:#?}"
    );
    let (declared, _) = analyze_package_as(files, "client.vl", declared(&["client"]));
    assert!(
        declared
            .iter()
            .any(|error| error.contains("`pkg::client` is this program's entry file")),
        "exactly as the declared-entry analysis does: {declared:#?}"
    );
}

#[test]
fn b240_file_mode_still_lets_a_sibling_import_the_open_module() {
    // The control B239 bought, unmoved: the OPEN file is not a declared entry,
    // so `pkg::views` is an ordinary module import and the cycle through it is
    // an ordinary module cycle. Only a file the manifest declares is refused.
    let (errors, warnings) =
        analyze_package_as(B239_FILES, "views.vl", open_file(&["client", "server"]));
    assert!(
        errors.is_empty(),
        "an open module file is still the module its siblings import: {errors:#?}"
    );
    assert!(warnings.is_empty(), "silently: {warnings:#?}");
}

#[test]
fn b240_a_dependency_file_opened_as_the_entry_keeps_its_own_derives() {
    // (c) The latent third residue, and the only one nothing was pinning. A std
    // or dependency file opened DIRECTLY (the editor, `vilan check <path>`) is
    // analyzed as its own module from the buffer rather than loaded a second
    // time from disk — `entry_is_module`. The derive/macro hoist (§6.13) marks
    // `SourceId(0)` expanded up front so the load loop's ENTRY arm skips it and
    // `expand_entry_over_world` can run the expansion after the world is built;
    // that hoist runs only under `!entry_is_module`, and the mark was never
    // taken back. So the file expanded NOWHERE and lost every `[derive]` it
    // declares — B226's original complaint, one package over. (A std file
    // escaped it only because `entry_is_inside_std` makes that analysis
    // uncacheable, so there was no mark to undo.)
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_depentry_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("main.vl"),
        "import common::greeting;\n\nfun main() { let _ = greeting(); }\n",
    )
    .unwrap();
    let dep_root = root.join("common");
    std::fs::create_dir_all(&dep_root).unwrap();
    // The dependency's public surface, which every dependent loads — and which
    // reaches the module below through the dependency's own `pkg::`. That load
    // is what hands the open buffer back as a `Dep` module at `SourceId(0)`.
    std::fs::write(
        dep_root.join("lib.vl"),
        "import pkg::helper::shown;\n\nfun greeting(): bool { shown() }\n",
    )
    .unwrap();
    // The dependency's own module, opened as the entry. Its `[derive]` is the
    // whole subject: the file is walked as the program AND registered as the
    // dependency's `helper` module, and the expansion must still happen.
    let helper = dep_root.join("helper.vl");
    std::fs::write(
        &helper,
        "[derive(PartialEq)]\nenum Tab { Messages, Other }\n\n\
         fun shown(): bool { Tab::Messages == Tab::Other }\n",
    )
    .unwrap();
    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: dep_root.clone(),
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("common".to_string(), 0)],
        ..Workspace::default()
    };
    let source = std::fs::read_to_string(&helper).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app_dir,
        &helper,
        Some(Platform::default()),
        &workspace,
    );
    let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        !errors
            .iter()
            .any(|error| error.contains("does not implement the `PartialEq` operator")),
        "the opened dependency file's own `[derive]` must expand: {errors:#?}"
    );
    assert!(errors.is_empty(), "and nothing else is wrong: {errors:#?}");
}

fn analyze_dependency_file_as_entry(helper_src: &str) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_b250_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("main.vl"),
        "import common::greeting;\n\nfun main() { let _ = greeting(); }\n",
    )
    .unwrap();
    let dep_root = root.join("common");
    std::fs::create_dir_all(&dep_root).unwrap();
    std::fs::write(
        dep_root.join("lib.vl"),
        "import pkg::helper::shown;\n\nfun greeting(): bool { shown() }\n",
    )
    .unwrap();
    std::fs::write(dep_root.join("util.vl"), "fun thing(): i32 { 4 }\n").unwrap();
    let helper = dep_root.join("helper.vl");
    std::fs::write(&helper, helper_src).unwrap();
    let workspace = Workspace {
        packages: vec![PackageSpec {
            base_root: dep_root.clone(),
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        }],
        entry_dependencies: vec![("common".to_string(), 0)],
        ..Workspace::default()
    };
    let source = std::fs::read_to_string(&helper).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (_program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app_dir,
        &helper,
        Some(Platform::default()),
        &workspace,
    );
    let _ = std::fs::remove_dir_all(&root);
    errors
        .into_iter()
        .map(|error| {
            format!(
                "{}{}",
                error.msg,
                error
                    .note
                    .map(|note| format!(" || NOTE: {}", note.msg))
                    .unwrap_or_default()
            )
        })
        .collect()
}
#[test]
fn b250_a_dependency_entrys_own_name_says_which_package_it_is_in() {
    // Leg 1. B240's fix made a dependency file opened as the entry keep its
    // derives, and moved `package_of_source[SourceId(0)]` onto the dependency to
    // do it. That remap is right — inside `common`, its siblings are `pkg::` —
    // and it was SILENT: the one root it takes away is `common` itself, which is
    // how every file outside the package addresses it, so an import that
    // resolved before the file was opened this way stops after.
    //
    // The refusal stands; the note says why, and names the spelling that works.
    let errors = analyze_dependency_file_as_entry(
        "import common::util::thing;\n\nfun shown(): bool { thing() > 1 }\n",
    );
    let root_miss = errors
        .iter()
        .find(|error| error.starts_with("cannot find module 'common' to import"))
        .unwrap_or_else(|| panic!("the remapped root is still refused: {errors:#?}"));
    assert!(
        root_miss.contains("being checked as a module of `common`"),
        "and says which package it is being checked as part of: {root_miss}"
    );
    assert!(
        root_miss.contains("`pkg::"),
        "and names the spelling that works here: {root_miss}"
    );
}

#[test]
fn b250_the_pkg_spelling_inside_the_dependency_entry_is_clean() {
    // The control the note steers to: the same file, the same analysis, the
    // sanctioned spelling — and nothing to report. A note that named a fix which
    // does not work would be worse than the silence it replaces.
    let errors = analyze_dependency_file_as_entry(
        "import pkg::util::thing;\n\nfun shown(): bool { thing() > 1 }\n",
    );
    assert!(
        errors.is_empty(),
        "`pkg::` is the spelling here: {errors:#?}"
    );
}

#[test]
fn b250_an_unrelated_missing_root_gets_no_note() {
    // The scope. Only the dependency's OWN name is the one the remap took away;
    // any other unresolved root in the same file is an ordinary miss.
    let errors =
        analyze_dependency_file_as_entry("import nowhere::thing;\n\nfun shown(): bool { true }\n");
    let root_miss = errors
        .iter()
        .find(|error| error.starts_with("cannot find module 'nowhere' to import"))
        .unwrap_or_else(|| panic!("an unknown root is still refused: {errors:#?}"));
    assert!(
        !root_miss.contains("being checked as a module of"),
        "and reads as the ordinary miss it is: {root_miss}"
    );
}

/// Leg 2's package: two DECLARED programs and a module that imports one of them.
/// `views.vl` is the module both legs look at the same shape through.
const B250_FILES: &[(&str, &str)] = &[
    (
        "client.vl",
        "import pkg::views::render;\n\nfun main() {\n\tlet shown = render();\n}\n",
    ),
    (
        "server.vl",
        "fun helper(): i32 { 3 }\n\nfun main() {\n\tlet _ = helper();\n}\n",
    ),
    (
        "views.vl",
        "import pkg::server::helper;\n\nfun render(): i32 { helper() }\n",
    ),
];

#[test]
fn b250_the_declared_leg_refuses_a_siblings_import_of_another_declared_entry() {
    // Leg 2, and the whole of B250's ruling in one assertion: the two legs are
    // the same package, so they answer the same question the same way.
    //
    // Before, the DECLARED leg read only the entry's own alias (B226), so with
    // `client.vl` as the entry a sibling's `import pkg::server::helper` loaded
    // `server.vl` as an ordinary module and the analysis was clean — while file
    // mode, holding the same manifest, refused it (B240). Agreement is per
    // PACKAGE, not per leg: a file the manifest declares is a program on every
    // surface that looks at it.
    let (declared_errors, _) =
        analyze_package_as(B250_FILES, "client.vl", declared(&["client", "server"]));
    let refusal = "`pkg::server` is this program's entry file";
    assert!(
        declared_errors.iter().any(|error| error.contains(refusal)),
        "the declared leg refuses it too: {declared_errors:#?}"
    );
    let (file_mode, _) =
        analyze_package_as(B250_FILES, "views.vl", open_file(&["client", "server"]));
    assert!(
        file_mode.iter().any(|error| error.contains(refusal)),
        "with B226's own message, exactly as file mode already did: {file_mode:#?}"
    );
}

#[test]
fn b250_a_declared_leg_with_no_manifest_is_unchanged() {
    // The control for every caller that has no manifest to read — a test
    // harness, a macro world, `vilan check <a bare file>`. The declared set is
    // empty there, so B226's own alias is still the whole rule and its refusal
    // is unmoved.
    let (errors, _) = analyze_package_as(B239_FILES, "client.vl", EntryMode::default());
    assert!(
        errors.is_empty(),
        "an ordinary module cycle under a declared entry: {errors:#?}"
    );
}

// --- A65: module DIRECTORIES ---
//
// Rust's rule, arrived at in A65: `a.vl` OR `a/lib.vl` is module `a`'s body
// (both present stays the ambiguity error), and `a/b.vl` is the module `a::b`
// whether or not `a` has a body. A directory with no `lib.vl` is a PURE
// NAMESPACE — importable only through its children. Nesting is unbounded, and
// every component keeps the byte-exact case rule.
//
// The resolution rule the walk implements: the LONGEST module prefix of an
// import path is resolved against the disk (and the open-document overlay),
// then the remaining segments are item segments walked in that module's scope.

/// A package whose library files live under `lib/`, with one more level below
/// it — the shape A65's exhibit (kolt's `src/lib/`) has.
const A65_NESTED: &[(&str, &str)] = &[
    ("lib/util.vl", "fun hello(): i32 { 7 }\n"),
    (
        "lib/ui/widget.vl",
        "fun a(): i32 { 1 }\nfun b(): i32 { 2 }\n",
    ),
];

#[test]
fn a65_a_nested_module_is_imported_by_its_own_path() {
    let mut files = A65_NESTED.to_vec();
    files.push((
        "main.vl",
        "import pkg::lib::util;\n\nfun main() { let _ = util::hello(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "`lib/util.vl` is the module `lib::util`: {errors:#?}"
    );
}

#[test]
fn a65_a_member_of_a_nested_module_is_imported_by_its_full_path() {
    let mut files = A65_NESTED.to_vec();
    files.push((
        "main.vl",
        "import pkg::lib::util::hello;\n\nfun main() { let _ = hello(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "the longest module prefix is `lib::util`, then the item `hello`: {errors:#?}"
    );
}

#[test]
fn a65_a_brace_set_reaches_a_deeper_directorys_members() {
    let mut files = A65_NESTED.to_vec();
    files.push((
        "main.vl",
        "import pkg::lib::ui::widget::{ a, b };\n\nfun main() { let _ = a() + b(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "nesting is unbounded and a set member is an item segment: {errors:#?}"
    );
}

#[test]
fn a65_an_alias_renames_a_nested_modules_leaf() {
    // E142's `as` over a directory path: the path resolves exactly as it would
    // without one, and the alias is the only thing that changes.
    let mut files = A65_NESTED.to_vec();
    files.push((
        "main.vl",
        "import pkg::lib::util as u;\n\nfun main() { let _ = u::hello(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(errors.is_empty(), "`as` over a nested path: {errors:#?}");
}

#[test]
fn a65_a_directory_with_a_body_keeps_its_own_items_and_gains_its_children() {
    // `lib/lib.vl` is `lib`'s body. Its items stay reachable as `pkg::lib::…`,
    // and its directory's children are reachable as `pkg::lib::<child>` — the
    // two live in one namespace, which is what "a directory holds a module AND
    // its submodules" means.
    let mut files = A65_NESTED.to_vec();
    files.push(("lib/lib.vl", "fun surface(): i32 { 3 }\n"));
    files.push((
        "main.vl",
        "import pkg::lib::surface;\nimport pkg::lib::util::hello;\n\nfun main() { let _ = surface() + \
         hello(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a body and a namespace at once: {errors:#?}"
    );
}

#[test]
fn a65_a_pure_namespace_import_is_refused_and_names_its_children() {
    // `lib/` has no `lib.vl`, so `pkg::lib` names no module body. Importing it
    // binds nothing anyone can use, so it is refused — and the refusal says
    // what the directory DOES hold, which is the whole of the fix.
    let mut files = A65_NESTED.to_vec();
    files.push(("main.vl", "import pkg::lib;\n\nfun main() {}\n"));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("`pkg::lib`"))
        .unwrap_or_else(|| panic!("a bodiless directory is refused: {errors:#?}"));
    assert!(
        refusal.contains("no `lib.vl`") || refusal.contains("namespace"),
        "and says why: {refusal}"
    );
    assert!(
        refusal.contains("util") && refusal.contains("ui"),
        "and names the children it found: {refusal}"
    );
}

#[test]
fn a65_the_ambiguity_error_is_unchanged_inside_a_directory() {
    // Both forms of ONE module's body, one level down: `lib/util.vl` and
    // `lib/util/lib.vl`. The rule does not weaken because the module is nested.
    let files = &[
        ("lib/util.vl", "fun hello(): i32 { 7 }\n"),
        ("lib/util/lib.vl", "fun hello(): i32 { 8 }\n"),
        (
            "main.vl",
            "import pkg::lib::util::hello;\n\nfun main() { let _ = hello(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.iter().any(|error| error.contains("is ambiguous")
            && error.contains("util.vl")
            && error.contains("util/lib.vl")),
        "both forms of a nested module's body is still the ambiguity error: {errors:#?}"
    );
}

#[test]
fn a65_a_parent_import_does_not_bring_the_children_into_scope() {
    // The scope decision, pinned. `import pkg::lib;` binds `lib`'s OWN items —
    // a child module is imported by its own path, exactly as in Rust. Writing
    // `lib::util::hello()` after importing only `pkg::lib` must not resolve.
    let files = &[
        ("lib/lib.vl", "fun surface(): i32 { 3 }\n"),
        ("lib/util.vl", "fun hello(): i32 { 7 }\n"),
        (
            "main.vl",
            "import pkg::lib;\n\nfun main() { let _ = lib::util::hello(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        !errors.is_empty(),
        "a parent import is not a child import: {errors:#?}"
    );
}

#[test]
fn a65_a_wrong_case_directory_component_does_not_resolve() {
    // Every component carries the byte-exact rule (`windows-support.md` §5), so
    // a directory spelled `Lib` is not reached by `import pkg::lib::util`. On a
    // case-sensitive filesystem the resolution simply never happens, which is
    // the refusal below; the Windows leg is where the mismatch ARM fires, and
    // this pin declines there rather than asserting the other platform's answer.
    if cfg!(windows) || cfg!(target_os = "macos") {
        return;
    }
    let files = &[
        ("Lib/util.vl", "fun hello(): i32 { 7 }\n"),
        (
            "main.vl",
            "import pkg::lib::util::hello;\n\nfun main() { let _ = hello(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        !errors.is_empty(),
        "`Lib` is not `lib`, in a directory component too: {errors:#?}"
    );
}

#[test]
fn a65_a_nested_file_opened_as_the_entry_resolves_its_siblings_by_pkg() {
    // File mode (B239's `OpenFile` leg): the editor hands the analysis
    // `lib/ui/widget.vl`, which is a MODULE of the package. Its siblings are
    // `pkg::…` from anywhere in the tree — the package root is the root,
    // not the file's own directory.
    let files = &[
        ("lib/util.vl", "fun hello(): i32 { 7 }\n"),
        (
            "lib/ui/widget.vl",
            "import pkg::lib::util::hello;\n\nfun a(): i32 { hello() }\n",
        ),
        ("main.vl", "fun main() {}\n"),
    ];
    let (errors, _) = analyze_package_as(files, "lib/ui/widget.vl", open_file(&["main"]));
    assert!(
        errors.is_empty(),
        "a nested module's own `pkg::` imports resolve in file mode: {errors:#?}"
    );
}

#[test]
fn a65_an_overlay_only_nested_module_resolves() {
    // The unsaved-buffer world: `resolve_module_file` asks the open-document
    // overlay beside the disk, and a directory component changes nothing about
    // that — a nested module the user has just created and not yet saved must
    // resolve exactly as a flat one does.
    let errors = analyze_overlay_package(
        &[
            ("lib/util.vl", "fun hello(): i32 { 7 }\n"),
            (
                "main.vl",
                "import pkg::lib::util::hello;\n\nfun main() { let _ = hello(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "an overlay-only nested module resolves: {errors:#?}"
    );
}

// --- A67: a declaration and a same-named file in the module's directory -------
//
// A65 gave `member_or_submodule` its order — a module's own items win over a
// same-named file in its directory — so that ADDING a file could not re-point
// an existing import. That is still the right winner, and it was still a silent
// one: while `a.vl` declares `b`, `a/b.vl` cannot be reached by any import at
// all, and a rename on either side changes what every `pkg::a::b` in the estate
// means with nothing said. The collision is an ambiguity error now, which is
// what the file-level twin (`a.vl` beside `a/lib.vl`) has been since A65 — one
// rule for both collisions.
//
// THE BOUND, stated because it used to be missed (tracker B342). The rule reads
// each loaded module's CHILDREN SCOPE, and a child has one only because
// something loaded it, so the collision is reported for a path something walks
// THROUGH — whatever that path's spelling, and however many spell it — and not
// for one nothing has ever named. `a67_a_collision_nothing_walks_into_is_not_
// reported` pins that end of it and carries the measurement that chose it over
// listing every loaded module's directory on every keystroke.

#[test]
fn a67_a_declaration_shadowing_a_directory_child_is_ambiguous() {
    let files = &[
        ("a.vl", "fun b(): i32 { 1 }\n"),
        ("a/b.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::b;\n\nfun main() { let _ = b(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("is ambiguous in module"))
        .unwrap_or_else(|| panic!("the collision is refused: {errors:#?}"));
    assert!(
        refusal.contains("`b`") && refusal.contains("`a`") && refusal.contains("`b.vl`"),
        "and names both halves: {refusal}"
    );
    assert_eq!(
        errors
            .iter()
            .filter(|error| error.contains("is ambiguous"))
            .count(),
        1,
        "once, however many imports walk it: {errors:#?}"
    );
}

#[test]
fn a67_an_aliased_import_walks_the_same_collision() {
    // The refusal does not depend on the SPELLING of the import that reached
    // the child: `as taken` binds a different name and walks the same path, so
    // the pair is named the same way.
    //
    // This test used to be called `a67_the_collision_is_reported_with_no_import_
    // of_the_path`, and its comment said "`pkg::a` alone loads both halves".
    // Neither was true of its own fixture, which imports `pkg::a::b` — a path
    // that walks THROUGH the child (tracker B342). The rule as it is, and why
    // it is that, is the test below.
    let files = &[
        ("a.vl", "fun b(): i32 { 1 }\n"),
        ("a/b.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::b as taken;\n\nfun main() { let _ = taken(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("is ambiguous in module")),
        "an aliased import walks the same collision: {errors:#?}"
    );
}

#[test]
fn a67_a_collision_nothing_walks_into_is_not_reported() {
    // B342, and the rule AS IT IS rather than as the heading above once claimed
    // it. A67 reads each loaded module's CHILDREN SCOPE, and a child has a
    // scope only because something loaded it — so `import pkg::a;` on its own,
    // with `a.vl` declaring `b` beside an `a/b.vl` nobody has ever named,
    // reports nothing. The ambiguity is real and latent; it is announced the
    // moment any path walks through `a::b`, which is the test above.
    //
    // Closing it means LISTING each loaded module's directory instead of
    // reading its children scope — a `read_dir` per loaded module per analysis,
    // and the analysis is every keystroke, because the rule runs in
    // `post_analysis_passes`. Measured on a copy of the owner's application
    // (kolt, 24 modules plus the generated `lucide` root the manifest excludes,
    // `submodules_in_directory` over the directory each loaded module names,
    // 200 passes, thread CPU, loadavg 104-106, and again on a quiet box at
    // 13 for the same answer — the cost is syscalls, not contention): kolt's
    // own 28 module directories cost 0.68-0.70 ms median / 0.82-1.40 ms p95,
    // and the kolt + std
    // set an analysis actually loads — 93 directories, of which 7 exist — costs
    // 2.90 ms median / 3.9-4.6 ms p95. The bar was 1 ms per analysis. It is
    // over it, on a pass whose whole yield is announcing an ambiguity earlier
    // than the first import that would announce it anyway, so the heading was
    // corrected instead and this pin holds the rule honest.
    let files = &[
        ("a.vl", "fun b(): i32 { 1 }\n"),
        ("a/b.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a;\n\nfun main() { let _ = a::b(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        !errors
            .iter()
            .any(|error| error.contains("is ambiguous in module")),
        "a child nothing loaded has no scope for the rule to read, so the \
         collision is latent rather than reported: {errors:#?}"
    );
    assert!(
        errors.is_empty(),
        "and the declaration wins in silence, which is the fact B342 names — \
         not an error, a latency: {errors:#?}"
    );
}

#[test]
fn a67_the_lib_control_stays_the_file_level_ambiguity_alone() {
    // `a/lib.vl` is module `a`'s own BODY, never a child `a::lib`, so a
    // declaration named `lib` collides with nothing. The tree is still
    // degenerate and still refused — by the file-level rule, once
    // (diagnostics-standard B5: one diagnostic per root cause).
    let files = &[
        ("a.vl", "fun lib(): i32 { 1 }\n"),
        ("a/lib.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::lib;\n\nfun main() { let _ = lib(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("is ambiguous: both") && error.contains("a/lib.vl")),
        "the file-level ambiguity still fires: {errors:#?}"
    );
    assert!(
        !errors
            .iter()
            .any(|error| error.contains("is ambiguous in module")),
        "and A67's rule does not fire on top of it: {errors:#?}"
    );
}

#[test]
fn a67_a_directory_child_with_no_colliding_declaration_still_resolves() {
    // The control that says how narrow the rule is: the same two files with the
    // declaration renamed resolve exactly as A65 left them.
    let files = &[
        ("a.vl", "fun surface(): i32 { 1 }\n"),
        ("a/b.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::b::greet;\n\nfun main() { let _ = greet(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "an uncontested directory child resolves: {errors:#?}"
    );
}

// --- B317: a type's statics across files -------------------------------------
//
// The two shapes a single-file pin cannot hold: the app prelude that RE-EXPORTS
// a static under a bare name, and an EXTENSION impl, whose statics are reached
// through the module that writes the block rather than through the module that
// declares the type. Both fall out of one question — does this block's subject
// name resolve, in this block's own scope, to the type the path walked to — and
// the last pin is what that question buys: a module that writes no such block
// offers nothing, however visible the type is inside it.

#[test]
fn b317_a_reexported_static_is_consumed_by_a_second_file() {
    // The app-prelude shape the item was filed from: one module gathers the
    // spellings an app wants bare, and every other file imports them from it.
    let files = &[
        (
            "sugar.vl",
            "import pkg::shapes::Point;\n\nexport import pkg::shapes::Point::origin as origin;\n",
        ),
        (
            "shapes.vl",
            "struct Point {\n\tx: i32,\n}\n\nimpl Point {\n\tfun origin(): Point {\n\t\tPoint { x = 0 }\n\t}\n}\n",
        ),
        (
            "main.vl",
            "import pkg::sugar::origin;\n\nfun main() { let _ = origin().x; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a re-exported static is importable from the relay: {errors:#?}"
    );
}

#[test]
fn b317_an_extension_impls_static_imports_from_the_extending_module() {
    // The block is written in `extra.vl`, whose own import is what makes
    // `Point` resolve there — so `pkg::extra::Point::doubled` is the path, and
    // the fixpoint over the import queue is what lets the second import wait
    // for the first.
    let files = &[
        (
            "shapes.vl",
            "struct Point {\n\tx: i32,\n}\n\nimpl Point {\n\tfun origin(): Point {\n\t\tPoint { x = 0 }\n\t}\n}\n",
        ),
        (
            "extra.vl",
            "import pkg::shapes::Point;\n\nimpl Point {\n\tfun doubled(x: i32): Point {\n\t\tPoint { x = x * 2 }\n\t}\n}\n",
        ),
        (
            "main.vl",
            "import pkg::extra::Point::doubled;\n\nfun main() { let _ = doubled(2).x; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "an extension impl's static imports from the extending module: {errors:#?}"
    );
}

#[test]
fn b317_a_static_is_not_importable_through_a_module_that_writes_no_block() {
    // The keying, stated as a refusal. `bare.vl` imports `Point` and writes no
    // impl, so `pkg::bare::Point::doubled` names nothing — the statics belong
    // to the modules whose files declare them, not to every module the type is
    // visible in.
    let files = &[
        (
            "shapes.vl",
            "struct Point {\n\tx: i32,\n}\n\nimpl Point {\n\tfun origin(): Point {\n\t\tPoint { x = 0 }\n\t}\n}\n",
        ),
        (
            "bare.vl",
            "import pkg::shapes::Point;\n\nfun anchor(): i32 { 1 }\n",
        ),
        (
            "main.vl",
            "import pkg::bare::Point::origin;\n\nfun main() { let _ = origin().x; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("cannot find 'origin' in the imported path")),
        "a module that writes no block offers no statics: {errors:#?}"
    );
}

// --- B331: `lib` is a body file, never a segment below its own directory -----
//
// `a/lib.vl` IS module `a`. The loader used to answer `a::lib` with it as well,
// so one file was parsed, analyzed and entity-numbered twice under two names,
// `lib` landed in `a`'s submodule scope (which `submodules_in_directory` has
// never listed), and A67's collision rule had to skip the name by hand to avoid
// saying one root cause twice. `resolve_module_file` refuses the name now and
// the walk's miss says what the segment is, with the parent path to write
// instead.

/// The package the pins share: `a`'s body is its directory's `lib.vl`.
const B331_NESTED_BODY: &[(&str, &str)] = &[("a/lib.vl", "fun greet(): i32 { 7 }\n")];

#[test]
fn b331_a_body_file_is_not_a_module_under_its_own_directory() {
    let mut files = B331_NESTED_BODY.to_vec();
    files.push((
        "main.vl",
        "import pkg::a::lib::greet;\n\nfun main() { let _ = greet(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("own BODY FILE"))
        .unwrap_or_else(|| panic!("`lib` under `a` is refused: {errors:#?}"));
    assert!(
        refusal.contains("`pkg::a::lib`") && refusal.contains("`a/lib.vl`"),
        "and names the segment and the file it is: {refusal}"
    );
    assert!(
        refusal.contains("Import `pkg::a` instead"),
        "and steers to the parent path: {refusal}"
    );
}

#[test]
fn b331_the_segment_alone_is_refused_the_same_way() {
    // `import pkg::a::lib;` has no leaf to blame, and it resolved to the body
    // file under a second name exactly as the deeper path did.
    let mut files = B331_NESTED_BODY.to_vec();
    files.push(("main.vl", "import pkg::a::lib;\n\nfun main() {}\n"));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("own BODY FILE")
                && error.contains("Import `pkg::a` instead")),
        "the bare segment is refused with the same steer: {errors:#?}"
    );
}

#[test]
fn b331_the_steers_own_spelling_resolves() {
    // The other half of the pin the item asked for: what the refusal tells the
    // author to write compiles. `a/lib.vl`'s items are `pkg::a`'s items.
    let mut files = B331_NESTED_BODY.to_vec();
    files.push((
        "main.vl",
        "import pkg::a::greet;\n\nfun main() { let _ = greet(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "`pkg::a::greet` reaches what `pkg::a::lib::greet` was aiming at: {errors:#?}"
    );
}

#[test]
fn b331_a_deeper_body_file_names_its_own_parent() {
    // The steer is built from the segments WALKED, not from the root: two
    // levels down it says `pkg::x::a` and `x/a/lib.vl`.
    let files = &[
        ("x/a/lib.vl", "fun greet(): i32 { 7 }\n"),
        (
            "main.vl",
            "import pkg::x::a::lib::greet;\n\nfun main() { let _ = greet(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("own BODY FILE"))
        .unwrap_or_else(|| panic!("the nested body is refused too: {errors:#?}"));
    assert!(
        refusal.contains("`pkg::x::a::lib`")
            && refusal.contains("`x/a/lib.vl`")
            && refusal.contains("Import `pkg::x::a` instead"),
        "and spells the path it walked: {refusal}"
    );
}

#[test]
fn b331_a_root_level_lib_module_is_untouched() {
    // The narrowness control the refusal must not swallow: the SOURCE ROOT is
    // nobody's body, so `lib.vl` beside `main.vl` is the ordinary module `lib`
    // (and is std's own package surface). Only a `lib` with a directory prefix
    // names a body file.
    let files = &[
        ("lib.vl", "fun greet(): i32 { 7 }\n"),
        (
            "main.vl",
            "import pkg::lib::greet;\n\nfun main() { let _ = greet(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a root-level `lib.vl` is a module like any other: {errors:#?}"
    );
}

#[test]
fn b331_a_directory_named_lib_below_a_module_still_resolves() {
    // The second control: `a/lib/` is a DIRECTORY whose own body would be
    // `a/lib/lib.vl` — `lib` there names that directory, not `a`'s body, and
    // nothing about it is degenerate. Only the flat candidate is refused.
    let files = &[
        ("a.vl", "fun surface(): i32 { 1 }\n"),
        ("a/lib/x.vl", "fun hello(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::lib::x::hello;\n\nfun main() { let _ = hello(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a real `lib` directory is still a path segment: {errors:#?}"
    );
}

#[test]
fn b331_the_body_file_is_loaded_once_under_one_name() {
    // The root cause, stated as behaviour rather than as a message: `a/lib.vl`
    // declares `greet` once. While the loader answered `a::lib` with it too, the
    // file was analyzed a second time as a second module — and the duplicate
    // declaration rule is what notices a name declared twice in one module.
    // Neither name is reported, because there is only one module now.
    let mut files = B331_NESTED_BODY.to_vec();
    files.push((
        "main.vl",
        "import pkg::a::greet;\nimport pkg::a;\n\nfun main() { let _ = greet(); }\n",
    ));
    let errors = analyze_package(&files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "one file, one module, however many paths reach it: {errors:#?}"
    );
}

#[test]
fn b331_a_declaration_shadowing_a_real_lib_directory_is_ambiguous() {
    // What the refusal bought A67. `refuse_shadowed_submodules` used to skip
    // the name `lib` outright, because the loader's second resolution of a body
    // file put one in every such module's submodule scope and the collision
    // would have been said twice. With that resolution gone, a `lib` in a
    // submodule scope is a real directory — here `a/lib/` with a body of its own
    // — and a declaration named `lib` beside it is the ordinary A67 collision,
    // which the hand-skip was hiding.
    let files = &[
        ("a.vl", "fun lib(): i32 { 1 }\n"),
        ("a/lib/lib.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::lib::greet;\n\nfun main() { let _ = greet(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`lib` is ambiguous in module `a`")
                && error.contains("the declaration wins")),
        "the collision the hand-skip hid is reported: {errors:#?}"
    );
}

// --- B337: what shape the child is, and the namespace child the rule missed --
//
// A67's message said "its directory holds a `{name}.vl`" whatever the child
// was. A child bodied by `b/lib.vl` is a DIRECTORY on disk, and so is a pure
// NAMESPACE child (`a/c/` holding `x.vl` and no body of its own) — a reader
// told to look for `a/b.vl` is being sent to a file that does not exist, in a
// diagnostic whose whole job is to name the two halves of a rename.
//
// The namespace child was worse than mis-named: it was invisible. The loader
// maps each pending request to "the longest prefix that names a module, or
// failing that the module directory it addresses", and for `a::c` the module
// walk ANSWERED — with `a`, one segment short — so the directory fallback
// never ran. `a::c` was never registered as `a`'s child, the children scope
// this rule reads never held `c`, and `a.vl` declaring `c` beside `a/c/x.vl`
// bound the declaration in silence. The loader takes the deeper of the two
// answers now; the shorter is a prefix of it and loads anyway.

#[test]
fn b337_a_directory_bodied_child_is_named_as_a_directory() {
    let files = &[
        ("a.vl", "fun b(): i32 { 1 }\n"),
        ("a/b/lib.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::b;\n\nfun main() { let _ = b(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("is ambiguous in module"))
        .unwrap_or_else(|| panic!("the collision is refused: {errors:#?}"));
    assert!(
        refusal.contains("holds a `b/`") && !refusal.contains("`b.vl`"),
        "a `b/lib.vl` child is a DIRECTORY, and the message must send the \
         reader there: {refusal}"
    );
}

#[test]
fn b337_a_flat_child_is_still_named_as_a_file() {
    // The control that keeps the two spellings apart: `a/b.vl` is a file, and
    // it still says so.
    let files = &[
        ("a.vl", "fun b(): i32 { 1 }\n"),
        ("a/b.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::b;\n\nfun main() { let _ = b(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("is ambiguous in module"))
        .unwrap_or_else(|| panic!("the collision is refused: {errors:#?}"));
    assert!(
        refusal.contains("holds a `b.vl`"),
        "the flat child keeps the file spelling: {refusal}"
    );
}

#[test]
fn b337_a_declaration_shadowing_a_pure_namespace_child_is_ambiguous() {
    // The silent winner: `a/c/` holds `x.vl` and no body of its own, so `c` is
    // a namespace the path walks THROUGH. `import pkg::a::c;` used to bind the
    // declaration with nothing said, which is exactly what A67 closed for a
    // file child.
    let files = &[
        ("a.vl", "fun c(): i32 { 1 }\n"),
        ("a/c/x.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::c;\n\nfun main() { let _ = c(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("is ambiguous in module"))
        .unwrap_or_else(|| panic!("the namespace collision is refused: {errors:#?}"));
    assert!(
        refusal.contains("`c` is ambiguous in module `a`") && refusal.contains("holds a `c/`"),
        "and names the directory, not a `c.vl` that does not exist: {refusal}"
    );
}

#[test]
fn b337_a_namespace_child_with_no_colliding_declaration_still_resolves() {
    // The narrowness control: the same tree with the declaration renamed walks
    // through the namespace exactly as it always did, and the deeper
    // resolution the loader now takes adds no diagnostic of its own.
    let files = &[
        ("a.vl", "fun surface(): i32 { 1 }\n"),
        ("a/c/x.vl", "fun greet(): i32 { 2 }\n"),
        (
            "main.vl",
            "import pkg::a::c::x::greet;\n\nfun main() { let _ = greet(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a namespace child nothing shadows is reached as before: {errors:#?}"
    );
}

// --- B332: a type segment REPLACES the walk's namespace ----------------------
//
// B317 shipped the struct half the safe way round — a type's namespace asked
// SECOND, after the scope the walk was standing in, so no path that resolved
// changed meaning. That left the two kinds of type segment inconsistent: an
// ENUM segment had always replaced the scope with its variants, while a STRUCT
// segment kept the module scope, so a module-level `rem` beside `Length` beat
// `Length::rem` in the file that declares both, silently. One rule now: a type
// segment replaces the namespace, enum and struct alike. The estate was
// censused before the change — no import in std, the corpus, `examples/`, the
// templates, the benchmarks, the docs' fences or kolt reaches a module item
// through a type-named prefix — and the miss the change makes is curated, so a
// path outside the tree that did is handed the spelling that replaces it.

/// The shadowing pair the item is filed on, in miniature: one module declaring
/// both a type with a `rem` static and a module-level `rem` of its own.
const B332_SHADOWING_PAIR: &str = "struct Length {\n\tvalue: i32,\n}\n\nimpl Length {\n\tfun \
                                   rem(value: i32): Length {\n\t\tLength { value = value }\n\t}\n}\
                                   \n\nfun rem(value: i32): i32 { value * 16 }\n";

#[test]
fn b332_a_struct_segment_replaces_the_module_scope() {
    // `Length::rem` is the static, in the one file where the old order made it
    // the module's function. The RESULT TYPE is the assertion: the static
    // answers a `Length` (which has `.value`), the module-level `rem` an `i32`
    // (which does not), so a pin on the meaning rather than on a message.
    let files = &[
        ("style.vl", B332_SHADOWING_PAIR),
        (
            "main.vl",
            "import pkg::style::Length::rem;\n\nfun main() { let _ = rem(1).value; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "the type's namespace is the path's namespace: {errors:#?}"
    );
}

#[test]
fn b332_the_module_item_keeps_its_own_path() {
    // The other half of the same pair, and the reason the change costs nothing:
    // the module-level `rem` is reached by the module's path, which is what it
    // always meant. `i32 * 16` has no `.value`, so this pins the opposite
    // meaning as sharply as the pin above.
    let files = &[
        ("style.vl", B332_SHADOWING_PAIR),
        (
            "main.vl",
            "import pkg::style::rem;\n\nfun main() { let _ = rem(1) + 1; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a module item is reached through its module: {errors:#?}"
    );
}

#[test]
fn b332_a_module_item_is_not_reachable_through_a_type_segment() {
    // The BREAKING half, and its curated steer. `px` is an item of the module,
    // not a member of `Length`; the old order let the module scope answer under
    // the type prefix, and the miss that replaces it names the spelling that
    // works rather than reporting a name the author can see declared as
    // missing.
    let files = &[
        (
            "style.vl",
            "struct Length {\n\tvalue: i32,\n}\n\nimpl Length {\n\tfun rem(value: i32): Length \
             {\n\t\tLength { value = value }\n\t}\n}\n\nfun px(value: i32): i32 { value }\n",
        ),
        (
            "main.vl",
            "import pkg::style::Length::px;\n\nfun main() { let _ = px(1); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    let refusal = errors
        .iter()
        .find(|error| error.contains("is not a member of the type"))
        .unwrap_or_else(|| panic!("a module item under a type prefix is refused: {errors:#?}"));
    assert!(
        refusal.contains("`px`") && refusal.contains("`Length`"),
        "and names both: {refusal}"
    );
    assert!(
        refusal.contains("Write `pkg::style::px`"),
        "and hands over the spelling that replaces it: {refusal}"
    );
}

#[test]
fn b332_an_enum_segment_is_the_control_it_always_was() {
    // The kind the rule is copied FROM: an enum segment has always replaced the
    // scope with its variants, so a module-level `fallback` never shadowed
    // `Colour::fallback`. Unchanged by B332, and here to say so — the struct
    // arm agrees with this one now instead of contradicting it.
    let files = &[
        (
            "colour.vl",
            "enum Colour {\n\tRed,\n\tGreen,\n}\n\nimpl Colour {\n\tfun fallback(): Colour \
             {\n\t\tColour::Red\n\t}\n}\n\nfun fallback(): i32 { 1 }\n",
        ),
        (
            "main.vl",
            "import pkg::colour::Colour;\nimport pkg::colour::Colour::fallback;\n\nfun main() { \
             let _ = match fallback() { Colour::Red => 1, Colour::Green => 2 }; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "the enum's static outranks a module-level twin, as it always has: {errors:#?}"
    );
}

#[test]
fn b332_an_enums_variants_still_travel_their_path() {
    // The control that says how much of the enum walk is untouched: the
    // variants scope is still what the segment hands over, and `self` still
    // binds the type beside them.
    let files = &[
        (
            "colour.vl",
            "enum Colour {\n\tRed,\n\tGreen,\n}\n\nfun Red(): i32 { 9 }\n",
        ),
        (
            "main.vl",
            "import pkg::colour::Colour::{ self, Red, Green };\n\nfun main() { let colour: \
             Colour = Red; let _ = match colour { Red => 1, Green => 2 }; }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "a brace set of variants is unmoved: {errors:#?}"
    );
}

#[test]
fn b332_a_self_method_is_still_refused_by_name_under_the_new_order() {
    // B317's refusal reads the same subject the walk now stands in, so it must
    // still fire: a `self` method is in the type's namespace and is not
    // importable out of it.
    let files = &[
        (
            "shapes.vl",
            "struct Point {\n\tx: i32,\n}\n\nimpl Point {\n\tfun doubled(self): i32 {\n\t\tself.x \
             * 2\n\t}\n}\n",
        ),
        (
            "main.vl",
            "import pkg::shapes::Point::doubled;\n\nfun main() {}\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`Point::doubled` takes `self`")),
        "the `self` refusal outranks the miss: {errors:#?}"
    );
}

/// As [`analyze_package_raw`], but the program's WARNINGS — B318's two are
/// non-fatal, so they never appear in the error list.
fn analyze_package_warnings(
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_warn_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        errors.is_empty(),
        "the exhibit must analyze cleanly: {errors:#?}"
    );
    program
        .map(|program| {
            program
                .warnings
                .iter()
                .map(|warning| warning.msg.clone())
                .collect()
        })
        .unwrap_or_default()
}
#[test]
fn b318_export_all_is_a_module_level_item_like_every_other_export() {
    // `export *;` carries no inner statement — the marker IS the statement —
    // so it takes the same refusal `export <item>` takes inside a body, for
    // the same reason: an export shapes a MODULE's surface and a body has no
    // surface to shape.
    let files = &[("main.vl", "fun main() {\n\texport *;\n}\n")];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("`export` is a module-level item")),
        "`export *;` inside a body is refused: {errors:#?}"
    );
    // At a module's top level it is clean.
    let files = &[("main.vl", "export *;\n\nfun main() {}\n")];
    assert!(
        analyze_package(files, "main.vl", Platform::default()).is_empty(),
        "`export *;` at the top level is an item"
    );
}

/// Writes `files` into a fresh temp directory and hands back the path of
/// `module` inside it, for the parse-only importable queries. The caller
/// removes the directory.
fn write_module_tree(files: &[(&str, &str)]) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_vis_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    dir
}

#[test]
fn b318_the_export_bit_round_trips_through_module_importables() {
    use vilan_core::analyzer::{Visibility, module_importables, module_is_curated};

    // The marker used to be DISCARDED: `unwrap_item` stripped `Node::Export`
    // along with derive/service/macro-attribute, so `export fun f` and `fun f`
    // produced byte-identical rows. The bit is the whole of what S1 adds.
    let dir = write_module_tree(&[(
        "curated.vl",
        "export fun shown(): i32 { 1 }\n\nfun hidden(): i32 { 2 }\n\nexport(in mod) fun narrowed(): i32 { 3 }\n",
    )]);
    let rows = module_importables(&dir.join("curated.vl"));
    let named = |name: &str| {
        rows.iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
            .exported
            .clone()
    };
    assert_eq!(named("shown"), Visibility::Exported);
    assert_eq!(named("hidden"), Visibility::Private);
    assert_eq!(named("narrowed"), Visibility::Scoped(vec!["mod"]));
    assert!(
        module_is_curated(&rows),
        "a marker anywhere curates the module"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // `export *;` sets the bit on every item — and an item carrying its OWN
    // narrowing keeps it, which is exactly what `export(in mod)` is for.
    let dir = write_module_tree(&[(
        "wide.vl",
        "export *;\n\nfun a(): i32 { 1 }\n\nexport(in mod) fun b(): i32 { 2 }\n",
    )]);
    let rows = module_importables(&dir.join("wide.vl"));
    let named = |name: &str| {
        rows.iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
            .exported
            .clone()
    };
    assert_eq!(named("a"), Visibility::Exported);
    assert_eq!(named("b"), Visibility::Scoped(vec!["mod"]));
    let _ = std::fs::remove_dir_all(&dir);

    // An UNCURATED module is not curated, and the three tooling consumers read
    // that as "offers everything" (§8, the rollout's tooling half).
    let dir = write_module_tree(&[("plain.vl", "fun a(): i32 { 1 }\n")]);
    let rows = module_importables(&dir.join("plain.vl"));
    assert_eq!(rows[0].exported, Visibility::Private);
    assert!(!module_is_curated(&rows));
    let _ = std::fs::remove_dir_all(&dir);

    // `export import` publishes: a re-export is an act of publication by a
    // module that can see the item (§10 n).
    let dir = write_module_tree(&[("surface.vl", "export import pkg::a::helper;\n")]);
    let rows = module_importables(&dir.join("surface.vl"));
    assert_eq!(rows[0].name, "helper");
    assert_eq!(rows[0].exported, Visibility::Exported);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn n89_export_const_publishes_the_declaration_under_the_marker() {
    use vilan_core::analyzer::{Visibility, module_importables, module_is_curated};

    // G24 gave `const` a DECLARATION form, and `export` is a wrapper over a
    // declaration — so `export const fun` and `export const let` are two
    // wrappers over one item, and every consumer of the export marker has to
    // see through both. `export_takes` saw through neither: the form was
    // refused outright, with a message about expressions ("an expression is
    // none of those") that a `const fun` is not.
    let dir = write_module_tree(&[(
        "marked.vl",
        concat!(
            "export const fun answer(): i32 { 42 }\n",
            "\n",
            "export const let value: i32 = answer();\n",
            "\n",
            "const fun kept(): i32 { 7 }\n",
        ),
    )]);
    let rows = module_importables(&dir.join("marked.vl"));
    let named = |name: &str| {
        rows.iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
            .exported
            .clone()
    };
    assert_eq!(named("answer"), Visibility::Exported);
    assert_eq!(named("value"), Visibility::Exported);
    // And the marker is not INVENTED: an unmarked `const fun` in the same
    // curated module stays the module's own.
    assert_eq!(named("kept"), Visibility::Private);
    assert!(module_is_curated(&rows));
    let _ = std::fs::remove_dir_all(&dir);

    // The whole way through: another module imports both and the program is
    // clean. A `const let` initialized by an imported `const fun` is the
    // shape `const.md` §9.6 documents, one module over.
    let errors = analyze_package(
        &[
            (
                "a.vl",
                concat!(
                    "export const fun answer(): i32 { 42 }\n",
                    "\n",
                    "export const let value: i32 = answer();\n",
                ),
            ),
            (
                "main.vl",
                concat!(
                    "import pkg::a::{ answer, value };\n",
                    "\n",
                    "fun main() { let _ = answer() + value; }\n",
                ),
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(errors.is_empty(), "`export const` imports: {errors:#?}");
}

#[test]
fn b318_an_unexported_item_still_imports() {
    // Visibility NEVER gates ACCESS (§1): `resolve_import` binds what the path
    // names, exported or not. The release-N posture is a WARNING, and the
    // program compiles.
    let files = &[
        (
            "a.vl",
            "export fun shown(): i32 { 1 }\n\nfun hidden(): i32 { 2 }\n",
        ),
        (
            "main.vl",
            "import pkg::a::hidden;\n\nfun main() { let _ = hidden(); }\n",
        ),
    ];
    let errors = analyze_package(files, "main.vl", Platform::default());
    assert!(
        errors.is_empty(),
        "an unexported item still imports: {errors:#?}"
    );
}

#[test]
fn b318_the_import_steer_skips_a_private_item_of_a_curated_module() {
    // §1: the bit gates the B4 "import it first" steer. A module's private
    // machinery is not something to point at — the author said it is theirs,
    // and an author who needs it anyway writes the reach deliberately rather
    // than being talked into it by a compiler note.
    //
    // The module has to be LOADED for the steer to see it at all, so every leg
    // imports one name from it and then reaches for a second.
    const CURATED: &str = "export fun shown(): i32 { 1 }\n\nexport fun other(): i32 { 3 }\n\nfun hidden(): i32 { 2 }\n";
    let steers = |module: &'static str, reached: &str| -> Vec<String> {
        let entry =
            format!("import pkg::a::shown;\n\nfun main() {{ let _ = shown() + {reached}(); }}\n");
        let entry: &'static str = Box::leak(entry.into_boxed_str());
        analyze_package(
            &[("a.vl", module), ("main.vl", entry)],
            "main.vl",
            Platform::default(),
        )
    };

    let private = steers(CURATED, "hidden");
    assert!(
        private
            .iter()
            .any(|error| error.contains("cannot find 'hidden'")),
        "the name still does not resolve: {private:#?}"
    );
    assert!(
        !private
            .iter()
            .any(|error| error.contains("import it first")),
        "a private item is not steered toward: {private:#?}"
    );
    // The exported sibling still steers, which is what says the filter is the
    // BIT and not a deleted steer.
    let exported = steers(CURATED, "other");
    assert!(
        exported
            .iter()
            .any(|error| error.contains("import it first (`import pkg::a::other;`)")),
        "an exported item still steers: {exported:#?}"
    );
    // And an UNCURATED module steers for everything, exactly as before the bit
    // existed (§8, the rollout's tooling half).
    let uncurated = steers(
        "fun shown(): i32 { 1 }\n\nfun hidden(): i32 { 2 }\n",
        "hidden",
    );
    assert!(
        uncurated
            .iter()
            .any(|error| error.contains("import it first (`import pkg::a::hidden;`)")),
        "an uncurated module offers everything: {uncurated:#?}"
    );
}

/// The exposure exhibit: one curated module whose exported items name a private
/// struct in every signature position B318 §4 lists, plus the body control.
const EXPOSURE_MODULE: &str = "\
struct Hidden {\n\
\tx: i32,\n\
}\n\
\n\
trait Secret {\n\
\tfun mark(self): i32;\n\
}\n\
\n\
export let registry: Hidden = Hidden { x = 0 };\n\
\n\
export fun takes(item: Hidden): i32 { item.x }\n\
\n\
export fun returns(): Hidden { Hidden { x = 1 } }\n\
\n\
export fun generic_return(): List<Hidden> { [] }\n\
\n\
export fun bounded<T: Secret>(item: T): i32 { item.mark() }\n\
\n\
export struct Boxed {\n\
\titem: Hidden,\n\
}\n\
\n\
export enum Holder {\n\
\tOne(Hidden),\n\
}\n\
\n\
export fun body_only(): i32 {\n\
\tlet local = Hidden { x = 2 };\n\
\tlocal.x\n\
}\n\
\n\
export fun reachable(): i32 { 3 }\n";

#[test]
fn b318_the_exposure_warning_covers_every_signature_position() {
    // §4, with the RULED wording on the return row. Seven positions, each with
    // the private type named and the item named, and the BODY control: a
    // private type used inside an exported function's body is exactly the
    // encapsulation the feature exists to permit, and never warns.
    let files = &[
        ("a.vl", EXPOSURE_MODULE),
        (
            "main.vl",
            "import pkg::a::reachable;\n\nfun main() { let _ = reachable(); }\n",
        ),
    ];
    let warnings = analyze_package_warnings(files, "main.vl", Platform::default());
    let says = |needle: &str| {
        assert!(
            warnings.iter().any(|warning| warning.contains(needle)),
            "missing {needle:?} in {warnings:#?}"
        );
    };
    // The RULED sentence, verbatim.
    says(
        "`Hidden` is returned here. `returns` is exported, but `Hidden` is not. \
         A consumer can call `returns` but cannot name the return type.",
    );
    says("`Hidden` is this value's type. `registry` is exported");
    says("`Hidden` is a parameter type here. `takes` is exported");
    says("`Hidden` is a field's type here. `Boxed` is exported");
    says("`Hidden` is a variant's payload here. `Holder` is exported");
    says("`Secret` is a declared bound here. `bounded` is exported");
    // A generic ARGUMENT is reached: `List<Hidden>` names `Hidden`.
    says("`generic_return` is exported");
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("`body_only`")),
        "a private type inside a BODY never warns: {warnings:#?}"
    );
    // One warning per declaration, not one per position.
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning.contains("is exported, but"))
            .count(),
        7,
        "one per exposing declaration: {warnings:#?}"
    );
}

#[test]
fn b318_an_uncurated_module_exposes_nothing() {
    // §8, the rollout's tooling half: a module that has written no marker has
    // made no claim about its surface, so nothing it declares reads as private
    // to the exposure check. Same exhibit with the markers removed from the
    // TYPES' module — here, the whole module uncurated — is silent.
    let files = &[
        (
            "a.vl",
            "struct Hidden {\n\tx: i32,\n}\n\nfun returns(): Hidden { Hidden { x = 1 } }\n\nfun reachable(): i32 { 3 }\n",
        ),
        (
            "main.vl",
            "import pkg::a::reachable;\n\nfun main() { let _ = reachable(); }\n",
        ),
    ];
    let warnings = analyze_package_warnings(files, "main.vl", Platform::default());
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("is exported, but")),
        "an uncurated module exposes nothing: {warnings:#?}"
    );
}

#[test]
fn b318_an_exported_type_in_an_exported_signature_is_silent() {
    // The control that says the check is about the BIT: mark `Hidden` and the
    // warning goes, with nothing else changed.
    let files = &[
        (
            "a.vl",
            "export struct Hidden {\n\tx: i32,\n}\n\nexport fun returns(): Hidden { Hidden { x = 1 } }\n",
        ),
        (
            "main.vl",
            "import pkg::a::returns;\n\nfun main() { let _ = returns().x; }\n",
        ),
    ];
    let warnings = analyze_package_warnings(files, "main.vl", Platform::default());
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("is exported, but")),
        "an exported type in an exported signature is silent: {warnings:#?}"
    );
}

#[test]
fn b318_a_plain_reach_of_a_private_item_warns_and_the_marker_silences_it() {
    // §5 / R1: the warning that makes the default flip non-breaking. The
    // program COMPILES — visibility never gates access — and the message names
    // the marked spelling, which is the one-character edit the quickfix makes.
    const MODULE: &str = "export fun shown(): i32 { 1 }\n\nfun hidden(): i32 { 2 }\n";
    let plain = analyze_package_warnings(
        &[
            ("a.vl", MODULE),
            (
                "main.vl",
                "import pkg::a::hidden;\n\nfun main() { let _ = hidden(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        plain.iter().any(|warning| warning
            == "`pkg::a::hidden` is not exported by `pkg::a`. Importing it anyway is allowed \
                — mark the reach: `import pkg::a::{ #hidden };`"),
        "the plain reach warns: {plain:#?}"
    );
    // Marked: silent. This is the whole point of paying for `#`.
    let marked = analyze_package_warnings(
        &[
            ("a.vl", MODULE),
            (
                "main.vl",
                "import pkg::a::{ #hidden };\n\nfun main() { let _ = hidden(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(marked.is_empty(), "a marked reach is silent: {marked:#?}");
    // Exported: silent, marked or not — except that a marker on an exported
    // item says something that is not true, and gets its own warning.
    let exported = analyze_package_warnings(
        &[
            ("a.vl", MODULE),
            (
                "main.vl",
                "import pkg::a::shown;\n\nfun main() { let _ = shown(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        exported.is_empty(),
        "an exported item is silent: {exported:#?}"
    );
    let redundant = analyze_package_warnings(
        &[
            ("a.vl", MODULE),
            (
                "main.vl",
                "import pkg::a::{ #shown };\n\nfun main() { let _ = shown(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        redundant.iter().any(|warning| warning
            == "`pkg::a` exports `shown`, so the reach marker is redundant — delete the `#`"),
        "a redundant marker warns: {redundant:#?}"
    );
    // `export *;` silences a module wholesale, which is what the codemod writes.
    let wide = analyze_package_warnings(
        &[
            ("a.vl", "export *;\n\nfun hidden(): i32 { 2 }\n"),
            (
                "main.vl",
                "import pkg::a::hidden;\n\nfun main() { let _ = hidden(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(wide.is_empty(), "`export *;` silences a module: {wide:#?}");
    // `export(in mod)` holds ONE item back under it.
    let narrowed = analyze_package_warnings(
        &[
            (
                "a.vl",
                "export *;\n\nexport(in mod) fun hidden(): i32 { 2 }\n",
            ),
            (
                "main.vl",
                "import pkg::a::hidden;\n\nfun main() { let _ = hidden(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        narrowed
            .iter()
            .any(|warning| warning.contains("is not exported by")),
        "`export(in mod)` hides one item under `export *;`: {narrowed:#?}"
    );
    // An ENTRY's own items are imported by nothing, so nothing warns (§10 m):
    // the flip must not make an application's entry noisy.
    let entry = analyze_package_warnings(
        &[(
            "main.vl",
            "fun helper(): i32 { 1 }\n\nfun main() { let _ = helper(); }\n",
        )],
        "main.vl",
        Platform::default(),
    );
    assert!(entry.is_empty(), "an entry is never noisy: {entry:#?}");
    // And a DEPENDENCY's private item is no diagnostic at all (RULED): std's
    // items are unmarked, and reaching one is silent at any release.
    let dependency = analyze_package_warnings(
        &[(
            "main.vl",
            "import std::json::JsonValue;\n\nfun main() { let _: Option<JsonValue> = None; }\n",
        )],
        "main.vl",
        Platform::default(),
    );
    assert!(
        dependency.is_empty(),
        "a dependency's private item is never a diagnostic: {dependency:#?}"
    );
}

#[test]
fn b318_a_qualified_reach_of_a_private_item_warns_too() {
    // §5's other door: `import pkg::a;` then `a::hidden()` reaches a private
    // item with no LEAF to mark, so the message steers to the marked import
    // instead of to a one-character insertion. Measured at 19 sites in the whole
    // estate, so it is narrow — and it is the half a leaf-only warning would
    // leave silently open.
    const MODULE: &str = "export fun shown(): i32 { 1 }\n\nfun hidden(): i32 { 2 }\n";
    let qualified = analyze_package_warnings(
        &[
            ("a.vl", MODULE),
            (
                "main.vl",
                "import pkg::a;\n\nfun main() { let _ = a::hidden(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        qualified.iter().any(|warning| warning
            == "`pkg::a::hidden` is not exported by `pkg::a`, and this path reaches it through \
                the module. The spelling that says so is a marked import: \
                `import pkg::a::{ #hidden };`, and then `hidden` on its own"),
        "a qualified reach warns: {qualified:#?}"
    );
    // The exported sibling, reached the same way, is silent.
    let exported = analyze_package_warnings(
        &[
            ("a.vl", MODULE),
            (
                "main.vl",
                "import pkg::a;\n\nfun main() { let _ = a::shown(); }\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        exported.is_empty(),
        "an exported item is silent: {exported:#?}"
    );
}
/// The P7 module set, with `app.vl`'s body supplied per case.
fn p7_files(app: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "a.vl",
            "struct Thing { x: i32 }\n\nimpl Thing {\n\tfun make(): Thing { Thing { x = 1 } }\n}\n"
                .to_string(),
        ),
        (
            "x.vl",
            "import pkg::a::Thing;\n\nimpl Thing {\n\tfun bump(self): i32 { self.x + 1 }\n}\n"
                .to_string(),
        ),
        ("x/y.vl", "fun y_helper(): i32 { 8 }\n".to_string()),
        ("app.vl", app.to_string()),
    ]
}

fn analyze_p7(app: &str) -> Vec<String> {
    let owned = p7_files(app);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    analyze_package(&files, "app.vl", Platform::default())
}

/// P7, REVERSED by A182 (`import-foundation.md` §8, RULED 2026-11-03): an
/// intermediate module's `impl` no longer arrives with an import that reaches
/// something under it — `x.vl` is a directory body above the leaf `y`, and
/// the statement never named it — so the call is refused, naming the
/// selector that admits the block. Naming `x` admits it (the second half).
#[test]
fn b318_p7s_exhibit_is_no_longer_admitted_by_a_childs_import() {
    let diagnostics = analyze_p7(
        "import pkg::a::Thing;\nimport pkg::x::y::y_helper;\n\n\
         fun main() {\n\tlet _ = Thing::make().bump() + y_helper();\n}\n",
    );
    assert!(
        diagnostics.len() == 1
            && diagnostics[0].contains("`bump` comes from the `impl Thing` block in `pkg::x`")
            && diagnostics[0].ends_with("Import it (`import pkg::x::(impl pkg::a::Thing);`)"),
        "P7's exhibit is refused under the leaf rule: {diagnostics:?}"
    );
    let admitted = analyze_p7(
        "import pkg::a::Thing;\nimport pkg::x::y::y_helper;\nimport pkg::x::(impl pkg::a::Thing);\n\n\
         fun main() {\n\tlet _ = Thing::make().bump() + y_helper();\n}\n",
    );
    assert!(admitted.is_empty(), "naming `x` admits it: {admitted:?}");
}

/// `only` on the statement that carries `x.vl` — the module itself: the name
/// still arrives, and the implementation does not. The refusal names the
/// module and the fix.
#[test]
fn b318_only_declines_the_impls_its_leaf_carries() {
    let diagnostics = analyze_p7(
        "import pkg::a::Thing;\nimport pkg::x::y::y_helper;\nimport pkg::x only;\n\n\
         fun main() {\n\tlet _ = Thing::make().bump() + y_helper();\n}\n",
    );
    assert_eq!(
        diagnostics.len(),
        1,
        "expected exactly the admission refusal: {diagnostics:?}"
    );
    assert!(
        diagnostics[0].contains("'bump' is provided by an `impl` in module `x`")
            && diagnostics[0].contains("imports that module `only`"),
        "unexpected message: {}",
        diagnostics[0]
    );
}

/// `only` subtracts implementations, not NAMES: the same file's own leaf still
/// binds, which is the half that makes the modifier usable at all.
#[test]
fn b318_only_still_binds_the_statements_names() {
    let diagnostics =
        analyze_p7("import pkg::x::y::y_helper only;\n\nfun main() {\n\tlet _ = y_helper();\n}\n");
    assert!(
        diagnostics.is_empty(),
        "`only` dropped a name it should have bound: {diagnostics:?}"
    );
}

/// A selector on the statement that carries the block admits it again — the
/// exhibit `only` refused, spelled back in.
#[test]
fn b318_a_selector_readmits_what_only_declined() {
    let diagnostics = analyze_p7(
        "import pkg::a::Thing;\nimport pkg::x::{ y::y_helper, (impl Thing) };\n\n\
         fun main() {\n\tlet _ = Thing::make().bump() + y_helper();\n}\n",
    );
    assert!(
        diagnostics.is_empty(),
        "the selector should admit `x.vl`'s block: {diagnostics:?}"
    );
}

/// The generic exhibit: one module with a block per element type. A file that
/// selects `(impl Boxed<i32>)` gets the `i32` block and NOT the `str` one —
/// B318's open (b), answered at the receiver's type through
/// `impl_select::subject_applies`.
fn boxed_files(app: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "item.vl",
            "struct Boxed<T> { value: T }\n\n\
             impl Boxed<type T> {\n\tfun make(value: T): Boxed<T> { Boxed { value = value } }\n}\n"
                .to_string(),
        ),
        (
            "ext.vl",
            "import pkg::item::Boxed;\n\n\
             impl Boxed<i32> {\n\tfun tag(self): i32 { 1 }\n}\n\n\
             impl Boxed<str> {\n\tfun tag(self): i32 { 2 }\n\tfun other(self): i32 { 3 }\n}\n"
                .to_string(),
        ),
        ("app.vl", app.to_string()),
    ]
}

fn analyze_boxed(app: &str) -> Vec<String> {
    let owned = boxed_files(app);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    analyze_package(&files, "app.vl", Platform::default())
}

/// `(impl Boxed<i32>)` serves a `Boxed<i32>` receiver and refuses a
/// `Boxed<str>` one in the SAME file.
#[test]
fn b318_a_concrete_selector_serves_its_own_type_only() {
    let served = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<i32>) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1).tag();\n}\n",
    );
    assert!(served.is_empty(), "the i32 block should serve: {served:?}");
    let refused = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<i32>) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(\"a\").tag();\n}\n",
    );
    assert!(
        refused.iter().any(|message| message
            .contains("'tag' is provided by an `impl` in module `ext`")
            && message.contains("`(impl Boxed<i32>)` does not admit it")),
        "the str block should not be admitted: {refused:?}"
    );
}

/// `_` is the placeholder: `(impl Boxed<_>)` admits every block whatever its
/// argument, so both receivers are served in one file. Against a CONCRETE block
/// it is the backward unification that reaches — a constructor-headed subject
/// does not match a hole the other way round.
#[test]
fn b318_the_placeholder_selector_serves_every_argument() {
    let diagnostics = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<_>) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1).tag() + Boxed::make(\"a\").tag();\n}\n",
    );
    assert!(
        diagnostics.is_empty(),
        "`(impl Boxed<_>)` should admit both blocks: {diagnostics:?}"
    );
}

/// `(impl *)` is the whole-module impls-only form: every block the module
/// declares, and no name — the file still has to import `Boxed` itself.
#[test]
fn b318_the_whole_module_selector_admits_every_block() {
    let diagnostics = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl *) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1).tag() + Boxed::make(\"a\").other();\n}\n",
    );
    assert!(
        diagnostics.is_empty(),
        "`(impl *)` should admit every block: {diagnostics:?}"
    );
}

/// A METHOD selector takes one member into the type's namespace for this file
/// and leaves the block's others out.
#[test]
fn b318_a_method_selector_takes_only_the_member_it_names() {
    let taken = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<str>)::tag };\n\n\
         fun main() {\n\tlet _ = Boxed::make(\"a\").tag();\n}\n",
    );
    assert!(taken.is_empty(), "`tag` was selected: {taken:?}");
    let left = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<str>)::tag };\n\n\
         fun main() {\n\tlet _ = Boxed::make(\"a\").other();\n}\n",
    );
    assert!(
        left.iter()
            .any(|message| message.contains("'other' is provided by an `impl`")),
        "`other` was not selected and should be refused: {left:?}"
    );
}

/// RULED: `impl PATH` resolves in the IMPORTER's scope. An alias the file bound
/// itself is a legal subject, and so is the qualified spelling — which is what
/// makes selector resolution a SECOND pass over the file's import list
/// (`visibility.md` §3.6).
#[test]
fn b318_a_selector_resolves_in_the_importers_scope() {
    let aliased = analyze_boxed(
        "import pkg::item::Boxed as B;\nimport pkg::ext::{ (impl B<i32>) };\n\n\
         fun main() {\n\tlet _ = B::make(1).tag();\n}\n",
    );
    assert!(
        aliased.is_empty(),
        "`impl B<i32>` should reach the alias this file bound: {aliased:?}"
    );
    let qualified = analyze_boxed(
        "import pkg::item;\nimport pkg::item::Boxed;\nimport pkg::ext::{ (impl item::Boxed<i32>) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1).tag();\n}\n",
    );
    assert!(
        qualified.is_empty(),
        "the qualified subject should resolve: {qualified:?}"
    );
}

/// The union rule: a module a file ALSO reaches through a statement that
/// claimed nothing keeps today's meaning. `only` on a deeper path does not
/// silently strip the blocks of a module the file imported plainly.
#[test]
fn b318_a_plain_import_of_the_same_module_lifts_the_restriction() {
    let diagnostics = analyze_p7(
        "import pkg::a::Thing;\nimport pkg::x;\nimport pkg::x::y::y_helper only;\n\n\
         fun main() {\n\tlet _ = Thing::make().bump() + y_helper();\n}\n",
    );
    assert!(
        diagnostics.is_empty(),
        "the plain `import pkg::x;` should keep `x.vl`'s block: {diagnostics:?}"
    );
}

/// B318 S4 — a statement whose whole payload is a selector WALKS its path.
///
/// `resolve_import` gained a `bind` flag for this: the walk resolves the
/// module, records each segment's reference and stops one line short of
/// binding a name. Before it, such a statement was never walked at all and the
/// admission pass matched the selector's segments against `canonical_sources`
/// as a file path — a host-dependent string comparison (the Order 35 seal fix
/// 9b22ec36 is the exhibit) that also guessed between two packages of the same
/// shape. The nested path is what the guess could not see: the module is
/// `deep/ext.vl`, and only a walk knows the statement reached it through
/// `deep`.
#[test]
fn b318_a_selector_only_statement_walks_a_nested_path() {
    let diagnostics = analyze_package(
        &[
            (
                "item.vl",
                "export struct Boxed<T> { value: T }\n\n\
                 export impl Boxed<type T> {\n\tfun make(value: T): Boxed<T> { Boxed { value = value } }\n}\n",
            ),
            (
                "deep/ext.vl",
                "import pkg::item::Boxed;\n\n\
                 export impl Boxed<i32> {\n\tfun tag(self): i32 { 1 }\n}\n",
            ),
            (
                "app.vl",
                "import pkg::item::Boxed;\nimport pkg::deep::ext::{ (impl Boxed<i32>) };\n\n\
                 fun main() {\n\tlet _ = Boxed::make(1).tag();\n}\n",
            ),
        ],
        "app.vl",
        Platform::default(),
    );
    assert!(
        diagnostics.is_empty(),
        "a selector under a nested path should admit its block: {diagnostics:?}"
    );
}

/// The same walk's other half: a selector naming a module that does not exist
/// is REFUSED, by the ordinary import miss. The file-name lookup it replaces
/// was silent — it answered `None` and the statement claimed nothing.
#[test]
fn b318_a_selector_only_statement_refuses_a_module_that_is_not_there() {
    let diagnostics = analyze_package(
        &[
            ("item.vl", "export struct Boxed<T> { value: T }\n"),
            (
                "app.vl",
                "import pkg::item::Boxed;\nimport pkg::nowhere::{ (impl Boxed<i32>) };\n\n\
                 fun main() {}\n",
            ),
        ],
        "app.vl",
        Platform::default(),
    );
    assert!(
        diagnostics
            .iter()
            .any(|message| message.contains("cannot find 'nowhere' in the imported path")),
        "the selector's own path should be walked and reported: {diagnostics:?}"
    );
}

/// Writes `files` into a fresh temp package, analyzes `entry` against it and
/// then TRANSFORMS the program — the only way to observe a decision
/// `impl_select::select_member` makes at MONOMORPHIZATION, which is emission's
/// and not analysis's (B318 §3.5). Returns the emitted JavaScript, or the first
/// failure's message.
fn transform_package(
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
) -> Result<String, String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_tx_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    let program = match program {
        Some(program) if errors.is_empty() => program,
        _ => {
            return Err(errors
                .into_iter()
                .map(|error| error.msg)
                .collect::<Vec<_>>()
                .join("; "));
        }
    };
    vilan_core::transform(&program, &vilan_core::options::BuildOptions::default())
        .map_err(|error| error.msg)
}

/// N124's package: an exported `Box`, two traits each carrying a DEFAULT
/// `describe` (`One` answers "one", `Two` answers "two"), one exported
/// `impl Box with ..` per trait in modules of their own, and an entry whose
/// import of `p1` is written per case. Every module is one line so `cargo fmt`
/// cannot leave an indent inside it (AGENTS.md, N123).
fn inherited_default_files(p1_import: &str) -> Vec<(&'static str, String)> {
    vec![
        ("b.vl", "export struct Box { n: i32 }\n".to_string()),
        (
            "t.vl",
            "export trait One {\n\tfun describe(self): str { \"one\" }\n}\n\nexport trait Two {\n\tfun describe(self): str { \"two\" }\n}\n".to_string(),
        ),
        (
            "p1.vl",
            "import pkg::b::Box;\nimport pkg::t::One;\n\nexport impl Box with One {}\n".to_string(),
        ),
        (
            "p2.vl",
            "import pkg::b::Box;\nimport pkg::t::Two;\n\nexport impl Box with Two {}\n".to_string(),
        ),
        (
            "c.vl",
            format!("import pkg::b::Box;\n{p1_import}\n\nfun main() {{\n\tlet _ = Box {{ n = 1 }};\n}}\n"),
        ),
    ]
}

/// What N124's pins read off one analyzed package: the entry file, the `Box`
/// type, and each trait's `describe` default, found by name.
struct InheritedDefaultProgram {
    program: vilan_core::analyzer::Program<'static>,
    entry_file: vilan_core::analyzer::SourceId,
    box_type: vilan_core::type_::TypeId,
    one_default: vilan_core::id::Id,
    two_default: vilan_core::id::Id,
}

fn analyze_inherited_default_package(p1_import: &str) -> InheritedDefaultProgram {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_n124_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in inherited_default_files(p1_import) {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join("c.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(Platform::default()),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    let messages: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    let program = program.unwrap_or_else(|| panic!("no program: {messages:#?}"));
    assert!(messages.is_empty(), "{messages:#?}");
    let main = program
        .functions
        .values()
        .find(|function| function.name == "main")
        .expect("the entry's `main`")
        .id;
    let entry_file = program.source_of(main).expect("`main` has a file");
    let box_id = program
        .structs
        .values()
        .find(|declared| declared.name == "Box")
        .expect("`Box`")
        .id;
    let box_type = program
        .type_id_to_type_map
        .iter()
        .find(|(_, type_)| {
            matches!(type_, vilan_core::type_::Type::Struct(id, arguments) if *id == box_id && arguments.is_empty())
        })
        .expect("`Box` is interned")
        .0;
    let default_of = |trait_name: &str| {
        let trait_id = program
            .traits
            .values()
            .find(|declared| declared.name == trait_name)
            .unwrap_or_else(|| panic!("trait `{trait_name}`"))
            .id;
        vilan_core::mono::trait_default_member(&program, trait_id, "describe")
            .unwrap_or_else(|| panic!("`{trait_name}::describe` has a default"))
    };
    let one_default = default_of("One");
    let two_default = default_of("Two");
    InheritedDefaultProgram {
        program,
        entry_file,
        box_type,
        one_default,
        two_default,
    }
}

/// N124 — F26's impl-ADMISSION parameter on the SHARED inherited-default
/// lookup (`mono::resolve_inherited_default`, which both emitters call): asked
/// on behalf of a file whose `only` import DECLINES `p1`'s blocks, `Box`
/// inherits no `describe` — while the same question asked with no file (the
/// native emitter's `None`, "every impl in the program") answers `One`'s
/// default. The control beside it: a plain import of `p1` admits the block and
/// the file-scoped answer is `One`'s default too.
///
/// Red with the parameter planted out of the shared lookup (`resolve_inherited_default`
/// passing `None` to `applying_trait_ids`): the declined file answers `One`'s
/// default. NOT red with `None` planted at the JavaScript emitter's call site:
/// since B401 the analyzer's own lookup reads the file's admission too, so a
/// call under the declining import is refused before emission, and a call
/// with one block admitted already resolves to that block's default — the
/// `b401_*` pins below hold the analyzer's half.
#[test]
fn n124_the_shared_inherited_default_lookup_answers_under_the_asking_files_imports() {
    let declined = analyze_inherited_default_package("import pkg::p1 only;\nimport pkg::p2 only;");
    assert_eq!(
        vilan_core::mono::resolve_inherited_default(
            &declined.program,
            Some(declined.entry_file),
            declined.box_type,
            "describe",
        ),
        None,
        "a file that declines every block inherits no default through them"
    );
    let unscoped = vilan_core::mono::resolve_inherited_default(
        &declined.program,
        None,
        declined.box_type,
        "describe",
    );
    assert!(
        unscoped == Some(declined.one_default) || unscoped == Some(declined.two_default),
        "with no file, every impl is admitted and a default is inherited: {unscoped:?}"
    );

    let one_only = analyze_inherited_default_package("import pkg::p1;\nimport pkg::p2 only;");
    assert_eq!(
        vilan_core::mono::resolve_inherited_default(
            &one_only.program,
            Some(one_only.entry_file),
            one_only.box_type,
            "describe",
        ),
        Some(one_only.one_default),
        "the admitted block's trait answers, and the declined one's does not"
    );

    let two_only = analyze_inherited_default_package("import pkg::p1 only;\nimport pkg::p2;");
    assert_eq!(
        vilan_core::mono::resolve_inherited_default(
            &two_only.program,
            Some(two_only.entry_file),
            two_only.box_type,
            "describe",
        ),
        Some(two_only.two_default),
        "and the other way round: the answer follows the file's imports, not declaration order"
    );
}

/// The §3.5 exhibit's modules, with `a.vl`'s and the entry's selector supplied
/// per case. A generic body in `a.vl` calls `value.tag()` through a bound; the
/// two blocks that answer it live in `ext.vl`, one per element type.
fn monomorphization_files(a_selector: &str, entry_selector: &str) -> Vec<(&'static str, String)> {
    vec![
        ("t.vl", "export trait Tagged {\n\tfun tag(self): i32;\n}\n".to_string()),
        (
            "item.vl",
            "export struct Boxed<T> { value: T }\n\n\
             export impl Boxed<type T> {\n\tfun make(value: T): Boxed<T> { Boxed { value = value } }\n}\n"
                .to_string(),
        ),
        (
            "ext.vl",
            "import pkg::item::Boxed;\nimport pkg::t::Tagged;\n\n\
             export impl Boxed<i32> with Tagged {\n\tfun tag(self): i32 { 1 }\n}\n\n\
             export impl Boxed<str> with Tagged {\n\tfun tag(self): i32 { 2 }\n}\n"
                .to_string(),
        ),
        (
            "a.vl",
            format!(
                "import pkg::t::Tagged;\nimport pkg::item::Boxed;\nimport pkg::ext::{{ (impl {a_selector}) }};\n\n\
                 export fun label<type T: Tagged>(value: T): i32 {{ value.tag() }}\n"
            ),
        ),
        (
            "c.vl",
            format!(
                "import pkg::a::label;\nimport pkg::item::Boxed;\nimport pkg::ext::{{ (impl {entry_selector}) }};\n\n\
                 fun main() {{\n\tlet _ = label(Boxed::make(\"a\"));\n}}\n"
            ),
        ),
    ]
}

fn transform_monomorphization(a_selector: &str, entry_selector: &str) -> Result<String, String> {
    let owned = monomorphization_files(a_selector, entry_selector);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    transform_package(&files, "c.vl", Platform::default())
}

/// B318 S4, `visibility.md` §3.5 — **the file a monomorphized body resolves
/// under is the file the body was DECLARED in, not the file that instantiated
/// it.** THE PIN THAT FAILS IF ANYONE IMPLEMENTS "the instantiating file's
/// set".
///
/// `a.vl` admits only `ext.vl`'s `Boxed<i32>` block; the entry admits only its
/// `Boxed<str>` block and instantiates `a.vl`'s generic `label` at
/// `Boxed<str>`. Under the declaring file's set the body finds no `tag` it may
/// take and emission refuses; under the instantiating file's set it would
/// quietly emit `ext.vl`'s `str` block — one source text meaning two different
/// things in two callers, which is `prelude.md` §7's rule ("a consumer cannot
/// change what a dependency's source means") read backwards.
#[test]
fn b318_a_monomorphized_body_resolves_under_the_file_that_declared_it() {
    let refused = transform_monomorphization("Boxed<i32>", "Boxed<str>")
        .expect_err("the entry's own selector must not answer `a.vl`'s body");
    assert!(
        refused.contains("'tag' is provided by an `impl` in module `ext`")
            && refused.contains("module `a` does not admit it")
            && refused.contains("resolves under the file it was DECLARED in"),
        "the refusal should name the member, the declaring module and the rule: {refused}"
    );
    // The control, one character apart: widen `a.vl`'s own selector and the
    // same instantiation emits. Nothing about the entry changed.
    let emitted = transform_monomorphization("Boxed<_>", "Boxed<str>")
        .expect("`a.vl` admitting both blocks resolves its own body");
    assert!(
        emitted.contains("function"),
        "expected an emitted program: {emitted}"
    );
}

/// B279's consumer list, re-asserted under B318 S4's file filter.
///
/// `candidates_of` is NAME-keyed and program-wide — the over-approximation
/// whose consumers B279 swept — and S4 gives it a FILE. Two claims hold the
/// change honest, and they are the two directions a mistake could go.
///
/// **It narrows only where a file said so.** A file that wrote neither `only`
/// nor a selector gets the list it always got, byte for byte, which is what
/// makes the slice additive over an estate that writes neither.
///
/// **Where a file did say so, it narrows and does not widen.** The restricting
/// file's list is a SUBSET of the program-wide one: the filter can only
/// subtract, so every consumer that reads an edge as a DEMAND or as a REFUSAL
/// keeps its direction — the candidate it loses is one that file cannot reach.
#[test]
fn b279_the_file_filter_narrows_the_candidate_list_and_never_widens_it() {
    use vilan_core::dispatch_refine::candidates_of;

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_b279_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let files = [
        ("t.vl", "export trait Tagged {\n\tfun tag(self): i32;\n}\n"),
        (
            "item.vl",
            "export struct Boxed<T> { value: T }\n\n\
             export impl Boxed<type T> {\n\tfun make(value: T): Boxed<T> { Boxed { value = value } }\n}\n",
        ),
        (
            "ext.vl",
            "import pkg::item::Boxed;\nimport pkg::t::Tagged;\n\n\
             export impl Boxed<i32> with Tagged {\n\tfun tag(self): i32 { 1 }\n}\n\n\
             export impl Boxed<str> with Tagged {\n\tfun tag(self): i32 { 2 }\n}\n",
        ),
        (
            "open.vl",
            "import pkg::t::Tagged;\nimport pkg::item::Boxed;\nimport pkg::ext;\n\n\
             export fun open_label<type T: Tagged>(value: T): i32 { value.tag() }\n",
        ),
        (
            "narrow.vl",
            "import pkg::t::Tagged;\nimport pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<i32>) };\n\n\
             export fun narrow_label<type T: Tagged>(value: T): i32 { value.tag() }\n",
        ),
        (
            "app.vl",
            "import pkg::open::open_label;\nimport pkg::narrow::narrow_label;\nimport pkg::item::Boxed;\n\n\
             fun main() {\n\tlet _ = open_label(Boxed::make(1)) + narrow_label(Boxed::make(1));\n}\n",
        ),
    ];
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join("app.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(Platform::default()),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    let program = program.expect("the package analyzes");
    assert!(errors.is_empty(), "the exhibit should be clean: {errors:?}");

    // The two files, found by the function each one declares.
    let file_of = |name: &str| {
        let (id, _) = program
            .functions
            .iter()
            .find(|(_, function)| function.name == name)
            .expect("the function is declared");
        program.source_of(*id).expect("it has a file")
    };
    let program_wide = candidates_of(&program, None, "tag");
    assert_eq!(
        program_wide.len(),
        2,
        "the name-keyed list should hold both of `ext.vl`'s overrides"
    );
    assert_eq!(
        candidates_of(&program, Some(file_of("open_label")), "tag"),
        program_wide,
        "a file that restricts nothing must get the list it always got"
    );
    let narrowed = candidates_of(&program, Some(file_of("narrow_label")), "tag");
    assert_eq!(
        narrowed.len(),
        1,
        "the selector admits one of the two blocks: {narrowed:?}"
    );
    assert!(
        narrowed.iter().all(|id| program_wide.contains(id)),
        "the filter must SUBTRACT: {narrowed:?} vs {program_wide:?}"
    );
}

/// The P8 module set — two modules each declaring `impl Thing { fun tag }` —
/// with the entry's body supplied per case.
fn p8_files(app: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "a.vl",
            "export struct Thing { x: i32 }\n\n\
             export impl Thing {\n\tfun make(): Thing { Thing { x = 1 } }\n}\n"
                .to_string(),
        ),
        (
            "x.vl",
            "import pkg::a::Thing;\n\nexport impl Thing {\n\tfun tag(self): i32 { 1 }\n}\n"
                .to_string(),
        ),
        (
            "z.vl",
            "import pkg::a::Thing;\n\nexport impl Thing {\n\tfun tag(self): i32 { 2 }\n}\n"
                .to_string(),
        ),
        ("app.vl", app.to_string()),
    ]
}

fn analyze_p8(app: &str) -> Vec<String> {
    let owned = p8_files(app);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    analyze_package(&files, "app.vl", Platform::default())
}

/// B318 S4, `visibility.md` §3.2 — P8's pair is refused at the SECOND IMPORT of
/// the file that takes both, with the selector named as the fix.
///
/// It used to be refused at the second DECLARATION, which made two independent
/// packages that each extend one type mutually uninstallable: neither module is
/// wrong, and neither author can see the other's. The refusal belongs where the
/// fix is spellable.
#[test]
fn b318_p8s_pair_is_refused_at_the_second_import() {
    let diagnostics = analyze_p8(
        "import pkg::a::Thing;\nimport pkg::x;\nimport pkg::z;\n\n\
         fun main() {\n\tlet _ = Thing::make().tag();\n}\n",
    );
    assert!(
        diagnostics.iter().any(|message| message
            .contains("'tag' is already defined for 'Thing' by module 'x'")
            && message.contains("which this file also imports; a file may take only one")
            && message
                .contains("Select one — `import z::{ (impl Thing)::tag };` — or drop an import")),
        "expected the import-site refusal naming the selector: {diagnostics:?}"
    );
}

/// Each module imported ALONE is clean — the property the declaration-site rule
/// could not have, since it saw whatever the program happened to load.
#[test]
fn b318_each_colliding_module_imported_alone_is_clean() {
    for module in ["x", "z"] {
        let diagnostics = analyze_p8(&format!(
            "import pkg::a::Thing;\nimport pkg::{module};\n\n\
             fun main() {{\n\tlet _ = Thing::make().tag();\n}}\n"
        ));
        assert!(
            diagnostics.is_empty(),
            "`{module}` alone should be clean: {diagnostics:?}"
        );
    }
}

/// And a SELECTOR resolves the pair in the file that wants both modules: the
/// file takes `z`'s names and only `x`'s implementation.
#[test]
fn b318_a_selector_resolves_the_imported_pair() {
    let diagnostics = analyze_p8(
        "import pkg::a::Thing;\nimport pkg::x;\nimport pkg::z only;\n\n\
         fun main() {\n\tlet _ = Thing::make().tag();\n}\n",
    );
    assert!(
        diagnostics.is_empty(),
        "`only` on one of the two should resolve the pair: {diagnostics:?}"
    );
}

/// The same-module case STAYS at the declaration (`visibility.md` §10 (i)): no
/// import can separate two blocks of one file, so there is nothing an import
/// site could say.
#[test]
fn b318_two_blocks_of_one_module_are_still_refused_at_the_declaration() {
    let diagnostics = analyze_package(
        &[
            (
                "a.vl",
                "export struct Thing { x: i32 }\n\n\
                 export impl Thing {\n\tfun tag(self): i32 { 1 }\n}\n\n\
                 export impl Thing {\n\tfun tag(self): i32 { 2 }\n}\n",
            ),
            ("app.vl", "import pkg::a::Thing;\n\nfun main() {}\n"),
        ],
        "app.vl",
        Platform::default(),
    );
    assert!(
        diagnostics.iter().any(
            |message| message.contains("'tag' is already defined for 'Thing'")
                && message.contains("remove or rename this one")
        ),
        "one module declaring a name twice is still a declaration-site error: {diagnostics:?}"
    );
}

/// The B74 geometry under the import-site rule: the file declares one block
/// ITSELF and imports the other. There is one import, so that is where the
/// refusal sits — and the note points at the declaration the file wrote, which
/// is the sentence the duplicate family has always shown.
#[test]
fn b318_a_files_own_block_colliding_with_an_imported_one_is_refused_at_the_import() {
    let diagnostics = analyze_package(
        &[
            (
                "shape.vl",
                "export struct Bag { n: i32 }\n\nexport impl Bag {\n\tfun new(): Bag { Bag { n = 1 } }\n}\n",
            ),
            (
                "app.vl",
                "import pkg::shape::Bag;\n\nimpl Bag {\n\tfun new(): Bag { Bag { n = 2 } }\n}\n\n\
                 fun main() { let _ = Bag::new(); }\n",
            ),
        ],
        "app.vl",
        Platform::default(),
    );
    assert!(
        diagnostics.iter().any(|message| message
            .contains("'new' is already defined for 'Bag' by module 'shape'")
            && message.contains("`import shape::{ (impl Bag)::new };`")),
        "expected the import-site refusal naming `shape`: {diagnostics:?}"
    );
}

/// B456 (RULED 2026-09-29, door (b)): the concrete block and the blanket in
/// two modules are RANKED, not refused, and the answer does not depend on
/// which module loads first (`alpha` before `omega`) or which the file
/// imports first — the concrete member at a concrete receiver, the blanket's
/// for another `Read` type.
fn b456_files(concrete: &str, blanket: &str, app: &str) -> Vec<(String, String)> {
    vec![
        (
            "read.vl".to_string(),
            "export trait Read<T> {\n\tfun get(self): T;\n}\n\n\
             export struct Cell<T> {\n\tvalue: T,\n}\n\n\
             export impl Cell<type T> with Read<T> {\n\tfun get(self): T {\n\t\tself.value\n\t}\n}\n\n\
             export struct Boxed<T> {\n\tvalue: T,\n}\n\n\
             export impl Boxed<type T> with Read<T> {\n\tfun get(self): T {\n\t\tself.value\n\t}\n}\n"
                .to_string(),
        ),
        (
            format!("{concrete}.vl"),
            "import pkg::read::Cell;\n\n\
             export impl Cell<type T> {\n\tfun peek(self): str {\n\t\t\"concrete\"\n\t}\n}\n"
                .to_string(),
        ),
        (
            format!("{blanket}.vl"),
            "import pkg::read::Read;\n\n\
             export impl type S: Read<type T> {\n\tfun peek(self): str {\n\t\t\"blanket\"\n\t}\n}\n"
                .to_string(),
        ),
        ("app.vl".to_string(), app.to_string()),
    ]
}

#[test]
fn b456_the_cross_module_pair_is_ranked_in_every_order() {
    for (concrete, blanket) in [("alpha", "omega"), ("omega", "alpha")] {
        for concrete_first in [true, false] {
            let (first, second) = match concrete_first {
                true => (concrete, blanket),
                false => (blanket, concrete),
            };
            let app = format!(
                "import pkg::read::{{ Cell, Boxed }};\nimport pkg::{first};\nimport pkg::{second};\n\n\
                 fun main() {{\n\tprint(Cell {{ value = 1 }}.peek());\n\tprint(Boxed {{ value = 2 }}.peek());\n}}\n"
            );
            let owned = b456_files(concrete, blanket, &app);
            let files: Vec<(&str, &str)> = owned
                .iter()
                .map(|(name, body)| (name.as_str(), body.as_str()))
                .collect();
            let diagnostics = analyze_package(&files, "app.vl", Platform::default());
            assert!(
                diagnostics.is_empty(),
                "concrete `{concrete}`, blanket `{blanket}`, `{first}` imported first: {diagnostics:?}"
            );
            let output = run_package(&files, "app.vl");
            assert_eq!(
                output, "concrete\nblanket\n",
                "concrete `{concrete}`, blanket `{blanket}`, `{first}` imported first"
            );
        }
    }
}

/// The `export impl` exhibit: a CURATED module (it exports its struct) whose
/// extension block carries no marker, and a consumer that reaches it plainly,
/// with `#(impl T)`, or not at all. The subject lives in its own module so the
/// consumer can name the type without naming the extension.
fn export_impl_files(app: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "item.vl",
            "export struct Thing { x: i32 }\n\n\
             export impl Thing {\n\tfun make(): Thing { Thing { x = 1 } }\n}\n"
                .to_string(),
        ),
        (
            "ext.vl",
            "import pkg::item::Thing;\n\nexport fun anchor(): i32 { 0 }\n\n\
             impl Thing {\n\tfun tag(self): i32 { self.x + 1 }\n}\n"
                .to_string(),
        ),
        ("app.vl", app.to_string()),
    ]
}

fn analyze_export_impl(app: &str) -> Vec<String> {
    let owned = export_impl_files(app);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    analyze_package(&files, "app.vl", Platform::default())
}

/// B318 S4, RULED 2026-09-13 — `export` on an `impl` means what it means on
/// every other declaration: a block a consumer cannot SEE contributes NO
/// methods to it. `ext.vl` is curated (it exports `anchor`) and its block is
/// not marked, so a file that imports `ext` plainly gets the name and not the
/// implementation.
#[test]
fn b318_an_unexported_impl_is_hidden_from_a_consumer_that_did_not_reach_it() {
    let diagnostics = analyze_export_impl(
        "import pkg::item::Thing;\nimport pkg::ext::anchor;\n\n\
         fun main() {\n\tlet _ = Thing::make().tag() + anchor();\n}\n",
    );
    assert!(
        diagnostics.iter().any(|message| message
            .contains("'tag' is provided by an `impl` in module `ext` that `ext` does not export")
            && message.contains("`import ext::{ #(impl Thing) };`")),
        "an unexported block should contribute no methods: {diagnostics:?}"
    );
}

/// And `#(impl T)` is the reach — the only one (`#` on the impl selector, built
/// at the `at_impl_selector` seam on `Token::Hash`).
#[test]
fn b318_the_marked_selector_admits_an_unexported_impl() {
    let diagnostics = analyze_export_impl(
        "import pkg::item::Thing;\nimport pkg::ext::{ anchor, #(impl Thing) };\n\n\
         fun main() {\n\tlet _ = Thing::make().tag() + anchor();\n}\n",
    );
    assert!(
        diagnostics.is_empty(),
        "`#(impl Thing)` should admit the block: {diagnostics:?}"
    );
}

/// An UNMARKED selector is not a reach: it says which of the blocks a file can
/// see it takes, and an invisible block is not one of them.
#[test]
fn b318_an_unmarked_selector_does_not_reach_an_unexported_impl() {
    let diagnostics = analyze_export_impl(
        "import pkg::item::Thing;\nimport pkg::ext::{ anchor, (impl Thing) };\n\n\
         fun main() {\n\tlet _ = Thing::make().tag() + anchor();\n}\n",
    );
    assert!(
        diagnostics.iter().any(|message| message
            .contains("'tag' is provided by an `impl` in module `ext` that `ext` does not export")),
        "an unmarked selector should not reach past the export gate: {diagnostics:?}"
    );
}

/// The uncurated-module exemption, UNCHANGED (`visibility.md` §14): a module
/// with no marker at all offers everything, so the estate — which has not
/// curated — loses nothing. Same program, `ext.vl` with its `export` removed.
#[test]
fn b318_an_uncurated_module_still_offers_every_impl() {
    let diagnostics = analyze_package(
        &[
            (
                "item.vl",
                "export struct Thing { x: i32 }\n\n\
                 export impl Thing {\n\tfun make(): Thing { Thing { x = 1 } }\n}\n",
            ),
            (
                "ext.vl",
                "import pkg::item::Thing;\n\nfun anchor(): i32 { 0 }\n\n\
                 impl Thing {\n\tfun tag(self): i32 { self.x + 1 }\n}\n",
            ),
            (
                "app.vl",
                "import pkg::item::Thing;\nimport pkg::ext::anchor;\n\n\
                 fun main() {\n\tlet _ = Thing::make().tag() + anchor();\n}\n",
            ),
        ],
        "app.vl",
        Platform::default(),
    );
    assert!(
        diagnostics.is_empty(),
        "an uncurated module offers everything: {diagnostics:?}"
    );
}

/// E178 — the `Program` surface vilan-ide's fourth completion consumer reads,
/// held to `module_importables`' answer.
///
/// `auto_import_completions` runs OUTSIDE `owned_modules::collecting()`, so
/// asking `module_importables` there parses every open buffer into the
/// process-global cache once per keystroke. The analyzer has already decided
/// this while walking, and `Program::exported_entities` / `curated_modules`
/// carry the decision instead. The pin is the AGREEMENT: for a curated module
/// and an uncurated one, the predicate the two fields spell —
/// `exported_entities.contains(id) || !curated_modules.contains(scope)` —
/// answers what the row's own bit says.
#[test]
fn e178_the_program_visibility_fields_agree_with_module_importables() {
    use vilan_core::analyzer::module_importables;

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_e178_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let files = [
        (
            "curated.vl",
            "export fun shown(): i32 { 1 }\n\nfun hidden(): i32 { 2 }\n",
        ),
        ("wide.vl", "export *;\n\nfun opened(): i32 { 3 }\n"),
        ("plain.vl", "fun offered(): i32 { 4 }\n"),
        (
            "app.vl",
            "import pkg::curated::shown;\nimport pkg::wide::opened;\nimport pkg::plain::offered;\n\n\
             fun main() {\n\tlet _ = shown() + opened() + offered();\n}\n",
        ),
    ];
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join("app.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, _errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(Platform::default()),
        &Workspace::default(),
    );
    let program = program.expect("the package analyzes");

    // Asked the way `AutoImportOrder::build` asks it: walk each module's BODY
    // SCOPE, which is the handle that consumer already holds, and read the name
    // out of it.
    let offered = |module_name: &str, name: &str| -> bool {
        let (_, module) = program
            .modules
            .iter()
            .find(|(_, module)| module.name == module_name)
            .unwrap_or_else(|| panic!("no module {module_name}"));
        let scope = program
            .scopes
            .get(&module.body.1)
            .unwrap_or_else(|| panic!("no scope for {module_name}"));
        let id = scope
            .name_to_id_map
            .get(name)
            .unwrap_or_else(|| panic!("no `{name}` in {module_name}"));
        program.exported_entities.contains(id) || !program.curated_modules.contains(&module.body.1)
    };
    for (module, name, expected) in [
        ("curated", "shown", true),
        ("curated", "hidden", false),
        ("wide", "opened", true),
        ("plain", "offered", true),
    ] {
        let rows = module_importables(&dir.join(format!("{module}.vl")));
        let row = rows
            .iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"));
        let by_source =
            row.exported.is_exported() || !vilan_core::analyzer::module_is_curated(&rows);
        assert_eq!(
            by_source, expected,
            "`module_importables` should offer `{name}`: {expected}"
        );
        assert_eq!(
            offered(module, name),
            expected,
            "`Program`'s answer for `{name}` must match `module_importables`'"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// B330's pair across two modules, with `app.vl`'s import list supplied per
/// case: two blankets over one trait, bounded differently, each declaring
/// `peek`, and a receiver that satisfies both.
fn b330_files(app: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "base.vl",
            "import std::debug::Debug;\n\n\
             export trait Read<T> {\n\tfun get(self): T;\n}\n\n\
             export trait Tagged {\n\tfun tag(self): str;\n}\n\n\
             export struct Cell<T> { value: T }\n\n\
             export impl Cell<type T> with Read<T> {\n\tfun get(self): T { self.value }\n}\n\n\
             export struct Both { n: i32 }\n\n\
             export impl Both with Tagged {\n\tfun tag(self): str { \"both\" }\n}\n\n\
             export impl Both with Debug {\n\tfun debug(self): str { \"Both\" }\n}\n"
                .to_string(),
        ),
        (
            "debugside.vl",
            "import std::debug::Debug;\nimport pkg::base::Read;\n\n\
             export impl type S: Read<type I: Debug> {\n\tfun peek(self): str { \"debug side\" }\n}\n"
                .to_string(),
        ),
        (
            "tagside.vl",
            "import pkg::base::{ Read, Tagged };\n\n\
             export impl type O: Read<type J: Tagged> {\n\tfun peek(self): str { \"tagged side\" }\n}\n"
                .to_string(),
        ),
        ("app.vl", app.to_string()),
    ]
}

fn analyze_b330(app: &str) -> Vec<String> {
    let owned = b330_files(app);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    analyze_package(&files, "app.vl", Platform::default())
}

/// B330 across modules, under B318 S4's filter: the file that imports BOTH
/// blankets is refused at the call, with the SELECTOR named as the fix — and
/// the file that took one of them is clean, because choosing is the fix.
#[test]
fn b330_the_cross_module_pair_is_refused_under_the_filter_with_the_selector_named() {
    let both = analyze_b330(
        "import std::debug::Debug;\nimport pkg::base::{ Cell, Both };\n\
         import pkg::debugside;\nimport pkg::tagside;\n\n\
         fun main() {\n\tlet cell: Cell<Both> = Cell { value = Both { n = 1 } };\n\
         \tlet _ = cell.peek();\n}\n",
    );
    assert!(
        both.iter().any(|message| message
            .contains("this receiver satisfies the bounds of TWO blanket `impl` blocks")
            && message.contains("select one at the import — `import")
            && message.contains(")::peek };`")),
        "expected the call-site refusal naming the selector: {both:?}"
    );
    let chosen = analyze_b330(
        "import std::debug::Debug;\nimport pkg::base::{ Cell, Both };\n\
         import pkg::debugside;\nimport pkg::tagside only;\n\n\
         fun main() {\n\tlet cell: Cell<Both> = Cell { value = Both { n = 1 } };\n\
         \tlet _ = cell.peek();\n}\n",
    );
    assert!(
        chosen.is_empty(),
        "a file that took one of the two has already chosen: {chosen:?}"
    );
}

/// B338 — a selector that admits NO implementation is a row at the IMPORT.
///
/// `import a::{ (impl Nothing) }` is almost certainly a typo, and it used to be
/// silent: the mistake surfaced later, as the admission refusal at the first
/// call that wanted the block, in a message about a member rather than about
/// the selector that dropped it.
#[test]
fn b338_a_selector_that_admits_no_impl_is_a_row_at_the_import() {
    let missed = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl i32) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1);\n}\n",
    );
    assert!(
        missed.iter().any(|message| message
            .contains("no `impl` this statement carries has a subject `i32` admits")
            && message.contains("`(impl *)` admits every block they declare")),
        "a selector admitting nothing should be reported at the import: {missed:?}"
    );
    // The `(impl *)` control: the whole-module form admits every block the
    // statement carries, so it never earns this row.
    let control = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl *) };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1).tag();\n}\n",
    );
    assert!(control.is_empty(), "`(impl *)` admits: {control:?}");
}

/// The other shape: the subject reaches a block, and the `::` tail names a
/// member that block does not declare.
#[test]
fn b338_a_method_selector_naming_no_member_is_reported_too() {
    let missed = analyze_boxed(
        "import pkg::item::Boxed;\nimport pkg::ext::{ (impl Boxed<i32>)::nowhere };\n\n\
         fun main() {\n\tlet _ = Boxed::make(1);\n}\n",
    );
    assert!(
        missed.iter().any(|message| message
            .contains("no `impl Boxed<i32>` this statement carries declares `nowhere`")),
        "a method selector naming nothing should be reported: {missed:?}"
    );
}

/// B336 — `export(in <general PATH>)` is ENFORCED.
///
/// S1 shipped the form parsing, storing, formatting and reprinting, and
/// ADMITTING: `mod` and `pkg` are answerable from the walk, a general path is a
/// question about file PATHS, and those live on `Program`. The two arms the
/// item names: reached from `pkg::b` it warns, reached from `pkg::a::c` it is
/// silent.
#[test]
fn b336_a_general_export_scope_narrows_to_its_own_subtree() {
    let files = &[
        ("a/thing.vl", "export(in pkg::a) fun inside(): i32 { 1 }\n"),
        (
            "a/c.vl",
            "import pkg::a::thing::inside;\n\nexport fun near(): i32 { inside() }\n",
        ),
        (
            "b.vl",
            "import pkg::a::thing::inside;\n\nexport fun far(): i32 { inside() }\n",
        ),
        (
            "app.vl",
            "import pkg::a::c::near;\nimport pkg::b::far;\n\nfun main() { let _ = near() + far(); }\n",
        ),
    ];
    let warnings = analyze_package_warnings(files, "app.vl", Platform::default());
    let scoped: Vec<&String> = warnings
        .iter()
        .filter(|message| message.contains("is exported only into `pkg::a`"))
        .collect();
    assert_eq!(
        scoped.len(),
        1,
        "exactly the outside reach should warn: {warnings:?}"
    );
    assert!(
        scoped[0].contains("`pkg::a::thing::inside` is exported only into `pkg::a`")
            && scoped[0].contains("this file is outside it"),
        "unexpected wording: {}",
        scoped[0]
    );
}

/// B335 — `source_of` on a module that owns BOTH a file and a directory answers
/// the module's own file, not the importer's.
///
/// `x.vl` beside `x/y.vl` is legal (the flat file is `x`'s body; the directory
/// holds its children), and the loader reaches `x` twice: once as the parent
/// NAMESPACE of `x::y`, which mints an entity with a one-id range attributed to
/// the entry because a namespace has no file, and once as a real body, which
/// adopted that entity and pushed a SECOND range for the same id. `source_of`
/// takes the first range containing an id, so it kept answering the entry — and
/// `import_module_is_used` (E168/E169) asks exactly that, which is why Organize
/// Imports was probably wrong for such a module.
#[test]
fn b335_a_module_owning_a_file_and_a_directory_reports_its_own_file() {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_modres_b335_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in [
        ("x.vl", "export fun body(): i32 { 1 }\n"),
        ("x/y.vl", "export fun child(): i32 { 2 }\n"),
        (
            "app.vl",
            "import pkg::x;\nimport pkg::x::y;\n\nfun main() { let _ = x::body() + y::child(); }\n",
        ),
    ] {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join("app.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(Platform::default()),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    let program = program.expect("the package analyzes");
    assert!(errors.is_empty(), "the exhibit should be clean: {errors:?}");

    let (module_id, _) = program
        .modules
        .iter()
        .find(|(_, module)| module.name == "x")
        .expect("`x` is a module");
    let source = program
        .source_of(*module_id)
        .expect("the module entity has a file");
    let path = &program.sources[source.0 as usize];
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("x.vl"),
        "`source_of` on `x` should answer `x.vl`, not the importer: {path:?}"
    );
    // And the ranges stay disjoint, which is what keeps `source_lookup` on its
    // binary search rather than M27's linear scan.
    let mut ranges: Vec<(u32, u32)> = program
        .source_ranges
        .iter()
        .map(|range| (range.start, range.end))
        .collect();
    ranges.sort();
    assert!(
        ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "a duplicate one-id range would demote `source_lookup`"
    );
}

/// The process CPU this process has burned, in milliseconds — every thread's,
/// summed, read off `/proc/self/stat`'s `utime`/`stime` (fields 14 and 15).
///
/// Wall is not an instrument on this tree's box: the number below is taken
/// beside other lanes and the load average swings by an order of magnitude
/// between runs. `None` where the file is not there (every non-Linux host), and
/// the measurement that reads it then DECLINES rather than reporting a wall
/// number wearing a CPU label (M15). The same reader `base_cache.rs` carries,
/// for the same reason; the two test binaries share no code.
#[cfg(target_os = "linux")]
fn process_cpu_ms() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    // `sysconf(_SC_CLK_TCK)` is 100 on every Linux this runs on; the value is
    // fixed in the kernel ABI (USER_HZ), not a tunable.
    Some((utime + stime) as f64 * 10.0)
}

#[cfg(target_os = "linux")]
fn loadavg_1m() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| text.split_whitespace().next().map(str::to_string))
        .unwrap_or_else(|| "?".to_string())
}

/// M75's subject: two modules extending one type, `members` inherent members
/// each — the same names when `colliding`, disjoint ones when not — and an
/// entry carrying `statements` further import statements that have nothing to
/// do with either. The two legs differ in NOTHING else: same files, same
/// statement count, same impl count, same member count, so the CPU between
/// them is what a banked collision costs.
#[cfg(target_os = "linux")]
fn m75_files(colliding: bool, members: usize, statements: usize) -> Vec<(String, String)> {
    let block = |prefix: &str| {
        let mut body = String::from("import pkg::a::Thing;\n\nexport impl Thing {\n");
        for index in 0..members {
            body.push_str(&format!("\tfun {prefix}{index}(self): i32 {{ {index} }}\n"));
        }
        body.push_str("}\n");
        body
    };
    let mut filler = String::new();
    for index in 0..statements {
        filler.push_str(&format!("export fun v{index}(): i32 {{ {index} }}\n"));
    }
    let mut app = String::from("import pkg::a::Thing;\nimport pkg::x;\nimport pkg::z;\n");
    for index in 0..statements {
        app.push_str(&format!("import pkg::filler::v{index};\n"));
    }
    app.push_str("\nfun main() {\n\tlet _thing = Thing { x = 1 };\n}\n");
    vec![
        (
            "a.vl".to_string(),
            "export struct Thing { x: i32 }\n".to_string(),
        ),
        ("x.vl".to_string(), block("tag")),
        (
            "z.vl".to_string(),
            block(if colliding { "tag" } else { "zag" }),
        ),
        ("filler.vl".to_string(), filler),
        ("app.vl".to_string(), app),
    ]
}

/// Analyzes one [`m75_files`] package TWICE from a stable directory and returns
/// the CPU of the second analysis, which is a base-cache hit — so the std
/// closure's own load is out of the number and what is left is the package and
/// its checks.
#[cfg(target_os = "linux")]
fn m75_cpu_ms(
    label: &str,
    colliding: bool,
    members: usize,
    statements: usize,
) -> Option<(f64, usize)> {
    let directory = scratch::root().join(format!(
        "vilan_m75_{label}_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("package dir");
    for (relative, contents) in m75_files(colliding, members, statements) {
        std::fs::write(directory.join(relative), contents).expect("write module");
    }
    let entry_path = directory.join("app.vl");
    let source = std::fs::read_to_string(&entry_path).expect("read entry");
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let spec = std_spec();
    let analyze = || {
        analyze_source(
            leaked,
            &spec,
            &directory,
            &entry_path,
            Some(Platform::default()),
            &Workspace::default(),
        )
    };
    let (_program, first) = analyze();
    let banked = first
        .iter()
        .filter(|error| error.msg.contains("is already defined for 'Thing'"))
        .count();
    assert_eq!(
        banked > 0,
        colliding,
        "the {label} leg must{} refuse: {banked} collision diagnostics",
        if colliding { "" } else { " not" }
    );
    let before = process_cpu_ms();
    let _ = analyze();
    let cpu = before.zip(process_cpu_ms()).map(|(a, b)| b - a);
    // M77: the row count beside the clock. The analysis above ran on THIS
    // thread, so the thread-local census is this analysis's.
    let carried = vilan_core::analyzer::carried_rows_census();
    let _ = std::fs::remove_dir_all(&directory);
    cpu.map(|cpu| (cpu, carried))
}

/// **M75 — what a two-package collision costs must not follow the importing
/// file's STATEMENT COUNT.**
///
/// `refuse_imported_member_collisions` answers two questions per (collision,
/// file) pair: which import statement carried each block, and whether this
/// file's namespace admits each member. Both used to be linear scans — the
/// first over `carried`, which holds one row per import statement in the WHOLE
/// program, the second over `program.implementations` — so the refusal was
/// O(collisions x files x statements). Nothing on the estate pays it, because
/// the whole function is gated on a banked collision; the first real
/// two-package collision in a large program paid all of it.
///
/// The bound is a SHAPE, not a budget: the same collision is measured with a
/// tenth of the statements and with all of them, and the large leg may not
/// visit materially more rows than the small one — the exact property an index
/// has and a scan does not.
///
/// **What is asserted is the COUNT** (N116). A ratio of two millisecond
/// readings survives the profile and the load average better than an absolute
/// figure does, and it does not survive them well enough: the clock here is
/// `/proc/self/stat`, the whole PROCESS's CPU, and under a parallel lane the
/// small leg's delta came back negative. The durations are measured and
/// printed with the load average; the assertions are over `carried`.
///
/// **The sizes are larger than the item's 500 statements**, and deliberately:
/// the scan's cost is the PRODUCT `collisions x files x statements`, and at 50
/// collisions and 500 statements the whole of it — about 3 million row visits —
/// sits inside one 10 ms tick of the `/proc` clock, which makes for a printed
/// line that cannot tell the two implementations apart. 250 colliding members
/// and 1,500 statements lift it to 650 ms against the index's 60, which is the
/// gap a reader of the printed row is meant to see.
// The reader is `/proc/self/stat`, so the pin exists only where that file does
// (Order 37's seal: the Windows shard has no process CPU clock to read and the
// bound would be a wall number wearing a CPU label — M15).
#[cfg(target_os = "linux")]
#[test]
fn m75_a_collisions_refusal_does_not_scale_with_the_importers_statement_count() {
    const MEMBERS: usize = 250;
    const SMALL: usize = 150;
    const LARGE: usize = 1500;
    let load = loadavg_1m();

    let small_clean = m75_cpu_ms("small_clean", false, MEMBERS, SMALL);
    let small_collide = m75_cpu_ms("small_collide", true, MEMBERS, SMALL);
    let large_clean = m75_cpu_ms("large_clean", false, MEMBERS, LARGE);
    let large_collide = m75_cpu_ms("large_collide", true, MEMBERS, LARGE);

    let (Some(small_clean), Some(small_collide), Some(large_clean), Some(large_collide)) =
        (small_clean, small_collide, large_clean, large_collide)
    else {
        panic!(
            "no process CPU clock on this host (no /proc/self/stat), so this \
             bound would be a wall number wearing a CPU label (M15)"
        );
    };
    let (small_clean, small_carried_clean) = small_clean;
    let (small_collide, small_carried) = small_collide;
    let (large_clean, large_carried_clean) = large_clean;
    let (large_collide, large_carried) = large_collide;
    let small_delta = small_collide - small_clean;
    let large_delta = large_collide - large_clean;
    println!(
        "M75 profile={} members={MEMBERS} small({SMALL} statements) clean={small_clean:.0} ms \
         collide={small_collide:.0} ms delta={small_delta:.0} ms · large({LARGE} statements) \
         clean={large_clean:.0} ms collide={large_collide:.0} ms delta={large_delta:.0} ms \
         · M77 carried rows small={small_carried} large={large_carried} \
         (clean legs {small_carried_clean}/{large_carried_clean}) load={load}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
    );
    // **M77's half of the same shape, as a COUNT.** `carried` held one row per
    // import STATEMENT in the whole program the moment any collision was
    // banked — the linear pass M75's indexes left behind — and the refusal
    // reads it for exactly two sources per collision. So the rows that matter
    // are bounded by the FILES, and never by the statement count: the large
    // leg has ten times the small leg's statements and must not have ten times
    // its rows.
    //
    // A count and not a clock, deliberately: measured on this tree at these
    // sizes the pass is ~10 ms of a ~320 ms analysis, which is one tick of the
    // `/proc` clock above and cannot be told from noise. On a 3,000-statement
    // entry the same change is 54.5 -> 34.4 ms of banked-collision CPU, which
    // is a fixture too slow to keep in the suite.
    assert!(
        large_carried <= small_carried * 2 + 8,
        "the collision refusal banked {large_carried} carried rows with {LARGE} import \
         statements and {small_carried} with {SMALL} — the rows are following the \
         statement count, which is the pass M77 narrowed to the colliding files"
    );
    // Non-vacuity: a leg with no collision banks no rows at all, and the
    // colliding legs bank some — so the bound above is over a number the pass
    // actually produces.
    assert_eq!(
        (small_carried_clean, large_carried_clean),
        (0, 0),
        "a clean leg banks no carried rows: the whole arm is gated on a collision"
    );
    assert!(
        small_carried > 0 && large_carried > 0,
        "both colliding legs must bank rows ({small_carried}, {large_carried}), or the \
         bound above is asserted over two zeroes"
    );
    // N116: the millisecond half of this pin is GONE, and the counts above are
    // the whole claim.
    //
    // It read `/proc/self/stat` — the whole PROCESS's CPU — and asserted that
    // the large leg's collision delta did not follow the statement count. Under
    // `nextest -j 32` that number includes every sibling test thread, so the
    // small leg's delta came back NEGATIVE (`-10 ms`) often enough to red the
    // suite for reasons that had nothing to do with the refusal. A bound whose
    // instrument can return a negative value for the quantity it measures is
    // not measuring that quantity.
    //
    // Nothing is lost that the counts do not already hold. `carried` is the
    // linear pass M77 narrowed, and it is bounded by the FILES rather than by
    // the statements — which is the same sentence the milliseconds were trying
    // to say, asserted over a number the pass produces instead of over the
    // machine's mood. The durations are still measured and still printed above
    // with the load average, and they remain the right thing to READ when
    // somebody suspects this pass: on a quiet box the index answers
    // small=10 ms / large=60 ms where the scan it replaced answered 80 ms /
    // 650 ms, and that gap is visible in the printed line.
}

/// E185 — the S4 refusal names the importing module, and is PLACED.
///
/// The sweep saw it sixteen times as "module `that module` does not admit it".
/// The importing body there was `[derive(..)]`-synthesized — every `Wire`
/// visitor is — and generated code's source id is the sentinel outside
/// `sources`, so the module lookup fell through to the placeholder and the
/// refusal carried `0..0` against the entry. The body resolves through
/// `note_source_of` to the file the derive was WRITTEN in, which is the file
/// whose import the steer asks the reader to widen, and `Program::anchored`
/// puts the diagnostic on the attribute that generated the code (E16's rule).
#[test]
fn b318_the_admission_refusal_names_the_module_that_did_not_admit() {
    let files: Vec<(&str, String)> = vec![
        (
            "thing.vl",
            "import std::wire::Wire;\n\nexport *;\n\n[derive(Wire)]\nstruct Point {\n\tx: i32,\n\ty: i32,\n}\n"
                .to_string(),
        ),
        (
            "w.vl",
            // `Counter` is exported; its `impl` is NOT, so the export gate
            // hides the block from every file but this one.
            "import std::wire::Serialize;\n\nexport struct Counter {\n\tcount: i32,\n}\n\n\
             impl Counter with Serialize {\n\
             \tfun begin_struct(&mut self, fields: i32) {}\n\
             \tfun field(&mut self, name: str) {}\n\
             \tfun end_struct(&mut self) {}\n\
             \tfun begin_list(&mut self, length: i32) {}\n\
             \tfun end_list(&mut self) {}\n\
             \tfun begin_variant(&mut self, name: str, arity: i32) {}\n\
             \tfun end_variant(&mut self) {}\n\
             \tfun null_value(&mut self) {}\n\
             \tfun some_value(&mut self) {}\n\
             \tfun str_value(&mut self, value: str) {}\n\
             \tfun i32_value(&mut self, value: i32) {}\n\
             \tfun u32_value(&mut self, value: u32) {}\n\
             \tfun i53_value(&mut self, value: i53) {}\n\
             \tfun f64_value(&mut self, value: f64) {}\n\
             \tfun bool_value(&mut self, value: bool) {}\n\
             }\n"
                .to_string(),
        ),
        (
            "c.vl",
            "import std::io::print;\nimport pkg::thing::Point;\nimport pkg::w::Counter;\n\n\
             fun main() {\n\tmut counter = Counter { count = 0 };\n\
             \tPoint { x = 1, y = 2 }.describe(&mut counter);\n\tprint(\"done\");\n}\nmain();\n"
                .to_string(),
        ),
    ];
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    let refused = transform_package(&borrowed, "c.vl", Platform::default())
        .expect_err("`thing.vl`'s derived visitor cannot admit `w.vl`'s hidden impl");
    assert!(
        refused.contains("'begin_struct' is provided by an `impl` in module `w`")
            && refused.contains("module `thing` does not admit it")
            && refused.contains("Widen `thing`'s own import of `w`"),
        "the refusal must name the importing module, not a placeholder: {refused}"
    );
    assert!(
        !refused.contains("that module"),
        "the placeholder is gone: {refused}"
    );
}

/// B349's fixture: §3.5's monomorphization exhibit with the call moved to a
/// MODULE-LEVEL binding — `a.vl` admits only `ext.vl`'s `Boxed<i32>` block, and
/// the entry instantiates `a.vl`'s generic at `Boxed<str>` from a top-level
/// `let`, which is the statement position `current_admitting_file` had no
/// writer for.
fn module_level_files(a_selector: &str, entry_selector: &str) -> Vec<(&'static str, String)> {
    let mut files = monomorphization_files(a_selector, entry_selector);
    files.retain(|(name, _)| *name != "c.vl");
    files.push((
        "c.vl",
        format!(
            concat!(
                "import pkg::a::label;\nimport pkg::item::Boxed;\n",
                "import pkg::ext::{{ (impl {entry_selector}) }};\n\n",
                "let top = label(Boxed::make(\"a\"));\n\n",
                "fun main() {{\n\tlet _ = top;\n}}\n",
            ),
            entry_selector = entry_selector
        ),
    ));
    files
}

fn transform_module_level(a_selector: &str, entry_selector: &str) -> Result<String, String> {
    let owned = module_level_files(a_selector, entry_selector);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    transform_package(&files, "c.vl", Platform::default())
}

/// **B349 — a MODULE-LEVEL body resolves under a file, and §3.5's rule reaches
/// it.** The transformer's `current_admitting_file` had exactly one writer,
/// `enter_instance`, which is a FUNCTION-body seam: a top-level initializer
/// walked under `None`, and `None` means "no file restricts anything". It was
/// harmless in the estate — a module binding sits in the file that declares it,
/// and that file admits its own blocks — so this pin is the WALL rather than a
/// program that changed: it says a module-level call through a
/// selector-restricted import is refused, exactly as the same call inside
/// `main` is.
#[test]
fn b349_a_module_level_initializer_obeys_the_declaring_files_selector() {
    let refused = transform_module_level("Boxed<i32>", "Boxed<str>")
        .expect_err("a module-level call must not escape `a.vl`'s own selector");
    assert!(
        refused.contains("'tag' is provided by an `impl` in module `ext`")
            && refused.contains("module `a` does not admit it"),
        "the refusal should name the member and the declaring module: {refused}"
    );
    // The control, one selector wider: `a.vl` admitting both blocks emits the
    // same module-level binding.
    let emitted = transform_module_level("Boxed<_>", "Boxed<str>")
        .expect("`a.vl` admitting both blocks resolves its own body");
    assert!(
        emitted.contains("function"),
        "expected an emitted program: {emitted}"
    );
}

/// The `#(impl ..)` fixture B350's pins run on: `ext.vl` provides `tag` for
/// `Boxed<i32>`, `exported` or not per case, and `marker` makes the module
/// CURATED so a plain `impl` really is hidden.
fn marked_selector_files(block_export: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "t.vl",
            "export trait Tagged {\n\tfun tag(self): i32;\n}\n".to_string(),
        ),
        (
            "item.vl",
            concat!(
                "export struct Boxed<T> { value: T }\n\n",
                "export impl Boxed<type T> {\n",
                "\tfun make(value: T): Boxed<T> { Boxed { value = value } }\n}\n",
            )
            .to_string(),
        ),
        (
            "ext.vl",
            format!(
                concat!(
                    "import pkg::item::Boxed;\nimport pkg::t::Tagged;\n\n",
                    "export fun marker(): i32 {{ 0 }}\n\n",
                    "{block_export}impl Boxed<i32> with Tagged {{\n",
                    "\tfun tag(self): i32 {{ 1 }}\n}}\n",
                ),
                block_export = block_export
            ),
        ),
    ]
}

fn marked_selector_warnings(block_export: &str, marker: &str) -> Vec<String> {
    let mut owned = marked_selector_files(block_export);
    owned.push((
        "c.vl",
        format!(
            concat!(
                "import pkg::item::Boxed;\nimport pkg::t::Tagged;\n",
                "import pkg::ext::{{ {marker}(impl Boxed<i32>) }};\n\n",
                "fun main() {{\n\tlet _ = Boxed::make(3).tag();\n}}\n",
            ),
            marker = marker
        ),
    ));
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    analyze_package_warnings(&files, "c.vl", Platform::default())
}

/// **B350 — the `#` on a selector whose blocks the module EXPORTS is
/// redundant.** The impl twin of §9 S2's leaf warning, and the symmetry B318
/// §14/§15 left open: a marker says "this block is hidden from me and I am
/// taking it anyway", and on an exported block that is a statement about the
/// author's belief that is not true. A warning, not a refusal — the import
/// means the same thing either way — and the fix is to delete a character, so
/// the message ends in the same sentence the leaf twin ends in and the editor's
/// "Delete the `#`" arm reads it unchanged.
#[test]
fn b350_a_marker_on_an_exported_impl_block_warns() {
    let redundant = marked_selector_warnings("export ", "#");
    assert!(
        redundant.iter().any(|warning| warning
            == "every `impl Boxed<i32>` in `ext` is exported, so the reach marker is \
                redundant — delete the `#`"),
        "a marker on an exported block warns: {redundant:#?}"
    );
}

/// B350's two controls, which are what make the warning mean something: the
/// marker on a genuinely HIDDEN block is silent (it is doing its job), and an
/// unmarked selector over an exported block is silent too (there is nothing to
/// delete).
#[test]
fn b350_a_marker_on_a_hidden_block_and_a_bare_selector_stay_silent() {
    let hidden = marked_selector_warnings("", "#");
    assert!(
        !hidden
            .iter()
            .any(|warning| warning.contains("reach marker is redundant")),
        "a marker that reaches a hidden block is silent: {hidden:#?}"
    );
    let bare = marked_selector_warnings("export ", "");
    assert!(
        !bare
            .iter()
            .any(|warning| warning.contains("reach marker is redundant")),
        "an unmarked selector has no marker to delete: {bare:#?}"
    );
}

/// B354's three files, with `thing.vl`'s own reach marker supplied per case: an
/// exported `Counter` plus a NON-exported `impl Counter with Serialize` in
/// `w.vl`, a `[derive(Wire)]` struct in `thing.vl`, and the entry serializing
/// through the counter. `Thing`'s one field is a `thing.vl`-local type with a
/// hand-written `Wire` impl, so every generic body the derive reaches is
/// declared in `thing.vl` and this asks about `thing.vl`'s set and nothing
/// else.
fn derive_admission_files(thing_selector: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "w.vl",
            "import std::shared::Shared;\nimport std::wire::Serialize;\n\n\
             export struct Counter { fields: Shared<i32> }\n\n\
             export impl Counter {\n\
             \tfun new(): Counter { Counter { fields = Shared::new(0) } }\n\n\
             \tfun count(self): i32 { self.fields.read() }\n}\n\n\
             impl Counter with Serialize {\n\
             \tfun begin_struct(&mut self, fields: i32) { self.fields.write() = self.fields.read() + fields; }\n\
             \tfun field(&mut self, name: str) {}\n\
             \tfun end_struct(&mut self) {}\n\
             \tfun begin_list(&mut self, length: i32) {}\n\
             \tfun end_list(&mut self) {}\n\
             \tfun begin_variant(&mut self, name: str, arity: i32) {}\n\
             \tfun end_variant(&mut self) {}\n\
             \tfun null_value(&mut self) {}\n\
             \tfun some_value(&mut self) {}\n\
             \tfun str_value(&mut self, value: str) {}\n\
             \tfun i32_value(&mut self, value: i32) {}\n\
             \tfun u32_value(&mut self, value: u32) {}\n\
             \tfun i53_value(&mut self, value: i53) {}\n\
             \tfun f64_value(&mut self, value: f64) {}\n\
             \tfun bool_value(&mut self, value: bool) {}\n}\n"
                .to_string(),
        ),
        (
            "thing.vl",
            format!(
                "import std::wire::{{ Deserialize, Serialize, Wire }};\n\
                 import pkg::w::{{ Counter{thing_selector} }};\n\n\
                 export *;\n\n\
                 struct Leaf {{ n: i32 }}\n\n\
                 impl Leaf with Wire {{\n\
                 \tfun describe<S: Serialize>(self, serializer: &mut S) {{ serializer.i32_value(self.n); }}\n\n\
                 \tfun rebuild<D: Deserialize>(deserializer: &mut D): Leaf {{ Leaf {{ n = deserializer.i32_value() }} }}\n}}\n\n\
                 [derive(Wire)]\n\
                 struct Thing {{ leaf: Leaf }}\n"
            ),
        ),
        (
            "c.vl",
            "import std::io::print;\nimport pkg::thing::{ Leaf, Thing };\nimport pkg::w::Counter;\n\n\
             fun main() {\n\
             \tmut counter = Counter::new();\n\
             \tlet thing = Thing { leaf = Leaf { n = 7 } };\n\
             \tthing.describe(&mut counter);\n\
             \tprint(counter.count());\n}\n"
                .to_string(),
        ),
    ]
}

fn transform_derive_admission(thing_selector: &str) -> Result<String, String> {
    let owned = derive_admission_files(thing_selector);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, body)| (*name, body.as_str()))
        .collect();
    transform_package(&files, "c.vl", Platform::default())
}

/// B354 — **a `[derive(..)]`-SYNTHESIZED body's admitting file is the file the
/// ATTRIBUTE was written in.** THE PIN THAT FAILS IF ANYONE RESTORES THE
/// SENTINEL: `source_of` answers `DERIVED_SOURCE` for generated code, and that
/// sentinel is not a file any import can reach — it declares nothing and it has
/// reached nothing with `#` — so B318 S4's export gate turned down every
/// non-exported `impl` in the program for every derived visitor. That is why
/// E185's placeholder fired sixteen times at Order 36's sweep merge, and the
/// refusal's own advice was unfollowable: it said "widen `thing`'s own import
/// of `w`", and `thing.vl` writing `#(impl *)` changed nothing, because
/// `thing.vl`'s set was not the set being consulted.
#[test]
fn b354_a_derived_body_resolves_under_the_file_that_carries_the_derive() {
    let emitted = transform_derive_admission(", #(impl *)")
        .expect("`thing.vl`'s own reach marker must answer its derived body");
    assert!(
        emitted.contains("function"),
        "expected an emitted program: {emitted}"
    );
}

/// The control, and what keeps the pin above from being "the gate is off for
/// derived code": drop `thing.vl`'s marker and the same program is refused,
/// naming the member, the providing module and the deriving one — the gate
/// still applies to a derived body, it just applies the RIGHT file's set.
#[test]
fn b354_a_derived_body_is_still_refused_when_its_own_file_cannot_reach_the_impl() {
    let refused = transform_derive_admission("")
        .expect_err("`thing.vl` reaching nothing must not answer its derived body");
    assert!(
        refused.contains("'begin_struct' is provided by an `impl` in module `w`")
            && refused.contains("module `thing` does not admit it"),
        "the refusal should name the member, the providing module and the deriving one: {refused}"
    );
}

// --- B401: the analyzer's own method lookup reads the file's admission -------
//
// N124's package with a CALL: `c.vl` calls `box.describe()`, each trait's
// default reached through its own module's block. Before, the analyzer's
// lookup was program-wide: `import pkg::p1 only;` compiled the call through
// `p1`'s declined block, and with `p2` loaded in any form the call was
// "ambiguous on 'Box'" whatever the file admitted.

/// The files, with `c.vl`'s imports and `p2.vl`'s block written per case.
fn b401_files(imports: &str, p2_block: &str) -> Vec<(String, String)> {
    vec![
        ("b.vl".to_string(), "export struct Box { n: i32 }\n".to_string()),
        (
            "t.vl".to_string(),
            "export trait One {\n\tfun describe(self): str { \"one\" }\n}\n\nexport trait Two {\n\tfun describe(self): str { \"two\" }\n}\n".to_string(),
        ),
        (
            "p1.vl".to_string(),
            "import pkg::b::Box;\nimport pkg::t::One;\n\nexport impl Box with One {}\n".to_string(),
        ),
        (
            "p2.vl".to_string(),
            format!("import pkg::b::Box;\nimport pkg::t::Two;\n\n{p2_block}\n"),
        ),
        (
            "c.vl".to_string(),
            format!(
                "import pkg::b::Box;\nimport pkg::t::{{ One, Two }};\n{imports}\n\nfun main() {{\n\tprint(Box {{ n = 1 }}.describe());\n}}\n"
            ),
        ),
    ]
}

fn b401_borrowed(owned: &[(String, String)]) -> Vec<(&str, &str)> {
    owned
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect()
}

#[test]
fn b401_a_default_reached_through_a_declined_block_is_refused() {
    let owned = b401_files("import pkg::p1 only;", "export impl Box with Two {}");
    let diagnostics = analyze_package(&b401_borrowed(&owned), "c.vl", Platform::default());
    assert!(
        diagnostics.iter().any(|message| message.contains(
            "'describe' is provided by an `impl` in module `p1`, and this file imports that \
             module `only`, which admits none: drop the `only`, or name the block in a selector"
        )),
        "{diagnostics:#?}"
    );
}

#[test]
fn b401_the_admitted_default_answers_where_the_other_block_is_declined() {
    for (imports, expected) in [
        ("import pkg::p1;\nimport pkg::p2 only;", "one"),
        ("import pkg::p1 only;\nimport pkg::p2;", "two"),
        ("import pkg::p2 only;\nimport pkg::p1;", "one"),
    ] {
        let owned = b401_files(imports, "export impl Box with Two {}");
        assert_eq!(
            run_package(&b401_borrowed(&owned), "c.vl").trim(),
            expected,
            "{imports}"
        );
    }
}

#[test]
fn b401_a_block_its_module_does_not_export_does_not_compete() {
    // `p2` curates its exports and leaves its block out: the block reaches
    // its own file and no other, so it is no candidate for `c.vl`.
    let owned = b401_files(
        "import pkg::p1;\nimport pkg::p2;",
        "impl Box with Two {}\n\nexport fun marker(): i32 { 0 }",
    );
    assert_eq!(run_package(&b401_borrowed(&owned), "c.vl").trim(), "one");
}

#[test]
fn b401_a_declared_member_is_narrowed_the_same_way() {
    // The DECLARED twin: each block writes its own `describe` for a required
    // trait member. The ambiguity used to ignore admission for these too.
    let mut owned = b401_files("import pkg::p1;\nimport pkg::p2 only;", "");
    owned[1].1 = "export trait One {\n\tfun describe(self): str;\n}\n\nexport trait Two {\n\tfun describe(self): str;\n}\n".to_string();
    owned[2].1 = "import pkg::b::Box;\nimport pkg::t::One;\n\nexport impl Box with One {\n\tfun describe(self): str { \"one\" }\n}\n".to_string();
    owned[3].1 = "import pkg::b::Box;\nimport pkg::t::Two;\n\nexport impl Box with Two {\n\tfun describe(self): str { \"two\" }\n}\n".to_string();
    assert_eq!(run_package(&b401_borrowed(&owned), "c.vl").trim(), "one");
}

// --- B481: a `for` loop's `next` answers to the file's admission like a call -

/// A custom iterator whose `next` is an INHERITED default, provided by `p1`'s
/// empty block, and a `c.vl` that loops over it with `imports`.
fn b481_files(imports: &str) -> Vec<(String, String)> {
    vec![
        ("b.vl".to_string(), "export struct Box { n: i32 }\n".to_string()),
        (
            "t.vl".to_string(),
            "import std::option::Option::{ self, None, Some };\nexport trait Counting {\n\tfun next(mut self): Option<i32> { None }\n}\n".to_string(),
        ),
        (
            "p1.vl".to_string(),
            "import pkg::b::Box;\nimport pkg::t::Counting;\n\nexport impl Box with Counting {}\n".to_string(),
        ),
        (
            "c.vl".to_string(),
            format!(
                "import pkg::b::Box;\n{imports}\n\nfun main() {{\n\tmut box = Box {{ n = 1 }};\n\tfor item in box {{\n\t\tprint(item);\n\t}}\n\tprint(\"done\");\n}}\n"
            ),
        ),
    ]
}

/// The loop drove `next` through the block `import pkg::p1 only;` declined —
/// compiled and ran, where `box.next()` written as a call was refused. B401's
/// post-build pass looked only at calls; a loop's `next` is a site now, refused
/// by the same sentence at the iterable.
#[test]
fn b481_a_loops_inherited_next_through_a_declined_block_is_refused() {
    let owned = b481_files("import pkg::p1 only;");
    let diagnostics = analyze_package(&b401_borrowed(&owned), "c.vl", Platform::default());
    assert!(
        diagnostics.iter().any(|message| message.contains(
            "'next' is provided by an `impl` in module `p1`, and this file imports that \
             module `only`, which admits none"
        )),
        "{diagnostics:#?}"
    );
}

/// The control: the plain import admits the block, and the loop runs.
#[test]
fn b481_an_admitted_loop_next_still_runs() {
    let owned = b481_files("import pkg::p1;");
    assert_eq!(run_package(&b401_borrowed(&owned), "c.vl").trim(), "done");
}

#[test]
fn b455_a_selector_names_a_block_that_only_inherits() {
    // B455: `(impl Box)` reaches `p1`'s default-only block — it admits what
    // the block inherits, and is no "admits nothing" miss — and a tail may
    // name the inherited default.
    for imports in [
        "import pkg::p1::{ (impl Box) };\nimport pkg::p2 only;",
        "import pkg::p1::{ (impl Box)::describe };\nimport pkg::p2 only;",
    ] {
        let owned = b401_files(imports, "export impl Box with Two {}");
        assert_eq!(
            run_package(&b401_borrowed(&owned), "c.vl").trim(),
            "one",
            "{imports}"
        );
    }
}

// --- B455 (RULED (B)): a selector names a block by its trait -----------------

/// One module, two default-only blocks for one subject — `impl Box with One {}`
/// and `impl Box with Two {}`, each inheriting a `describe` — and a `c.vl` that
/// imports the module with `imports`. Without a trait the two blocks are one
/// subject's, so only the `with` spelling can take one of them.
fn b455_files(imports: &str, call: &str) -> Vec<(String, String)> {
    vec![
        ("b.vl".to_string(), "export struct Box { n: i32 }\n".to_string()),
        (
            "t.vl".to_string(),
            "export trait One {\n\tfun describe(self): str { \"one\" }\n}\n\nexport trait Two {\n\tfun describe(self): str { \"two\" }\n}\n\nexport trait Marker {}\n".to_string(),
        ),
        (
            "p.vl".to_string(),
            "import pkg::b::Box;\nimport pkg::t::{ Marker, One, Two };\n\nexport impl Box with One {}\n\nexport impl Box with Two {}\n\nexport impl Box with Marker {}\n".to_string(),
        ),
        (
            "c.vl".to_string(),
            format!(
                "import pkg::b::Box;\nimport pkg::t::{{ Marker, One, Two }};\n{imports}\n\nfun tagged<T: Marker>(value: T): str {{\n\t\"marked\"\n}}\n\nfun main() {{\n\tprint({call});\n}}\n"
            ),
        ),
    ]
}

/// `(impl Box with One)` takes `impl Box with One` and no other `Box` block,
/// so `describe` is `One`'s — and `with Two` takes the other. A tail after the
/// trait narrows as it does after a subject.
#[test]
fn b455_a_selector_names_a_block_by_its_trait() {
    for (imports, expected) in [
        ("import pkg::p::{ (impl Box with One) };", "one"),
        ("import pkg::p::{ (impl Box with Two) };", "two"),
        ("import pkg::p::{ (impl Box with One)::describe };", "one"),
    ] {
        let owned = b455_files(imports, "Box { n = 1 }.describe()");
        assert_eq!(
            run_package(&b401_borrowed(&owned), "c.vl").trim(),
            expected,
            "{imports}"
        );
    }
}

/// A block that declares and inherits NOTHING — a marker impl — is admitted by
/// naming it, and a bound on the marker holds in the restricting file. Before
/// B455 the selector was refused "declares : the selector admits nothing",
/// with an empty slot and no spelling that could take the block.
#[test]
fn b455_a_selector_admits_a_marker_block() {
    for imports in [
        "import pkg::p::{ (impl Box with Marker) };",
        "import pkg::p::{ (impl Box with Marker), (impl Box with One) };",
    ] {
        let owned = b455_files(imports, "tagged(Box { n = 1 })");
        let diagnostics = analyze_package(&b401_borrowed(&owned), "c.vl", Platform::default());
        assert!(
            !diagnostics
                .iter()
                .any(|message| message.contains("the selector admits nothing")),
            "{imports}: {diagnostics:#?}"
        );
        assert_eq!(
            run_package(&b401_borrowed(&owned), "c.vl").trim(),
            "marked",
            "{imports}"
        );
    }
}

/// A tail that names nothing the selected block provides is still refused at
/// the selector, and the slot is filled with what the block DOES provide — or,
/// for a marker block, with the whole-block spelling.
#[test]
fn b455_a_selector_that_admits_nothing_names_what_the_block_provides() {
    let owned = b455_files(
        "import pkg::p::{ (impl Box with One)::nope };",
        "Box { n = 1 }.describe()",
    );
    let diagnostics = analyze_package(&b401_borrowed(&owned), "c.vl", Platform::default());
    assert!(
        diagnostics.iter().any(|message| message.contains(
            "no `impl Box with One` this statement carries declares `nope`: the selector admits \
             nothing. The blocks it reaches provide `describe`"
        )),
        "{diagnostics:#?}"
    );
    let owned = b455_files(
        "import pkg::p::{ (impl Box with Marker)::nope };",
        "tagged(Box { n = 1 })",
    );
    let diagnostics = analyze_package(&b401_borrowed(&owned), "c.vl", Platform::default());
    assert!(
        diagnostics.iter().any(|message| message.contains(
            "The blocks it reaches provide nothing — select the block whole: `(impl Box with \
             Marker)`"
        )),
        "{diagnostics:#?}"
    );
}

/// `with` names a TRAIT: a struct there is refused where it is written.
#[test]
fn b455_a_selector_with_a_non_trait_is_refused() {
    let owned = b455_files(
        "import pkg::p::{ (impl Box with Box) };",
        "Box { n = 1 }.describe()",
    );
    let diagnostics = analyze_package(&b401_borrowed(&owned), "c.vl", Platform::default());
    assert!(
        diagnostics.iter().any(|message| message.contains(
            "`Box` is not a trait: a selector's `with` names the trait the block implements"
        )),
        "{diagnostics:#?}"
    );
}

// --- F28: the single-platform modules declare their platform in their file ---
//
// The three facts the layer gave and the file-level `[platform(..)] mod self;`
// gives the same way (these pins name the MODULES, so they read the same
// whichever mechanism serves them). layout-46 ran them over the fenced tree and
// stopped the move: (a) failed for `std::web::router` — declared `browser`, it
// imports the `ui` TWIN, which a node build binds to the process side, and the
// fence walk reported six of the process twin's functions inside std, on a bare
// import (B548); and (b) failed for every browser module, `infer_platform`
// reading browser evidence off the layer directory only (E266). Order 48 moved
// them (`src/web/{dom,router,storage,dev,document}.vl`, `src/rpc/server.vl`,
// `src/{fs,http,db,process,watch,build}.vl`) once both were answered; only the
// `ui` twins stay layered (a twin's NOMINALS differ, F27 R5).

/// One program per single-platform module: it calls one of the module's
/// functions on the platform the module does NOT serve.
const F28_OFF_PLATFORM_CALLS: &[(&str, &str, &str, Platform)] = &[
    (
        "import std::web::dom::create_element;\nfun main() {\n\tlet _ = create_element(\"div\");\n}\n",
        "create_element",
        "std::web::dom",
        Platform::Node { version: 24 },
    ),
    (
        "import std::web::storage::get;\nfun main() {\n\tlet _ = get(\"k\");\n}\n",
        "get",
        "std::web::storage",
        Platform::Node { version: 24 },
    ),
    (
        "import std::web::router::location_url;\nfun main() {\n\tlet _ = location_url();\n}\n",
        "location_url",
        "std::web::router",
        Platform::Node { version: 24 },
    ),
    (
        "import std::web::dev::hmr_active;\nfun main() {\n\tlet _ = hmr_active();\n}\n",
        "hmr_active",
        "std::web::dev",
        Platform::Node { version: 24 },
    ),
    (
        "import std::fs::read_file_to_str;\nfun main() {\n\tlet _ = read_file_to_str(\"x\");\n}\n",
        "read_file_to_str",
        "std::fs",
        Platform::Browser,
    ),
    (
        "import std::http::if_none_match_matches;\nfun main() {\n\tlet _ = if_none_match_matches(\"a\", \"b\");\n}\n",
        "if_none_match_matches",
        "std::http",
        Platform::Browser,
    ),
    (
        "import std::db::Database;\nfun main() {\n\tlet _ = Database::open(\"x\");\n}\n",
        "open",
        "std::db",
        Platform::Browser,
    ),
    (
        "import std::process::args;\nfun main() {\n\tlet _ = args();\n}\n",
        "args",
        "std::process",
        Platform::Browser,
    ),
    (
        "import std::build::require_build;\nfun main() {\n\tlet _ = require_build(\"client\");\n}\n",
        "require_build",
        "std::build",
        Platform::Browser,
    ),
    (
        "import std::rpc::server::ws_accept_key;\nfun main() {\n\tlet _ = ws_accept_key(\"k\");\n}\n",
        "ws_accept_key",
        "std::rpc::server",
        Platform::Browser,
    ),
];

/// F28 (a): calling a single-platform module's function off its platform is
/// ONE colouring error, at the user's call, whose chain names the function and
/// its module — and importing such a module without reaching it is legal.
#[test]
fn f28_an_off_platform_call_into_a_single_platform_module_is_one_error_at_the_call() {
    for (entry, function, module, platform) in F28_OFF_PLATFORM_CALLS {
        let errors = analyze_package_spanned(&[("main.vl", entry)], "main.vl", *platform);
        let violations: Vec<_> = errors
            .iter()
            .filter(|(message, ..)| message.contains("cannot run on"))
            .collect();
        assert_eq!(violations.len(), 1, "{module} on {platform:?}: {errors:#?}");
        let (message, file, range) = violations[0];
        assert!(
            message.starts_with(&format!("`{function}` requires the `")),
            "{module}: {message}"
        );
        assert_eq!(file, "main.vl", "{module}: anchored in the user's file");
        assert!(
            entry[range.clone()].contains(function),
            "{module}: anchored at the call, got {:?}",
            &entry[range.clone()]
        );
        let import_only = entry.lines().next().unwrap().to_string() + "\nfun main() {}\n";
        let elided = analyze_package(&[("main.vl", &import_only)], "main.vl", *platform);
        assert!(
            elided.is_empty(),
            "{module}: importing without reaching is legal on {platform:?}: {elided:?}"
        );
    }
}

/// F28 (a), the chain: the frame names the module by its PATH.
#[test]
fn f28_the_off_platform_chain_names_the_module_by_its_path() {
    for (entry, function, module, platform) in F28_OFF_PLATFORM_CALLS {
        let raw = analyze_package_raw(&[("main.vl", entry)], "main.vl", *platform);
        let violation = raw
            .iter()
            .find(|error| error.msg.contains("cannot run on"))
            .unwrap_or_else(|| panic!("{module}: a violation"));
        let rendered = format!(
            "{} {}",
            violation.msg,
            violation
                .note
                .as_ref()
                .map(|note| note.msg.clone())
                .unwrap_or_default()
        );
        assert!(
            rendered.contains(&format!("main → {function} ({module})")),
            "{module}: {rendered}"
        );
    }
}

/// F28 (b): the editor's platform inference for a file that imports ONLY a
/// single-platform module — no manifest, no `--platform` — is browser for a
/// browser module (inferred, the reason naming the module) and the default for
/// a process one.
#[test]
fn f28_a_file_importing_only_a_single_platform_module_is_analyzed_as_before() {
    for (entry, _, module, off_platform) in F28_OFF_PLATFORM_CALLS {
        let dir = scratch::root().join(format!(
            "vilan_f28_infer_{}_{}",
            std::process::id(),
            module.replace("::", "_")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.vl");
        std::fs::write(&path, entry).unwrap();
        let source: &'static str = Box::leak(entry.to_string().into_boxed_str());
        let (program, _) = analyze_source(
            source,
            &std_spec(),
            &dir,
            &path,
            None,
            &Workspace::default(),
        );
        let program = program.expect("a program");
        let reason = program.platform_reason.clone().unwrap_or_default();
        if *off_platform == Platform::Browser {
            // A process module: no browser evidence, so the default.
            assert_eq!(program.platform, Platform::default(), "{module}: {reason}");
            assert_eq!(program.platform_kind, Some("default"), "{module}: {reason}");
        } else {
            assert_eq!(program.platform, Platform::Browser, "{module}: {reason}");
            assert_eq!(
                program.platform_kind,
                Some("inferred"),
                "{module}: {reason}"
            );
            assert!(
                reason.contains(&format!("`{module}`")),
                "{module}: the reason names the module: {reason}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// E286 (E266's other half): the platform a file with no project is analyzed
/// under, when its only browser evidence is a `pkg::` or `<dependency>::` module
/// whose FILE declares `[platform("browser")] mod self;` - `infer_platform` read
/// `std::` imports only, so a `[library]` file importing its own browser-declared
/// module read "analyzed as: node - default". Returns (platform, kind, reason).
fn e286_inferred(
    files: &[(&str, &str)],
    entry: &str,
    dependencies: &[(&str, &[(&str, &str)])],
) -> (Platform, Option<&'static str>, String) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_e286_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    for (relative, contents) in files {
        let path = app.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let mut packages = Vec::new();
    let mut entry_dependencies = Vec::new();
    for (index, (name, dependency_files)) in dependencies.iter().enumerate() {
        let dependency_root = root.join(name);
        for (relative, contents) in *dependency_files {
            let path = dependency_root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
        packages.push(PackageSpec {
            base_root: dependency_root,
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        });
        entry_dependencies.push((name.to_string(), index));
    }
    let workspace = Workspace {
        packages,
        entry_dependencies,
        ..Workspace::default()
    };
    let entry_path = app.join(entry);
    let source: &'static str = Box::leak(
        std::fs::read_to_string(&entry_path)
            .unwrap()
            .into_boxed_str(),
    );
    let (program, _errors) =
        analyze_source(source, &std_spec(), &app, &entry_path, None, &workspace);
    let program = program.expect("a program");
    let answer = (
        program.platform,
        program.platform_kind,
        program.platform_reason.clone().unwrap_or_default(),
    );
    let _ = std::fs::remove_dir_all(&root);
    answer
}

const E286_BROWSER_MODULE: &str = "[platform(\"browser\")] mod self;\n\n\
     export fun anchor_of(n: i32): i32 {\n\tn\n}\n";
const E286_PLAIN_MODULE: &str = "export fun anchor_of(n: i32): i32 {\n\tn\n}\n";

#[test]
fn e286_a_pkg_module_declaring_the_browser_platform_is_browser_evidence() {
    let entry = "import pkg::paint::anchor_of;\n\nexport fun measure(): i32 {\n\tanchor_of(1)\n}\n";
    let (platform, kind, reason) = e286_inferred(
        &[("measure.vl", entry), ("paint.vl", E286_BROWSER_MODULE)],
        "measure.vl",
        &[],
    );
    assert_eq!(platform, Platform::Browser, "{reason}");
    assert_eq!(kind, Some("inferred"), "{reason}");
    assert!(
        reason.contains("`pkg::paint`") && reason.contains("declares the `browser` platform"),
        "the reason names the module: {reason}"
    );
    // The control: the same file over a module that declares nothing is the default.
    let (platform, kind, reason) = e286_inferred(
        &[("measure.vl", entry), ("paint.vl", E286_PLAIN_MODULE)],
        "measure.vl",
        &[],
    );
    assert_eq!(platform, Platform::default(), "{reason}");
    assert_eq!(kind, Some("default"), "{reason}");
}

#[test]
fn e286_a_dependency_module_declaring_the_browser_platform_is_browser_evidence() {
    let entry =
        "import widgets::paint::anchor_of;\n\nexport fun measure(): i32 {\n\tanchor_of(1)\n}\n";
    let (platform, kind, reason) = e286_inferred(
        &[("measure.vl", entry)],
        "measure.vl",
        &[(
            "widgets",
            &[
                ("lib.vl", "export fun noop() {}\n"),
                ("paint.vl", E286_BROWSER_MODULE),
            ],
        )],
    );
    assert_eq!(platform, Platform::Browser, "{reason}");
    assert_eq!(kind, Some("inferred"), "{reason}");
    assert!(
        reason.contains("`widgets::paint`"),
        "the reason names the dependency's module: {reason}"
    );
    // The control: a dependency whose module declares nothing is no evidence.
    let (platform, ..) = e286_inferred(
        &[("measure.vl", entry)],
        "measure.vl",
        &[(
            "widgets",
            &[
                ("lib.vl", "export fun noop() {}\n"),
                ("paint.vl", E286_PLAIN_MODULE),
            ],
        )],
    );
    assert_eq!(platform, Platform::default());
}

#[test]
fn b547_a_with_clause_names_a_reexported_trait_beside_a_same_named_derive() {
    // B547: `std::reactive::store` RE-EXPORTS the `Storable` trait from
    // `store_core` and DECLARES the `Storable` derive macro. A module that was
    // the first to load `store` bound the macro marker (its re-export had not
    // resolved yet) and its `impl Note with Storable` was refused "'Storable'
    // is not a trait", spanned inside std's `lib.vl`. In the entry, or once the
    // entry imported `store`, it compiled. A bound (`T: Storable`) and the
    // derive in the same module are pinned beside it.
    let entry = concat!(
        "import pkg::model::{ Note, keep };\n",
        "fun main() {\n",
        "    print(keep(Note { text = \"x\" }).text);\n",
        "}\n",
        "main();\n",
    );
    let model = concat!(
        "import std::option::Option;\n",
        "import std::reactive::store::{ Storable, StoreNode, StoreWoken };\n",
        "import std::shared::Shared;\n",
        "\n",
        "export *;\n",
        "\n",
        "struct Note {\n",
        "    text: str,\n",
        "}\n",
        "\n",
        "impl Note with Storable {\n",
        "    fun store_diff(\n",
        "        &self,\n",
        "        other: &Note,\n",
        "        node: Option<Shared<StoreNode>>,\n",
        "        need: bool,\n",
        "        woken: &mut StoreWoken,\n",
        "    ): bool {\n",
        "        self.text != other.text\n",
        "    }\n",
        "}\n",
        "\n",
        "fun keep<T: Storable>(value: T): T {\n",
        "    value\n",
        "}\n",
    );
    assert_eq!(
        analyze_package(
            &[("main.vl", entry), ("model.vl", model)],
            "main.vl",
            Platform::Browser
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        run_package(&[("main.vl", entry), ("model.vl", model)], "main.vl"),
        "x\n"
    );
}

/// B367: B318 S4's ADMISSION MISS is reachable. The four-module reproducer —
/// the trait in `a`, a non-exported `impl` in `b`, a generic body in `c` that
/// imports only the trait, the entry importing `b` with `#(impl *)` — was once
/// reported to compile clean (which would have made the refusal dead code). On
/// this base it is refused, at `c`, naming the member, the providing module and
/// the declaring one, as visibility.md §3.5 writes the rule: a generic body
/// resolves under the file it was DECLARED in, so the entry's marker does not
/// reach it. `c`'s own `import pkg::b::{ #(impl *) };` — the fix the refusal
/// names — admits it.
#[test]
fn b367_a_generic_body_resolves_under_its_own_files_admission() {
    let files = |c_imports: &str| {
        vec![
            (
                "a.vl".to_string(),
                "export trait Speak {\n    fun speak(self): str;\n}\n".to_string(),
            ),
            (
                "b.vl".to_string(),
                "import pkg::a::Speak;\nexport struct Dog {}\nimpl Dog with Speak {\n    fun speak(self): str { \"woof\" }\n}\n"
                    .to_string(),
            ),
            (
                "c.vl".to_string(),
                format!(
                    "import pkg::a::Speak;\n{c_imports}export fun twice<T: Speak>(value: T): str {{ value.speak() + value.speak() }}\n"
                ),
            ),
            (
                "main.vl".to_string(),
                "import pkg::b::{ Dog, #(impl *) };\nimport pkg::c::twice;\nfun main() {\n    print(twice(Dog {}));\n}\nmain();\n"
                    .to_string(),
            ),
        ]
    };
    let refused_files = files("");
    let refused: Vec<(&str, &str)> = refused_files
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    let refusal = transform_package(&refused, "main.vl", Platform::default())
        .expect_err("`c` admits nothing from `b`: the entry's marker must not answer its body");
    assert!(
        refusal.contains("'speak' is provided by an `impl` in module `b`")
            && refusal.contains("module `c` does not admit it"),
        "{refusal}"
    );
    let admitted_files = files("import pkg::b::{ #(impl *) };\n");
    let admitted: Vec<(&str, &str)> = admitted_files
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    assert_eq!(run_package(&admitted, "main.vl"), "woofwoof\n");
}

/// B549, the process side: a node build importing `std::web::document`
/// without reaching it checks clean (the module is the process layer's).
#[test]
fn b549_a_node_build_importing_the_document_module_checks_clean() {
    let entry = "import std::web::document::check_shell;\n\nfun main() {}\n";
    assert_eq!(
        analyze_package(
            &[("main.vl", entry)],
            "main.vl",
            Platform::Node { version: 24 }
        ),
        Vec::<String>::new()
    );
}

/// B549, the browser side: the same import in a BROWSER build. `document.vl`
/// declares `@process` and imports `pkg::web::ui::{ render, escape_attribute,
/// escape_text }`; one program has one platform, so in a browser build that
/// import binds the BROWSER twin, which declares none of them, and the misses
/// were reported inside std. A file a build's platform excludes is not that
/// build's to check (B548, spec §11.3): clean.
#[test]
fn b549_a_browser_build_importing_the_document_module_checks_clean() {
    let entry = "import std::web::document::check_shell;\n\nfun main() {}\n";
    assert_eq!(
        analyze_package(&[("main.vl", entry)], "main.vl", Platform::Browser),
        Vec::<String>::new()
    );
}

/// B548's shape in user code: a node entry imports a function from a module
/// that declares `[platform("browser")] mod self;` and builds a `View` through
/// the `std::web::ui` twin. One program has one platform, so the twin import
/// binds the PROCESS `ui` in a node build — and the module's own fence was
/// walked against it, reporting the process twin's `view` as reached from a
/// browser-fenced body, with nothing reaching the module at all.
const B548_WIDGET: &str = concat!(
    "[platform(\"browser\")] mod self;\n\n",
    "import std::web::ui::{ View, view };\n\n",
    "export fun card(): View {\n\tview(\"div\")\n}\n",
);

#[test]
fn b548_a_browser_declared_module_over_a_twin_checks_clean_in_a_node_build() {
    let entry = "import pkg::widget::card;\n\nfun main() {}\n";
    for platform in [Platform::Node { version: 24 }, Platform::Browser] {
        assert_eq!(
            analyze_package(
                &[("main.vl", entry), ("widget.vl", B548_WIDGET)],
                "main.vl",
                platform
            ),
            Vec::<String>::new(),
            "{platform:?}"
        );
    }
}

/// …and REACHING it from the node entry is the one colouring error, at the
/// user's call — the module's own platform, not the twin it bound.
#[test]
fn b548_reaching_the_browser_declared_module_is_one_error_at_the_call() {
    let entry = "import pkg::widget::card;\n\nfun main() {\n\tlet _ = card();\n}\n";
    let errors = analyze_package_spanned(
        &[("main.vl", entry), ("widget.vl", B548_WIDGET)],
        "main.vl",
        Platform::Node { version: 24 },
    );
    assert_eq!(errors.len(), 1, "{errors:#?}");
    let (message, file, range) = &errors[0];
    assert!(
        message.starts_with("`card` requires the `browser` platform its file declares"),
        "{message}"
    );
    assert_eq!(file, "main.vl");
    assert_eq!(&entry[range.clone()], "card()");
}

/// The same fault through a FUNCTION fence in an undeclared module: the fence
/// is checked on every compile (spec §11.3), and in a node build the twin it
/// reaches is the process one. A twin is charged only to the host whose twin
/// it is — the browser fence is not charged for the process `view`.
#[test]
fn b548_a_function_fence_is_not_charged_for_the_builds_own_twin() {
    let widget = concat!(
        "import std::web::ui::{ View, view };\n\n",
        "[platform(\"browser\")]\n",
        "export fun card(): View {\n\tview(\"div\")\n}\n",
    );
    let entry = "import pkg::widget::card;\n\nfun main() {}\n";
    for platform in [Platform::Node { version: 24 }, Platform::Browser] {
        assert_eq!(
            analyze_package(
                &[("main.vl", entry), ("widget.vl", widget)],
                "main.vl",
                platform
            ),
            Vec::<String>::new(),
            "{platform:?}"
        );
    }
}

/// The rule's other edge: a module with NO twin is still charged to every
/// host the fence names. `std::fs` is `@process` wherever it is loaded, so a
/// browser fence reaching it is refused in a node build too (spec §11.3's
/// "on every compile").
#[test]
fn b548_a_fence_is_still_charged_for_a_single_platform_module() {
    let widget = concat!(
        "import std::fs::stat;\n\n",
        "[platform(\"browser\")]\n",
        "export fun probe(): bool {\n\tstat(\"x\").is_some()\n}\n",
    );
    let entry = "import pkg::widget::probe;\n\nfun main() {}\n";
    let errors = analyze_package(
        &[("main.vl", entry), ("widget.vl", widget)],
        "main.vl",
        Platform::Node { version: 24 },
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("reachable from `probe`, fenced")),
        "{errors:?}"
    );
}

/// F28: a declaration's promise is checked where its AUTHOR compiles. A
/// dependency's browser-declared file whose function reaches `std::fs` breaks
/// its own promise — reported when the dependency is compiled as the user's
/// own code, but no longer re-walked in every consumer's build, where it was
/// nothing the consumer could act on (and, once std's own modules declared
/// their platforms, 6 % of kolt's check). What the consumer's entry REACHES
/// is still judged, at the consumer's call.
#[test]
fn f28_a_dependencys_promise_is_not_rewalked_in_a_consumers_build() {
    const PAINT: &str = concat!(
        "[platform(\"browser\")] mod self;\n\n",
        "import std::fs::stat;\n\n",
        "export fun probe(): bool {\n\tstat(\"x\").is_some()\n}\n",
    );
    let widgets = || Dep {
        import_name: "widgets",
        files: &[
            ("lib.vl", "export import pkg::paint::probe;\n"),
            ("paint.vl", PAINT),
        ],
    };
    let import_only = analyze_workspace(
        "import widgets::probe;\nfun main() {}\n",
        &[widgets()],
        Platform::Node { version: 24 },
    );
    assert!(import_only.is_empty(), "{import_only:#?}");
    let reaching = analyze_workspace(
        "import widgets::probe;\nfun main() {\n\tlet _ = probe();\n}\n",
        &[widgets()],
        Platform::Node { version: 24 },
    );
    assert_eq!(reaching.len(), 1, "{reaching:#?}");
    assert!(
        reaching[0].starts_with("`probe` requires the `browser` platform its file declares"),
        "{reaching:#?}"
    );
    // The author's own compile still holds the promise.
    let own = analyze_package(
        &[
            ("main.vl", "import pkg::paint::probe;\nfun main() {}\n"),
            ("paint.vl", PAINT),
        ],
        "main.vl",
        Platform::Browser,
    );
    assert!(
        own.iter()
            .any(|error| error.contains("which its declaration `[platform(\"browser\")]` fences")),
        "{own:#?}"
    );
}

/// The checking half of spec §11.3 ("of the entries that reach the file only
/// those it admits type-check it"): a type error inside a browser-declared
/// module is the browser build's to report, not a node build's that merely
/// loads it — and the browser build does report it.
#[test]
fn f28_a_declared_module_is_checked_by_the_builds_it_admits() {
    let widget = concat!(
        "[platform(\"browser\")] mod self;\n\n",
        "export fun width(): i32 {\n\t\"wide\"\n}\n",
    );
    let entry = "import pkg::widget::width;\n\nfun main() {}\n";
    let files = [("main.vl", entry), ("widget.vl", widget)];
    assert_eq!(
        analyze_package(&files, "main.vl", Platform::Node { version: 24 }),
        Vec::<String>::new()
    );
    let browser = analyze_package_spanned(&files, "main.vl", Platform::Browser);
    assert_eq!(browser.len(), 1, "{browser:#?}");
    assert_eq!(browser[0].1, "widget.vl");
    assert!(browser[0].0.contains("Expected i32"), "{browser:#?}");
}

/// A miss on a module-qualified path (`ui::render`) raised by the world's
/// resolve is attributed to the file that wrote it — it claimed the entry, so
/// B549's `cannot find 'render' in module 'ui'` rendered with no location.
#[test]
fn a_qualified_module_member_miss_is_anchored_in_its_own_file() {
    let other = "export fun here(): i32 {\n\t1\n}\n";
    let user = concat!(
        "import pkg::other;\n\n",
        "export fun call(): i32 {\n\tother::missing()\n}\n",
    );
    let entry = "import pkg::user::call;\n\nfun main() {\n\tlet _ = call();\n}\n";
    let errors = analyze_package_spanned(
        &[("main.vl", entry), ("user.vl", user), ("other.vl", other)],
        "main.vl",
        Platform::default(),
    );
    let miss = errors
        .iter()
        .find(|(message, ..)| message.contains("cannot find 'missing' in module 'other'"))
        .unwrap_or_else(|| panic!("{errors:#?}"));
    assert_eq!(miss.1, "user.vl", "{errors:#?}");
    assert!(user[miss.2.clone()].contains("missing"), "{errors:#?}");
}

/// B560: the "import it first" steer spells a NESTED module by its full path
/// from the package root — `pkg::lib::thing::Thing`, not the leaf's
/// `pkg::thing::Thing`, which resolves nowhere — and the import it names
/// compiles when pasted.
#[test]
fn b560_the_import_steer_spells_a_nested_modules_full_path() {
    const THING: &str = "export struct Thing {\n\tn: i32,\n}\n\nexport fun make_thing(): Thing {\n\tThing { n = 1 }\n}\n";
    const HELPER: &str =
        "import pkg::lib::thing::make_thing;\n\nexport fun count(): i32 {\n\tmake_thing().n\n}\n";
    let entry = "import pkg::helper::count;\n\nfun main() {\n\tlet thing = Thing { n = count() };\n\tlet _ = thing.n;\n}\n";
    let errors = analyze_package(
        &[
            ("lib/thing.vl", THING),
            ("helper.vl", HELPER),
            ("main.vl", entry),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("import it first (`import pkg::lib::thing::Thing;`)")),
        "{errors:#?}"
    );
    let pasted = format!("import pkg::lib::thing::Thing;\n{entry}");
    let pasted: &'static str = Box::leak(pasted.into_boxed_str());
    let errors = analyze_package(
        &[
            ("lib/thing.vl", THING),
            ("helper.vl", HELPER),
            ("main.vl", pasted),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "the steer's import compiles: {errors:#?}"
    );
}

/// B560: two modules with the same LEAF name in different directories are two
/// homes, not one — the steer names neither rather than a path that is
/// neither's.
#[test]
fn b560_two_modules_sharing_a_leaf_name_are_ambiguous() {
    const THING: &str =
        "export struct Thing {\n\tn: i32,\n}\n\nexport fun make(): Thing {\n\tThing { n = 1 }\n}\n";
    const HELPER: &str = "import pkg::a::thing::make;\nimport pkg::b::thing::{ make as other };\n\nexport fun count(): i32 {\n\tmake().n + other().n\n}\n";
    let entry = "import pkg::helper::count;\n\nfun main() {\n\tlet thing = Thing { n = count() };\n\tlet _ = thing.n;\n}\n";
    let errors = analyze_package(
        &[
            ("a/thing.vl", THING),
            ("b/thing.vl", THING),
            ("helper.vl", HELPER),
            ("main.vl", entry),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.iter().any(|error| error.contains("Thing")),
        "the name still does not resolve: {errors:#?}"
    );
    assert!(
        !errors.iter().any(|error| error.contains("import it first")),
        "an ambiguous name is not steered toward one home: {errors:#?}"
    );
}

/// B560's std half: a type in a NESTED std module (`std::reactive::delta`'s
/// `ListCell`), loaded through another module, steers to a full path — since
/// B572 its shortest PUBLIC one, `std::reactive::ListCell`, which
/// `std::reactive` re-exports and the book writes (it said
/// `std::reactive::delta::ListCell`, the declaring module, before).
#[test]
fn b560_the_import_steer_spells_a_nested_std_modules_full_path() {
    const HELPER: &str = "import std::reactive::delta::ListCell;\n\nexport fun make(): ListCell<i32> {\n\tListCell::new()\n}\n";
    let entry = "import pkg::helper::make;\n\nfun main() {\n\tlet cell: ListCell<i32> = make();\n\tlet _ = cell;\n}\n";
    let errors = analyze_package(
        &[("helper.vl", HELPER), ("main.vl", entry)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| { error.contains("import it first (`import std::reactive::ListCell;`)") }),
        "{errors:#?}"
    );
}

/// B576's platform half (B573's root): a MODULE's diagnostic note names the
/// platform the build analyzes it under. The pre-entry resolve ran on the
/// analyzer's default platform, so a browser package's module was told it is
/// "analyzed under node" where the same call in the entry said "browser".
#[test]
fn b576_a_modules_twin_note_names_the_builds_platform() {
    let errors = analyze_package_raw(
        &[
            (
                "m.vl",
                "import std::web::ui::{ View, view };\n\nexport fun show(): str {\n\tlet v: View = view(\"div\");\n\tv.render()\n}\n",
            ),
            (
                "main.vl",
                "import std::io::print;\nimport pkg::m::show;\n\nfun main() {\n\tprint(show());\n}\n",
            ),
        ],
        "main.vl",
        Platform::Browser,
    );
    let notes: Vec<&str> = errors
        .iter()
        .filter_map(|error| error.note.as_ref().map(|note| note.msg.as_str()))
        .filter(|note| note.contains("this file is analyzed under"))
        .collect();
    assert!(
        !notes.is_empty()
            && notes
                .iter()
                .all(|note| note.contains("analyzed under browser")),
        "the module's note names the browser: {errors:#?}"
    );
}

/// Analyzes `entry` twice against the same package directory — the second
/// time under `second`, with the first analysis's world in the base cache —
/// and answers both diagnostic lists and the second analysis's census (B576:
/// a stored world may not render a fact that is the serving call's).
fn analyze_twice_under(
    files: &[(&str, &str)],
    entry: &str,
    platform: Platform,
    first: Workspace,
    second: Workspace,
) -> (Vec<Error>, Vec<Error>, vilan_core::incremental::Census) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!(
        "vilan_modres_twice_{}_{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    vilan_core::analyzer::base_cache_clear();
    let (_, first_errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &first,
    );
    let (_, second_errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &second,
    );
    let census = vilan_core::incremental::census();
    vilan_core::analyzer::base_cache_clear();
    let _ = std::fs::remove_dir_all(&dir);
    (first_errors, second_errors, census)
}

/// B576: the twin note's REASON clause is the serving call's. A module's note
/// is produced by the pre-entry resolve, which a stored world carries; the
/// call served that world renders its own `platform_reason` — never the one
/// the storing call had, and never none.
#[test]
fn b576_a_stored_worlds_twin_note_renders_the_serving_calls_reason() {
    let files = [
        (
            "m.vl",
            "import std::web::ui::{ View, view };\n\nexport fun show(): str {\n\tlet v: View = view(\"div\");\n\tv.render()\n}\n",
        ),
        (
            "main.vl",
            "import std::io::print;\nimport pkg::m::show;\n\nfun main() {\n\tprint(show());\n}\n",
        ),
    ];
    let reasoned = |reason: &str| Workspace {
        platform_reason: Some(reason.to_string()),
        ..Workspace::default()
    };
    let (first, second, census) = analyze_twice_under(
        &files,
        "main.vl",
        Platform::Browser,
        reasoned("the first call's reason"),
        reasoned("the second call's reason"),
    );
    assert!(
        census.base_hits == 1,
        "the second analysis is served the stored world: {census:?}"
    );
    let twin_note = |errors: &[Error]| -> String {
        errors
            .iter()
            .filter_map(|error| error.note.as_ref().map(|note| note.msg.clone()))
            .find(|note| note.contains("this file is analyzed under"))
            .unwrap_or_else(|| panic!("no twin note: {errors:#?}"))
    };
    let (first, second) = (twin_note(&first), twin_note(&second));
    assert!(
        first.contains("analyzed under browser: the first call's reason"),
        "the storing call renders its reason: {first}"
    );
    assert!(
        second.contains("analyzed under browser: the second call's reason")
            && !second.contains("first call"),
        "the served call renders ITS reason, not the stored world's: {second}"
    );
    assert!(
        !first.contains('\u{1}') && !second.contains('\u{1}'),
        "no publish mark leaks: {first} / {second}"
    );
}

/// B576's other unkeyed fact: the web-set steer names the REPAIR the serving
/// front end can take. A module's steer is the pre-entry resolve's; served
/// from a stored world to a toggle front end, it asks for the toggle.
#[test]
fn b576_a_stored_worlds_web_set_steer_names_the_serving_calls_repair() {
    let files = [
        (
            "m.vl",
            "export fun probe(): i32 {\n\tlet s = Signal::new(0);\n\t1\n}\n",
        ),
        (
            "main.vl",
            "import pkg::m::probe;\n\nfun main() {\n\tprint(probe());\n}\n",
        ),
    ];
    let repaired = |repair: PreludeRepair| Workspace {
        entry_prelude: base_prelude(),
        prelude_repair: repair,
        ..Workspace::default()
    };
    let (first, second, census) = analyze_twice_under(
        &files,
        "main.vl",
        Platform::Browser,
        repaired(PreludeRepair::Manifest),
        repaired(PreludeRepair::Toggle),
    );
    assert!(
        census.base_hits == 1,
        "the second analysis is served the stored world: {census:?}"
    );
    let steer = |errors: &[Error]| -> String {
        errors
            .iter()
            .map(|error| error.msg.clone())
            .find(|msg| msg.contains("in the prelude of the web set"))
            .unwrap_or_else(|| panic!("no web-set steer: {errors:#?}"))
    };
    let (first, second) = (steer(&first), steer(&second));
    assert!(
        first.contains("set `prelude = \"std::web::prelude\"` in vilan.toml"),
        "the manifest front end is told the manifest line: {first}"
    );
    assert!(
        second.contains("switch the playground's prelude to the web set")
            && !second.contains("vilan.toml"),
        "the toggle front end is told the toggle, from the same stored world: {second}"
    );
}

/// The sources an analysis of `entry` loaded, as the paths' strings — for
/// the pins about WHAT a program's seeds pull in.
fn loaded_sources(files: &[(&str, &str)], entry: &str, platform: Platform) -> Vec<String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!(
        "vilan_modres_loaded_{}_{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, _) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(platform),
        &Workspace::default(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    program
        .expect("the analysis produces a program")
        .sources
        .iter()
        .map(|path| path.display().to_string().replace('\\', "/"))
        .collect()
}

/// kolt's shape: the service file IMPORTS the store and holds a `Store<T>`
/// field, and no member returns a handle — the import rule seeded mirror for
/// it, the surface rule does not.
const A167_SERVICE_WITHOUT_STORE: &str = "import std::io::print;\nimport std::reactive::store::{ Storable, Store };\nimport std::shared::Shared;\n\n[derive(Storable)]\nstruct Global {\n\tcount: i32,\n}\n\n[service(PingClient)]\nstruct Ping {\n\tcalls: Shared<i32>,\n\tglobal: Store<Global>,\n}\n\nimpl Ping {\n\t[rpc]\n\tfun ping(self): i32 {\n\t\t1\n\t}\n}\n\nfun main() {\n\tprint(\"up\");\n}\n";

const A167_SERVICE_WITH_STORE: &str = "import std::io::print;\nimport std::reactive::store::{ Storable, Store };\nimport std::shared::Shared;\n\n[derive(Storable)]\nstruct Global {\n\tcount: i32,\n}\n\n[service(GlobalClient)]\nstruct Api {\n\tglobal: Store<Global>,\n}\n\nimpl Api {\n\t[rpc]\n\tfun global(self): Store<Global> {\n\t\tself.global\n\t}\n}\n\nfun main() {\n\tprint(\"up\");\n}\n";

/// A167 / C3b: a `[service]` whose surface returns no store handle loads
/// `std::rpc` and NOT `std::rpc::mirror` — the seed is keyed on the surface,
/// not on the file importing the store (kolt's service file imports it for a
/// field and paid mirror's 1,409 lines on every keystroke).
#[test]
fn a167_a_service_without_a_store_return_does_not_load_rpc_mirror() {
    let sources = loaded_sources(
        &[("main.vl", A167_SERVICE_WITHOUT_STORE)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        sources.iter().any(|path| path.ends_with("/std/src/rpc.vl")),
        "the service seeds std::rpc: {sources:#?}"
    );
    assert!(
        !sources.iter().any(|path| path.ends_with("/rpc/mirror.vl")),
        "a service returning no store handle must not load std::rpc::mirror: {sources:#?}"
    );
}

/// The control: a surface returning `Store<T>` seeds `std::rpc::mirror`.
#[test]
fn a167_a_service_returning_a_store_loads_rpc_mirror() {
    let sources = loaded_sources(
        &[("main.vl", A167_SERVICE_WITH_STORE)],
        "main.vl",
        Platform::default(),
    );
    assert!(
        sources.iter().any(|path| path.ends_with("/rpc/mirror.vl")),
        "a service returning a store handle seeds std::rpc::mirror: {sources:#?}"
    );
}

/// B572: a std name a facade re-exports is steered to the facade, not to the
/// internal module that declares it — `Store` and `StoreSome` are declared in
/// `std::reactive::store_core` and re-exported by `std::reactive::store`, the
/// one module a program imports. Both when the declaring module is LOADED
/// (through another module's import) and when nothing loaded it, and the
/// statement the steer names compiles when pasted.
#[test]
fn b572_a_reexported_std_name_is_steered_to_its_public_module() {
    const HELPER: &str = "import std::reactive::store::Store;\n\nexport fun make(): Store<i32> {\n\tStore::new(1)\n}\n";
    let loaded = "import pkg::helper::make;\n\nfun main() {\n\tlet store: Store<i32> = make();\n\tlet _ = store;\n}\n";
    let unloaded = "fun take(handle: StoreSome<i32>) {\n\tlet _ = handle;\n}\n\nfun main() {}\n";
    for (entry, name) in [(loaded, "Store"), (unloaded, "StoreSome")] {
        let errors = analyze_package(
            &[("helper.vl", HELPER), ("main.vl", entry)],
            "main.vl",
            Platform::default(),
        );
        let steer = format!("import it first (`import std::reactive::store::{name};`)");
        assert!(
            errors.iter().any(|error| error.contains(&steer)),
            "`{name}`: {errors:#?}"
        );
        assert!(
            !errors.iter().any(|error| error.contains("store_core")),
            "never the internal module: {errors:#?}"
        );
        let pasted = format!("import std::reactive::store::{name};\n{entry}");
        let pasted: &'static str = Box::leak(pasted.into_boxed_str());
        let errors = analyze_package(
            &[("helper.vl", HELPER), ("main.vl", pasted)],
            "main.vl",
            Platform::default(),
        );
        assert!(
            errors.is_empty(),
            "the steer's import compiles: {errors:#?}"
        );
    }
}

/// B561: B535's trait-scope refusal spells a trait in a NESTED package
/// module at its full path (`pkg::geo::shapes::Area`) — `import_path_of` read
/// the module's leaf and wrote `pkg::shapes::Area`, an import that resolves
/// nowhere — and the statement it names compiles when pasted.
#[test]
fn b561_a_nested_package_traits_import_is_spelled_at_its_full_path() {
    const SHAPES: &str = "export trait Area {\n\tfun area(self): i32;\n}\n\nexport impl i32 with Area {\n\tfun area(self): i32 {\n\t\tself * self\n\t}\n}\n";
    const HELPER: &str =
        "import pkg::geo::shapes::Area;\n\nexport fun twice(x: i32): i32 {\n\tx.area() * 2\n}\n";
    let entry = "import pkg::helper::twice;\n\nfun main() {\n\tlet _ = twice(2) + 3.area();\n}\n";
    let errors = analyze_package(
        &[
            ("geo/shapes.vl", SHAPES),
            ("helper.vl", HELPER),
            ("main.vl", entry),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("Import it (`import pkg::geo::shapes::Area;`)")),
        "{errors:#?}"
    );
    let pasted = format!("import pkg::geo::shapes::Area;\n{entry}");
    let pasted: &'static str = Box::leak(pasted.into_boxed_str());
    let errors = analyze_package(
        &[
            ("geo/shapes.vl", SHAPES),
            ("helper.vl", HELPER),
            ("main.vl", pasted),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        errors.is_empty(),
        "the refusal's import compiles: {errors:#?}"
    );
}

// --- B585: `resolve_world`'s static-path refusals in a module are anchored -----

/// B585: the static-member arms of `resolve_world` pushed with no attribution,
/// so a refusal raised inside a MODULE rendered against whichever file was
/// walked last (std's `lib.vl`, with std's comment text under the label).
/// Each arm now anchors at its own expression; one helper, one pin per arm.
fn b585_refusal_is_anchored_in_the_module(user: &str, message_part: &str) {
    let entry = "import pkg::user::call;\n\nfun main() {\n\tlet _ = call(1);\n}\n";
    let errors = analyze_package_spanned(
        &[("main.vl", entry), ("user.vl", user)],
        "main.vl",
        Platform::default(),
    );
    let refusal = errors
        .iter()
        .find(|(message, ..)| message.contains(message_part))
        .unwrap_or_else(|| panic!("no `{message_part}` refusal: {errors:#?}"));
    assert_eq!(refusal.1, "user.vl", "{errors:#?}");
    assert!(
        refusal.2.end <= user.len() && !user[refusal.2.clone()].trim().is_empty(),
        "the span indexes user.vl's own text: {errors:#?}"
    );
}

#[test]
fn b585_an_unconstrained_parameters_static_miss_is_anchored_in_its_module() {
    b585_refusal_is_anchored_in_the_module(
        "export fun call<T>(value: T): i32 {\n\tlet _ = T::missing();\n\t1\n}\n",
        "cannot access 'missing' on an unconstrained type parameter",
    );
}

#[test]
fn b585_a_types_static_miss_is_anchored_in_its_module() {
    b585_refusal_is_anchored_in_the_module(
        "import std::option::Option;\n\nexport fun call(value: i32): i32 {\n\tlet _ = Option::nothing_here();\n\tvalue\n}\n",
        "cannot find 'nothing_here' in Option",
    );
}

#[test]
fn b585_a_bounded_parameters_static_miss_is_anchored_in_its_module() {
    b585_refusal_is_anchored_in_the_module(
        "import std::display::Display;\n\nexport fun call<T: Display>(value: T): i32 {\n\tlet _ = T::missing();\n\t1\n}\n",
        "no bound of this type parameter (Display) has a member 'missing'",
    );
}

#[test]
fn b585_a_bodyless_associated_function_is_anchored_in_its_module() {
    b585_refusal_is_anchored_in_the_module(
        "trait Make {\n\tfun make(): i32;\n}\n\nexport fun call(value: i32): i32 {\n\tMake::make() + value\n}\n",
        "'Make::make' has no default body",
    );
}

#[test]
fn b585_an_ambiguous_static_is_anchored_in_its_module() {
    b585_refusal_is_anchored_in_the_module(
        "trait A {\n\tfun make(): i32;\n}\n\ntrait B {\n\tfun make(): i32;\n}\n\nstruct Thing {}\n\nimpl Thing with A {\n\tfun make(): i32 {\n\t\t1\n\t}\n}\n\nimpl Thing with B {\n\tfun make(): i32 {\n\t\t2\n\t}\n}\n\nexport fun call(value: i32): i32 {\n\tThing::make() + value\n}\n",
        "'make' is ambiguous on 'Thing'",
    );
}

#[test]
fn b585_a_trait_member_on_the_types_path_is_anchored_in_its_module() {
    b585_refusal_is_anchored_in_the_module(
        "trait Greet {\n\tfun hello(self): str;\n}\n\nstruct Thing {}\n\nimpl Thing with Greet {\n\tfun hello(self): str {\n\t\t\"hi\"\n\t}\n}\n\nexport fun call(value: i32): i32 {\n\tlet _ = Thing::hello(Thing {});\n\tvalue\n}\n",
        "'hello' is not an inherent member of 'Thing'",
    );
}

// --- M144: std's ids are a function of the std module set alone --------------

/// Analyzes a package and hands back its program (the entry's text is leaked,
/// as every analysis's is) with the package's directory, which the caller
/// removes.
fn analyze_package_program(
    files: &[(&str, &str)],
    entry: &str,
) -> (vilan_core::analyzer::Program<'static>, PathBuf) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::root().join(format!("vilan_m144_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (relative, contents) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let entry_path = dir.join(entry);
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &dir,
        &entry_path,
        Some(Platform::default()),
        &Workspace::default(),
    );
    assert!(
        errors.is_empty(),
        "the fixture must analyze cleanly: {errors:?}"
    );
    (program.expect("a program"), dir)
}

/// Every std function of `program`, as `(name, id)` rows sorted by name — the
/// std half of the entity lane, which M144 makes a function of the std set.
fn std_function_ids(program: &vilan_core::analyzer::Program<'_>) -> Vec<(String, u32)> {
    let mut rows: Vec<(String, u32)> = program
        .functions
        .iter()
        .filter(|(id, _)| {
            program
                .source_of(**id)
                .is_some_and(|source| program.std_sources.contains(&source))
        })
        .map(|(id, function)| (function.name.to_string(), id.0))
        .collect();
    rows.sort();
    rows
}

const M144_ENTRY_SINGLE: &str =
    "import std::path::basename;\n\nfun main() {\n\tprint(basename(\"/x/y.txt\"));\n}\n";
const M144_ENTRY_PACKAGE: &str = "import std::path::basename;\nimport pkg::b::two;\nimport pkg::c::three;\n\nfun main() {\n\tprint(basename(\"/x/y.txt\"));\n\tprint(two() + three());\n}\n";

/// M144 (std-prefix P3's first step): a std item's entity id is the same in a
/// single-file program and beside two sibling modules of the same std set.
/// Before it, every module node of the program registered before any walk, so
/// std's walk ids moved with the package's module count (`basename` was
/// `Id(8149)` alone and `Id(8151)` beside two siblings — incr-51c's repro), and
/// the native backend, whose names carry ids, emitted two programs for one
/// std. Now the package's nodes mint after std has walked.
#[test]
fn m144_a_std_items_id_does_not_move_with_the_packages_module_count() {
    let (single, single_dir) =
        analyze_package_program(&[("main.vl", M144_ENTRY_SINGLE)], "main.vl");
    let (package, package_dir) = analyze_package_program(
        &[
            ("main.vl", M144_ENTRY_PACKAGE),
            ("b.vl", "export fun two(): i32 {\n\t2\n}\n"),
            ("c.vl", "export fun three(): i32 {\n\t3\n}\n"),
        ],
        "main.vl",
    );
    let single_std = std_function_ids(&single);
    let package_std = std_function_ids(&package);
    let basename = |rows: &[(String, u32)]| {
        rows.iter()
            .find(|(name, _)| name == "basename")
            .map(|(_, id)| *id)
            .expect("std::path::basename is loaded")
    };
    assert_eq!(
        basename(&single_std),
        basename(&package_std),
        "`basename` must have one id whatever the package around std"
    );
    assert_eq!(
        single_std, package_std,
        "every std function's id must be a function of the std set alone"
    );
    // The package's own nodes come AFTER every std entity: the two sibling
    // modules' entities sit past std's last function.
    let std_last = package_std
        .iter()
        .map(|(_, id)| *id)
        .max()
        .expect("std functions");
    let (two, _) = package
        .functions
        .iter()
        .find(|(_, function)| function.name == "two")
        .expect("pkg::b::two");
    assert!(
        two.0 > std_last,
        "a package item ({}) must be minted after std's last entity ({std_last})",
        two.0
    );
    let _ = std::fs::remove_dir_all(single_dir);
    let _ = std::fs::remove_dir_all(package_dir);
}

// --- A182: a plain import admits the LEAF module's blocks only ---------------
//
// `import-foundation.md` §2 row 1, §8 (RULED 2026-11-03, part B "B1-leaf"). A
// plain `import a::b::c;` carries the blocks of the module its leaf stands in
// — `b`'s for an item `c`, `c`'s for a module — and never a directory body
// ABOVE it: `a.vl`'s blocks arrive through a statement that names `a`, or
// through a prelude that re-exports the admission. Until A182 the path's
// directory bodies were carried too: the one term of the elaboration the
// surface never wrote.

/// `thing.vl` declares `Thing`; the DIRECTORY BODY `a.vl` extends it (and
/// declares a type of its own, `Home`, with its own block); `a/b.vl` is a
/// child with a plain function.
fn a182_files(main: &str) -> Vec<(&str, &str)> {
    vec![
        ("thing.vl", "export struct Thing {\n\tn: i32,\n}\n"),
        (
            "a.vl",
            "import pkg::thing::Thing;\n\n\
             export impl Thing {\n\tfun bump(self): i32 {\n\t\tself.n + 1\n\t}\n}\n\n\
             export struct Home {\n\tn: i32,\n}\n\n\
             export impl Home {\n\tfun home(self): i32 {\n\t\tself.n\n\t}\n}\n",
        ),
        (
            "a/b.vl",
            "import pkg::a::Home;\nimport pkg::thing::Thing;\n\n\
             export struct Other {\n\tn: i32,\n}\n\n\
             export impl Other {\n\tfun other(self): i32 {\n\t\tself.n\n\t}\n}\n\n\
             export fun helper(): i32 {\n\t2\n}\n\n\
             export fun made(): Home {\n\tHome { n = 3 }\n}\n",
        ),
        ("main.vl", main),
    ]
}

fn a182_diagnostics(main: &str) -> Vec<String> {
    analyze_under_prelude(
        PreludeSpec::default(),
        &a182_files(main),
        "main.vl",
        Platform::default(),
    )
}

/// A directory body's EXTENSION block no longer reaches a file that imports a
/// CHILD of the directory: `main.vl` imports `pkg::a::b::helper` and nothing
/// that names `a`, so `bump` (written in `a.vl`) is refused, naming the
/// module and the selector that admits the block. Red before A182: the path
/// `a::b` carried `a.vl`.
#[test]
fn a182_a_directory_bodys_block_does_not_reach_a_childs_importer() {
    let diagnostics = a182_diagnostics(
        "import pkg::thing::Thing;\nimport pkg::a::b::helper;\n\n\
         fun main() {\n\tprint(Thing { n = helper() }.bump());\n}\nmain();\n",
    );
    assert!(
        diagnostics.iter().any(|message| message
            .contains("`bump` comes from the `impl Thing` block in `pkg::a`")
            && message.ends_with("Import it (`import pkg::a::(impl pkg::thing::Thing);`)")),
        "{diagnostics:?}"
    );
}

/// The explicit import of the directory does admit it — the module whole, a
/// name from it, or the selector the refusal names.
#[test]
fn a182_an_explicit_import_of_the_directory_admits_its_blocks() {
    for admits in [
        "import pkg::a;\n",
        "import pkg::a::Home;\n",
        "import pkg::a::(impl pkg::thing::Thing);\n",
        "import pkg::a::(impl *);\n",
    ] {
        let diagnostics = a182_diagnostics(&format!(
            "import pkg::thing::Thing;\nimport pkg::a::b::helper;\n{admits}\n\
             fun main() {{\n\tprint(Thing {{ n = helper() }}.bump());\n}}\nmain();\n"
        ));
        assert!(diagnostics.is_empty(), "{admits}: {diagnostics:?}");
    }
}

/// The package PRELUDE is the place a package admits its extension blocks
/// once (Q8): a prelude module that re-exports the admission — `export import
/// pkg::a::(impl pkg::thing::Thing);` — admits `bump` to a file that imports
/// nothing from `a`. Without the line the same file is refused.
#[test]
fn a182_a_prelude_that_reexports_the_admission_admits_the_block() {
    let main = "import pkg::thing::Thing;\nimport pkg::a::b::helper;\n\n\
                fun main() {\n\tprint(Thing { n = helper() }.bump());\n}\nmain();\n";
    let analyze = |prelude: &str| {
        let mut files = a182_files(main);
        files.push(("prelude.vl", prelude));
        analyze_under_prelude(
            PreludeSpec::Module("pkg::prelude".to_string()),
            &files,
            "main.vl",
            Platform::default(),
        )
    };
    let admitted =
        analyze("export import std::io::print;\nexport import pkg::a::(impl pkg::thing::Thing);\n");
    assert!(admitted.is_empty(), "{admitted:?}");
    let refused = analyze("export import std::io::print;\n");
    assert!(
        refused
            .iter()
            .any(|message| message.contains("`bump` comes from the `impl Thing` block in `pkg::a`")),
        "{refused:?}"
    );
}

/// Q8: a re-exported admission travels to ANY importer of the re-exporting
/// module, not only through a prelude — a re-export is "as if declared here".
#[test]
fn a182_a_reexported_admission_travels_to_an_importer() {
    let mut files = a182_files(
        "import pkg::thing::Thing;\nimport pkg::admit::nothing;\n\n\
         fun main() {\n\tprint(Thing { n = nothing() }.bump());\n}\nmain();\n",
    );
    files.push((
        "admit.vl",
        "export import pkg::a::(impl pkg::thing::Thing);\n\nexport fun nothing(): i32 {\n\t0\n}\n",
    ));
    let diagnostics = analyze_under_prelude(
        PreludeSpec::default(),
        &files,
        "main.vl",
        Platform::default(),
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// Adding a selector to a plain statement drops nothing it did not name: the
/// set `a::b::{ made, (impl Other) }` restricts `b`'s blocks to `Other`'s, and
/// says nothing about `a.vl` — so `Home`'s own block, reached through the
/// value `made()` returns, still resolves. Red before A182: the statement
/// carried `a.vl` along its path and its selector declined `home`.
#[test]
fn a182_a_selector_beside_a_plain_name_drops_nothing_it_did_not_name() {
    let diagnostics = a182_diagnostics(
        "import pkg::a::b::{ made, Other, (impl Other) };\n\n\
         fun main() {\n\tprint(made().home() + Other { n = 1 }.other());\n}\nmain();\n",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    // And the selector still narrows the module it DOES name.
    let diagnostics = a182_diagnostics(
        "import pkg::a::b::{ made, Other, (impl pkg::a::Home) };\n\n\
         fun main() {\n\tprint(Other { n = 1 }.other());\n}\nmain();\n",
    );
    assert!(
        diagnostics
            .iter()
            .any(|message| message.contains("'other' is provided by an `impl` in module `b`")),
        "{diagnostics:?}"
    );
}

/// A182 (Q8): `export import m::*;` re-publishes every name `m` publishes, so
/// a package prelude that EXTENDS std's set is two lines — the glob and the
/// package's admissions. Here the base set (`Option`, `Some`, `None`, `print`)
/// arrives through the glob and `bump` through the admission.
#[test]
fn a182_a_two_line_prelude_globs_std_and_admits_the_packages_blocks() {
    let main = "import pkg::thing::Thing;\nimport pkg::a::b::helper;\n\n\
                fun main() {\n\tlet found: Option<i32> = [1, 2].get(0);\n\tmatch found {\n\
                \t\tSome(let n) => print(Thing { n = n + helper() }.bump()),\n\
                \t\tNone => print(0),\n\t}\n}\nmain();\n";
    let analyze = |prelude: &str| {
        let mut files = a182_files(main);
        files.push(("prelude.vl", prelude));
        analyze_under_prelude(
            PreludeSpec::Module("pkg::prelude".to_string()),
            &files,
            "main.vl",
            Platform::default(),
        )
    };
    let two_lines = analyze(
        "export import std::prelude::*;\nexport import pkg::a::(impl pkg::thing::Thing);\n",
    );
    assert!(two_lines.is_empty(), "{two_lines:?}");
    // Without the glob the base set is gone — the prelude REPLACES std's.
    let without = analyze("export import pkg::a::(impl pkg::thing::Thing);\n");
    assert!(
        without
            .iter()
            .any(|message| message.contains("cannot find type 'Option'")),
        "{without:?}"
    );
}

/// A glob is a RE-EXPORT and nothing else: a plain `import m::*;` is refused
/// at the `*`, naming the re-export; a glob over something that is not a
/// module is refused naming what it is.
#[test]
fn a182_a_glob_is_written_only_as_a_reexport_of_a_module() {
    let plain = analyze_under_prelude(
        PreludeSpec::default(),
        &[("main.vl", "import std::prelude::*;\n\nfun main() {}\n")],
        "main.vl",
        Platform::default(),
    );
    assert_eq!(
        plain,
        [
            "`::*` names every export of a module, and is written only as a RE-EXPORT — \
          `export import m::*;` publishes them from this module, as a package prelude does: \
          import the names this file uses"
        ]
    );
    let not_a_module = analyze_under_prelude(
        PreludeSpec::default(),
        &[
            ("glob.vl", "export import std::option::Option::*;\n"),
            ("main.vl", "import pkg::glob;\n\nfun main() {}\n"),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(
        not_a_module.iter().any(|message| message
            == "`std::option::Option::*` re-exports a MODULE's names, and \
                `std::option::Option` is not a module: re-export the names it holds one by one"),
        "{not_a_module:?}"
    );
}

/// B711: a key's root may be written through its module (`model::Task.title`),
/// and its step's owner is the declaring file's (`model.vl::Task`), so the
/// same-named struct of another file makes a different step.
#[test]
fn keys_a_module_qualified_root_is_a_key() {
    let stdout = run_package(
        &[
            (
                "main.vl",
                "import pkg::model;\n\
                 struct Task { title: str }\n\
                 fun main() {\n\
                 \tlet t = model::Task { title = \"x\" };\n\
                 \tprint(t[model::Task.title]);\n\
                 \tprint(model::Task.title.path().steps()[0].owner());\n\
                 \tprint(model::Task.title.path() == Task.title.path());\n\
                 }\n",
            ),
            ("model.vl", "export struct Task { title: str }\n"),
        ],
        "main.vl",
    );
    assert_eq!(stdout, "x\nmodel.vl::Task\nfalse\n");
}

// --- M211: `std::key` loads on demand -----------------------------------------
//
// `Key` is ambient (the base and web preludes publish it), but its module loads
// only for a program some file of which may need it: one that writes `Key`,
// `KeyPath` or `KeyStep`, a field read off a name that is not lower-case (a key
// literal `Task.title`), a lower-case struct or alias that could root one, or a
// `[field_syntax]` method — in the entry, a package module, a dependency, or
// what a macro generated. `Program::key_struct_id` says whether it loaded.

/// What one M211 analysis answers: whether `std::key` loaded, the
/// diagnostics, and the program's stdout when it was clean and `run` asked.
struct KeyLoad {
    loaded: bool,
    errors: Vec<String>,
    stdout: Option<String>,
    /// The program's interface fingerprints by item (B711 S3a).
    interface: std::collections::BTreeMap<String, u64>,
}

/// Lays `files` out as the entry package (with `main.vl` its entry) beside
/// `deps`, analyzes under `prelude` on `platform`, and answers [`KeyLoad`].
fn key_load(
    prelude: PreludeSpec,
    files: &[(&str, &str)],
    deps: &[Dep],
    platform: Platform,
    run: bool,
) -> KeyLoad {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = scratch::root().join(format!("vilan_m211_{}_{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    for (relative, contents) in files {
        let path = app_dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let mut packages = Vec::new();
    let mut entry_dependencies = Vec::new();
    for (index, dep) in deps.iter().enumerate() {
        let dep_root = root.join(dep.import_name);
        for (relative, contents) in dep.files {
            let path = dep_root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
        packages.push(PackageSpec {
            base_root: dep_root,
            layers: Vec::new(),
            dependencies: Vec::new(),
            surface: true,
            member: false,
            prelude: Default::default(),
        });
        entry_dependencies.push((dep.import_name.to_string(), index));
    }
    let workspace = Workspace {
        packages,
        entry_dependencies,
        entry_prelude: prelude,
        ..Workspace::default()
    };
    let entry_path = app_dir.join("main.vl");
    let source = std::fs::read_to_string(&entry_path).unwrap();
    let leaked: &'static str = Box::leak(source.into_boxed_str());
    let (program, errors) = analyze_source(
        leaked,
        &std_spec(),
        &app_dir,
        &entry_path,
        Some(platform),
        &workspace,
    );
    let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
    let loaded = program
        .as_ref()
        .is_some_and(|program| program.key_struct_id.is_some());
    let interface = program
        .as_ref()
        .map(|program| vilan_core::incremental::fingerprints(program).items)
        .unwrap_or_default();
    let stdout = match (run, program) {
        (true, Some(program)) if errors.is_empty() => Some(run_node(
            &vilan_core::transform(&program, &vilan_core::BuildOptions::default())
                .expect("the program emits"),
        )),
        _ => None,
    };
    let _ = std::fs::remove_dir_all(&root);
    KeyLoad {
        loaded,
        errors,
        stdout,
        interface,
    }
}

/// [`key_load`] for a single-file program under the base prelude, run.
fn key_load_entry(entry: &str) -> KeyLoad {
    key_load(
        base_prelude(),
        &[("main.vl", entry)],
        &[],
        Platform::default(),
        true,
    )
}

/// Asserts the analysis was clean and loaded `std::key`, and answers stdout.
fn assert_loads_key(load: KeyLoad) -> String {
    assert!(load.errors.is_empty(), "{:#?}", load.errors);
    assert!(load.loaded, "`std::key` should have loaded");
    load.stdout.unwrap_or_default()
}

const M211_TASK: &str =
    "struct Meta {\n\towner: str,\n}\n\nstruct Task {\n\ttitle: str,\n\tmeta: Meta,\n}\n";

#[test]
fn m211_a_program_with_no_key_does_not_load_std_key() {
    let load = key_load_entry(&format!(
        "{M211_TASK}\nfun main() {{\n\tlet t = Task {{ title = \"a\", meta = Meta {{ owner = \"b\" }} }};\n\
         \tlet owner = t.meta.owner;\n\tprint(t.title + owner);\n}}\n"
    ));
    assert!(load.errors.is_empty(), "{:#?}", load.errors);
    assert!(!load.loaded, "a program with no key loaded `std::key`");
    assert_eq!(load.stdout.as_deref(), Some("ab\n"));
}

/// A key literal is a key with no `Key` written anywhere.
#[test]
fn m211_a_key_literal_alone_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_TASK}\nfun main() {{\n\tlet t = Task {{ title = \"a\", meta = Meta {{ owner = \"b\" }} }};\n\
         \tlet k = Task.title;\n\tprint(t[k]);\n}}\n"
    )));
    assert_eq!(stdout, "a\n");
}

#[test]
fn m211_a_path_key_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_TASK}\nfun main() {{\n\tmut t = Task {{ title = \"a\", meta = Meta {{ owner = \"b\" }} }};\n\
         \tt[Task.meta.owner] = \"c\";\n\tprint(t.meta.owner);\n}}\n"
    )));
    assert_eq!(stdout, "c\n");
}

/// `Key` written only in a signature, the function never called.
#[test]
fn m211_key_only_in_a_signature_loads_std_key() {
    assert_loads_key(key_load_entry(&format!(
        "{M211_TASK}\nfun read(t: Task, k: Key<Task, str>): str {{\n\tt[k]\n}}\n\nfun main() {{\n\tprint(\"x\");\n}}\n"
    )));
}

/// `KeyPath` written without its import is the same miss it always was — with
/// the module loaded, so the steer to its import names it.
#[test]
fn m211_key_path_written_without_its_import_loads_std_key() {
    let load = key_load_entry("fun f(path: KeyPath) {}\n\nfun main() {}\n");
    assert!(load.loaded);
    assert!(!load.errors.is_empty());
}

/// `s[k]` in a file that writes no key at all: the key arrives as a parameter,
/// and the module that made it seeds the load.
#[test]
fn m211_a_subscript_through_a_received_key_loads_std_key() {
    let stdout = assert_loads_key(key_load(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::model::{ Task, title_key };\n\
                 fun read(t: Task): str {\n\tlet k = title_key();\n\tt[k]\n}\n\
                 fun main() {\n\tprint(read(Task { title = \"t\" }));\n}\n",
            ),
            (
                "model.vl",
                "export struct Task {\n\ttitle: str,\n}\n\
                 export fun title_key(): Key<Task, str> {\n\tTask.title\n}\n",
            ),
        ],
        &[],
        Platform::default(),
        true,
    ));
    assert_eq!(stdout, "t\n");
}

/// A `[field_syntax]` method in one module; the reads through it in a file
/// that writes no key.
#[test]
fn m211_a_field_syntax_method_loads_std_key() {
    let stdout = assert_loads_key(key_load(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::handle::{ Box, User };\n\
                 fun main() {\n\tlet b = Box { user = User { name = \"n\" } };\n\tprint(b.name);\n}\n",
            ),
            (
                "handle.vl",
                "export struct User {\n\tname: str,\n}\n\
                 export struct Box {\n\tuser: User,\n}\n\
                 export impl Box {\n\t[field_syntax]\n\tfun at<U>(self, key: Key<User, U>): U {\n\t\tself.user[key]\n\t}\n}\n",
            ),
        ],
        &[],
        Platform::default(),
        true,
    ));
    assert_eq!(stdout, "n\n");
}

/// A key written only inside a dependency's module, and only in a
/// dependency's `lib.vl` surface.
#[test]
fn m211_a_key_only_inside_a_dependency_loads_std_key() {
    let module = Dep {
        import_name: "common",
        files: &[
            ("lib.vl", "export import pkg::model::{ Task, title_of };\n"),
            (
                "model.vl",
                "export struct Task {\n\ttitle: str,\n}\n\
                 export fun title_of(t: Task): str {\n\tt[Task.title]\n}\n",
            ),
        ],
    };
    let entry = "import common::{ Task, title_of };\n\
                 fun main() {\n\tprint(title_of(Task { title = \"d\" }));\n}\n";
    let stdout = assert_loads_key(key_load(
        base_prelude(),
        &[("main.vl", entry)],
        &[module],
        Platform::default(),
        true,
    ));
    assert_eq!(stdout, "d\n");
    let surface = Dep {
        import_name: "common",
        files: &[(
            "lib.vl",
            "export struct Task {\n\ttitle: str,\n}\n\
             export fun title_of(t: Task): str {\n\tt[Task.title]\n}\n",
        )],
    };
    let stdout = assert_loads_key(key_load(
        base_prelude(),
        &[("main.vl", entry)],
        &[surface],
        Platform::default(),
        true,
    ));
    assert_eq!(stdout, "d\n");
}

/// A macro that writes `Seed.unused` into its output: the defining file and
/// the annotated one write no key (the literal is inside a string), the
/// generated code does.
const M211_KEY_MACRO: &str = concat!(
    "macro fun keyed(item: Item): Source {\n",
    "    import macro_std::source;\n",
    "    import macro_std::meta::{ Item, Source };\n",
    "\n",
    "    source(\"fun read_unused(s: Seed): i32 {\\ns[Seed.unused]\\n}\\n\")\n",
    "}\n",
);

#[test]
fn m211_a_key_only_in_macro_output_loads_std_key() {
    let entry = format!(
        "{M211_KEY_MACRO}\n[keyed]\nstruct Seed {{\n    unused: i32,\n}}\n\n\
         fun main() {{\n    print(read_unused(Seed {{ unused = 7 }}));\n}}\n"
    );
    assert_eq!(assert_loads_key(key_load_entry(&entry)), "7\n");
    // The same expansion in an imported module.
    let module =
        format!("export *;\n\n{M211_KEY_MACRO}\n[keyed]\nstruct Seed {{\n    unused: i32,\n}}\n");
    let stdout = assert_loads_key(key_load(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::seeds::{ Seed, read_unused };\n\
                 fun main() {\n    print(read_unused(Seed { unused = 8 }));\n}\n",
            ),
            ("seeds.vl", &module),
        ],
        &[],
        Platform::default(),
        true,
    ));
    assert_eq!(stdout, "8\n");
}

/// A struct named in lower case roots a key literal the spelling test cannot
/// see, so its declaration seeds the module; so does a lower-case alias of an
/// upper-case name.
#[test]
fn m211_a_lower_case_root_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(
        "struct point {\n\tx: i32,\n}\n\nfun main() {\n\tlet p = point { x = 3 };\n\tprint(p[point.x]);\n}\n",
    ));
    assert_eq!(stdout, "3\n");
    let stdout = assert_loads_key(key_load(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::model::Task as task;\n\
                 fun main() {\n\tlet t = task { title = \"l\" };\n\tprint(t[task.title]);\n}\n",
            ),
            ("model.vl", "export struct Task {\n\ttitle: str,\n}\n"),
        ],
        &[],
        Platform::default(),
        true,
    ));
    assert_eq!(stdout, "l\n");
}

/// The seed's false positives: a field read off an upper-case module binding
/// loads the module and changes nothing else.
#[test]
fn m211_an_upper_case_value_s_field_read_loads_std_key_and_means_what_it_did() {
    let stdout = assert_loads_key(key_load_entry(
        "struct Limits {\n\tmax: i32,\n}\n\nlet LIMITS: Limits = Limits { max = 9 };\n\n\
         fun main() {\n\tprint(LIMITS.max);\n}\n",
    ));
    assert_eq!(stdout, "9\n");
}

/// A key literal on an external type is refused with the same words whether
/// `std::key` loaded or not — here it does not (`i32` is lower-case and
/// bodyless, so nothing seeds it).
#[test]
fn m211_a_key_refusal_needs_no_std_key() {
    let load = key_load_entry("fun main() {\n\tlet a = i32.max;\n}\n");
    assert!(!load.loaded);
    assert_eq!(
        load.errors,
        vec![
            "a key reaches only struct fields: `i32` is an external type, which has no fields a \
             key can name"
                .to_string()
        ]
    );
}

/// An explicit import of the module loads it, and the ambient `Key` binds.
#[test]
fn m211_an_explicit_import_loads_std_key_and_key_stays_ambient() {
    assert_loads_key(key_load_entry(
        "import std::key::KeyPath;\n\nfun f(path: KeyPath) {}\n\nfun main() {}\n",
    ));
}

/// A package prelude that globs std's: `Key` stays ambient through it when a
/// key is written, and nothing is missing from it when none is.
#[test]
fn m211_a_package_prelude_globbing_std_s_keeps_key_ambient() {
    let prelude = PreludeSpec::Module("pkg::prelude".to_string());
    let prelude_file = ("prelude.vl", "export import std::prelude::*;\n");
    let load = key_load(
        prelude.clone(),
        &[
            (
                "main.vl",
                "struct Task {\n\ttitle: str,\n}\n\nfun f(k: Key<Task, str>) {}\n\nfun main() {\n\tprint(\"k\");\n}\n",
            ),
            prelude_file,
        ],
        &[],
        Platform::default(),
        true,
    );
    assert_eq!(assert_loads_key(load), "k\n");
    let load = key_load(
        prelude,
        &[
            ("main.vl", "fun main() {\n\tprint(\"n\");\n}\n"),
            prelude_file,
        ],
        &[],
        Platform::default(),
        true,
    );
    assert!(load.errors.is_empty(), "{:#?}", load.errors);
    assert!(!load.loaded);
    assert_eq!(load.stdout.as_deref(), Some("n\n"));
}

/// A file that declares or imports its own `Key` means its own by every bare
/// `Key` it writes (a declaration beats the prelude), so it seeds nothing —
/// `std::process`'s terminal `enum Key` among them; a path ending in `Key`
/// (`Step::Key`) is a member of what it reached. An inline `mod` that does
/// not declare one is asked afresh, and its bare `Key` is the ambient one.
#[test]
fn m211_a_file_s_own_key_does_not_load_std_key() {
    let own = "enum Key {\n\tUp,\n\tDown,\n}\n\nenum Step {\n\tKey(i32),\n\tDone,\n}\n\n\
               fun name(key: Key): str {\n\tmatch key {\n\t\tKey::Up => \"up\",\n\t\tKey::Down => \"down\",\n\t}\n}\n\n\
               fun main() {\n\tlet step = Step::Key(1);\n\tlet n = match step {\n\t\tStep::Key(let k) => k,\n\t\tStep::Done => 0,\n\t};\n\
               \tprint(name(Key::Up));\n\tprint(n);\n}\n";
    let load = key_load_entry(own);
    assert!(load.errors.is_empty(), "{:#?}", load.errors);
    assert!(!load.loaded, "a file's own `Key` loaded `std::key`");
    assert_eq!(load.stdout.as_deref(), Some("up\n1\n"));
    let terminal = key_load_entry(
        "import std::process::Key;\n\nfun f(key: Key): bool {\n\tkey == Key::Up\n}\n\nfun main() {\n\tprint(f(Key::Up));\n}\n",
    );
    assert!(terminal.errors.is_empty(), "{:#?}", terminal.errors);
    assert!(!terminal.loaded, "`std::process::Key` loaded `std::key`");
    let nested = key_load_entry(
        "enum Key {\n\tUp,\n}\n\nmod inner {\n\tstruct Task {\n\t\ttitle: str,\n\t}\n\n\
         \texport fun read(t: Task, k: Key<Task, str>): str {\n\t\tt[k]\n\t}\n}\n\nfun main() {\n\tprint(\"m\");\n}\n",
    );
    assert!(
        nested.loaded,
        "an inline module's ambient `Key` must load `std::key`"
    );
}

/// A tuple key is std::tuple's, not std::key's: a program that indexes a
/// tuple through its keys loads no `std::key`, and the subscript still waits
/// for its index to be typed (the struct-key arm's deferral used to do that
/// for it, with the module always loaded).
#[test]
fn m211_tuple_keys_need_no_std_key() {
    let load = key_load_entry(
        "import std::tuple::Tuple;\n\nfun main() {\n\tmut t = (1, \"a\");\n\tlet (a, b) = t.keys();\n\
         \tt[a] = 5;\n\tprint(t[a]);\n\tprint(t[b]);\n}\n",
    );
    assert!(load.errors.is_empty(), "{:#?}", load.errors);
    assert!(!load.loaded, "a tuple key loaded `std::key`");
    assert_eq!(load.stdout.as_deref(), Some("5\na\n"));
}

// --- B711 S3a: `MaybeKey` and variant steps seed `std::key` ---------------------

const M211_DOC: &str = "struct User {\n\tname: str,\n}\n\nstruct Doc {\n\ttitle: Option<str>,\n\towner: Option<User>,\n}\n";

/// A variant step is a key literal: it loads the module with no `Key` or
/// `MaybeKey` written anywhere.
#[test]
fn m211_a_variant_step_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_DOC}\nfun main() {{\n\tlet d = Doc {{ title = Some(\"a\"), owner = None }};\n\
         \tprint(Doc.title::Some.get(&d));\n}}\n"
    )));
    assert_eq!(stdout, "Some(\"a\")\n");
}

/// A field step past a variant step, and a variant step inside a closure and
/// an interpolation.
#[test]
fn m211_a_path_past_a_variant_step_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_DOC}\nfun main() {{\n\tmut d = Doc {{ title = None, owner = Some(User {{ name = \"n\" }}) }};\n\
         \tlet put = || Doc.owner::Some.name.put(&mut d, \"m\");\n\tprint(put());\n\
         \tprint(i\"{{Doc.owner::Some.name.name()}}\");\n}}\n"
    )));
    assert_eq!(stdout, "true\nowner::Some.name\n");
}

/// `MaybeKey` written only in a signature, the function never called.
#[test]
fn m211_maybe_key_only_in_a_signature_loads_std_key() {
    assert_loads_key(key_load_entry(&format!(
        "{M211_DOC}\nfun read(d: Doc, k: MaybeKey<Doc, str>): Option<str> {{\n\tk.get(&d)\n}}\n\n\
         fun main() {{\n\tprint(\"x\");\n}}\n"
    )));
}

/// A struct named in lower case roots a variant step too: its declaration
/// seeds the module.
#[test]
fn m211_a_lower_case_root_s_variant_step_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(
        "struct doc {\n\ttitle: Option<str>,\n}\n\nfun main() {\n\tlet d = doc { title = Some(\"t\") };\n\
         \tprint(doc.title::Some.get(&d));\n}\n",
    ));
    assert_eq!(stdout, "Some(\"t\")\n");
}

/// A variant step on a VALUE seeds the module (the spelling cannot tell) and
/// is refused as no key, with the same words.
#[test]
fn m211_a_variant_step_on_a_value_is_refused_with_the_module_loaded() {
    let load = key_load_entry(&format!(
        "{M211_DOC}\nfun main() {{\n\tlet d = Doc {{ title = None, owner = None }};\n\tlet k = d.title::Some;\n}}\n"
    ));
    assert!(load.loaded);
    assert_eq!(
        load.errors,
        vec![
            "a variant step (`::Some`) stands only in a key literal's path, rooted at a struct \
             type (`Doc.title::Some`), and `d.title` is a value: to test a value's variant write \
             `d.title is Some(..)` or `match`"
                .to_string()
        ]
    );
}

/// A file's own `MaybeKey` is its own (a declaration beats the prelude) and
/// loads nothing; the prelude's re-export of `MaybeKey` loads nothing either.
#[test]
fn m211_a_file_s_own_maybe_key_does_not_load_std_key() {
    let load = key_load_entry(
        "struct MaybeKey {\n\tn: i32,\n}\n\nfun main() {\n\tlet k = MaybeKey { n = 2 };\n\tprint(k.n);\n}\n",
    );
    assert!(load.errors.is_empty(), "{:#?}", load.errors);
    assert!(!load.loaded, "a file's own `MaybeKey` loaded `std::key`");
    assert_eq!(load.stdout.as_deref(), Some("2\n"));
}

/// What a variant step means — the variant's position, its payload's width
/// and slot types — is the enum's declaration, and that is part of the
/// enum's interface fingerprint: reordering the variants or reshaping a
/// payload moves it (an importer's key literal is re-analyzed), a body edit
/// elsewhere does not.
#[test]
fn b711_a_variant_step_s_meaning_is_in_the_enum_s_interface_fingerprint() {
    let interface = |model: &str| {
        let load = key_load(
            base_prelude(),
            &[
                (
                    "main.vl",
                    "import pkg::model::{ Doc, Shape };\n\
                     fun main() {\n\tlet d = Doc { shape = Shape::Circle(1.0) };\n\
                     \tprint(Doc.shape::Rect.1.get(&d));\n}\n",
                ),
                ("model.vl", model),
            ],
            &[],
            Platform::default(),
            false,
        );
        assert!(load.errors.is_empty(), "{:#?}", load.errors);
        load.interface
            .into_iter()
            .find(|(item, _)| item.starts_with("enum ") && item.ends_with("::Shape"))
            .map(|(_, hash)| hash)
            .expect("the enum's interface item")
    };
    let base = "export enum Shape {\n\tCircle(f64),\n\tRect(f64, f64),\n}\n\n\
                export struct Doc {\n\tshape: Shape,\n}\n\n\
                fun helper(): i32 {\n\t1\n}\n";
    let reordered = base.replace(
        "\tCircle(f64),\n\tRect(f64, f64),",
        "\tRect(f64, f64),\n\tCircle(f64),",
    );
    // The payload's slot TYPE moves it too (the entry's literal still checks).
    let reshaped = base.replace("Rect(f64, f64)", "Rect(f64, i32)");
    let body = base.replace("\t1\n", "\t2\n");
    assert_ne!(interface(base), interface(&reordered), "variant order");
    assert_ne!(interface(base), interface(&reshaped), "payload shape");
    assert_eq!(interface(base), interface(&body), "a body edit");
}

// --- B711 S3b: value steps seed `std::key` --------------------------------------

const M211_VALUES: &str = "import std::hash_map::HashMap;\n\nstruct Doc {\n\ttags: List<str>,\n\tscores: HashMap<str, i32>,\n}\n\n\
     fun doc(): Doc {\n\tmut scores: HashMap<str, i32> = HashMap::new();\n\tscores.insert(\"ada\", 3);\n\
     \tDoc { tags = [\"a\", \"b\"], scores }\n}\n";

/// A position and an entry literal load the module with no `Key` or
/// `MaybeKey` written anywhere.
#[test]
fn m211_a_value_step_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_VALUES}\nfun main() {{\n\tlet d = doc();\n\tprint(Doc.tags[1].get(&d));\n\
         \tprint(Doc.scores[\"ada\"].get(&d));\n}}\n"
    )));
    assert_eq!(stdout, "Some(\"b\")\nSome(3)\n");
}

/// A value step only inside an interpolation's hole, and only inside a
/// closure.
#[test]
fn m211_a_value_step_in_a_hole_or_a_closure_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_VALUES}\nfun main() {{\n\tprint(i\"{{Doc.tags[0].name()}}\");\n}}\n"
    )));
    assert_eq!(stdout, "tags[0]\n");
    let stdout = assert_loads_key(key_load_entry(&format!(
        "{M211_VALUES}\nfun main() {{\n\tmut d = doc();\n\tlet put = || Doc.scores[\"ada\"].put(&mut d, 4);\n\
         \tprint(put());\n\tprint(d.scores.get(\"ada\"));\n}}\n"
    )));
    assert_eq!(stdout, "true\nSome(4)\n");
}

/// A struct named in lower case roots a value step: its declaration seeds
/// the module.
#[test]
fn m211_a_lower_case_root_s_value_step_loads_std_key() {
    let stdout = assert_loads_key(key_load_entry(
        "struct doc {\n\ttags: List<str>,\n}\n\nfun main() {\n\tlet d = doc { tags = [\"t\"] };\n\
         \tprint(doc.tags[0].get(&d));\n}\n",
    ));
    assert_eq!(stdout, "Some(\"t\")\n");
}

/// A root written through its module roots a value step too.
#[test]
fn m211_a_value_step_under_a_module_path_root_loads_std_key() {
    let load = key_load(
        base_prelude(),
        &[
            (
                "main.vl",
                "import pkg::model;\n\
                 fun main() {\n\tlet d = model::Doc { tags = [\"x\", \"y\"] };\n\
                 \tprint(model::Doc.tags[1].get(&d));\n}\n",
            ),
            ("model.vl", "export struct Doc {\n\ttags: List<str>,\n}\n"),
        ],
        &[],
        Platform::default(),
        true,
    );
    assert_eq!(assert_loads_key(load), "Some(\"y\")\n");
}

/// What a value step means — a position or an entry, and the element's type
/// — is the field's COLLECTION type, part of the struct's interface
/// fingerprint: a list made a map, or its element retyped, moves it (an
/// importer's key literal is re-analyzed); a body edit elsewhere does not.
#[test]
fn b711_a_value_step_s_meaning_is_in_the_struct_s_interface_fingerprint() {
    let interface = |model: &str| {
        let load = key_load(
            base_prelude(),
            &[
                (
                    "main.vl",
                    "import pkg::model::Doc;\n\
                     fun main() {\n\tprint(Doc.items[0].name());\n}\n",
                ),
                ("model.vl", model),
            ],
            &[],
            Platform::default(),
            false,
        );
        assert!(load.errors.is_empty(), "{:#?}", load.errors);
        load.interface
            .into_iter()
            .find(|(item, _)| item.starts_with("struct ") && item.ends_with("::Doc"))
            .map(|(_, hash)| hash)
            .expect("the struct's interface item")
    };
    let base = "export struct Doc {\n\titems: List<str>,\n}\n\nfun helper(): i32 {\n\t1\n}\n";
    let retyped = base.replace("List<str>", "List<i32>");
    let arrayed = base.replace("List<str>", "[str; 2]");
    let mapped = format!(
        "import std::hash_map::HashMap;\n{}",
        base.replace("List<str>", "HashMap<usize, str>")
    );
    let body = base.replace("\t1\n", "\t2\n");
    assert_ne!(interface(base), interface(&retyped), "element type");
    assert_ne!(interface(base), interface(&arrayed), "collection kind");
    assert_ne!(
        interface(base),
        interface(&mapped),
        "a position made an entry"
    );
    assert_eq!(interface(base), interface(&body), "a body edit");
}

// ---- E380: the entry file's names are the entry's -------------------------
//
// The entry walks in the global scope, which every other file's top level sits
// under, so anything it binds there — an import, a function, a struct — was
// one scope walk away from every module. Order hid it: a module usually
// resolves before the entry walks. An `impl` written in the entry defers the
// whole resolve until after it (B553), and then a module read the entry's
// private names as if it had imported them. Every package here has that impl
// and a module that calls its method, which is what forces the deferral.

const E380_MAIN: &str = "import pkg::app::app;\nimport pkg::helper::helper;\n\n\
     impl i32 {\n\tfun twice(self): i32 {\n\t\tself * 2\n\t}\n}\n\n\
     struct Local {\n\tvalue: i32,\n}\n\n\
     fun secret(x: i32): i32 {\n\tx\n}\n\n\
     fun main() {\n\tlet _ = secret(helper(1)).twice();\n\tlet _ = Local { value = 1 };\n\tapp();\n}\n";
const E380_HELPER: &str = "export fun helper(x: i32): i32 {\n\tx\n}\n";

fn e380_errors(app: &str) -> Vec<String> {
    analyze_package(
        &[
            ("main.vl", E380_MAIN),
            ("helper.vl", E380_HELPER),
            ("app.vl", app),
        ],
        "main.vl",
        Platform::default(),
    )
}

/// The premise of the three refusals below: the package is otherwise clean,
/// and the module does reach the entry's impl.
#[test]
fn e380_the_package_checks_when_the_module_uses_only_what_it_may() {
    let errors = e380_errors("export fun app() {\n\tlet _ = 4.twice();\n}\n");
    assert!(errors.is_empty(), "{errors:#?}");
}

#[test]
fn e380_a_module_does_not_see_the_entrys_private_function() {
    let errors = e380_errors("export fun app() {\n\tlet _ = secret(8);\n\tlet _ = 4.twice();\n}\n");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("cannot find 'secret'")),
        "{errors:#?}"
    );
}

#[test]
fn e380_a_module_does_not_see_what_the_entry_imports() {
    let errors = e380_errors("export fun app() {\n\tlet _ = helper(8);\n\tlet _ = 4.twice();\n}\n");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("cannot find 'helper'")),
        "{errors:#?}"
    );
}

#[test]
fn e380_a_module_does_not_see_the_entrys_private_type() {
    let errors = e380_errors(
        "export fun app() {\n\tlet _: Local = Local { value = 2 };\n\tlet _ = 4.twice();\n}\n",
    );
    assert!(
        errors.iter().any(|error| error.contains("Local")),
        "{errors:#?}"
    );
}

/// The same leak with a name that exists elsewhere: the entry declares a
/// private `max` of one argument, and a module that imports no `max` calls
/// `max(1, 2)`. It bound to the entry's and was refused for its argument
/// count; what it is told now is the thing that is true, with the import that
/// fixes it.
#[test]
fn e380_a_modules_unimported_name_is_not_bound_to_the_entrys_private_one() {
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::app::app;\n\nimpl i32 {\n\tfun twice(self): i32 {\n\t\tself * 2\n\t}\n}\n\n\
                 fun max(x: i32): i32 {\n\tx.twice()\n}\n\n\
                 fun main() {\n\tlet _ = max(1);\n\tprint(app());\n}\n",
            ),
            (
                "app.vl",
                "export fun app(): i32 {\n\tlet _ = 4.twice();\n\tmax(1, 2)\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert_eq!(
        errors,
        ["cannot find 'max' in this scope; import it first (`import std::math::max;`)"],
    );
}

/// A guard, not a pin of the fix — it held before E380 too: the entry
/// declares its own `print`, shadowing the prelude's for itself, and a
/// module's `print` is still the prelude's. Parting the entry from the other
/// files copies the names they share, and this is the copy not having taken
/// the entry's shadow with it.
#[test]
fn e380_a_module_keeps_the_preludes_name_when_the_entry_shadows_it() {
    let errors = analyze_package(
        &[
            (
                "main.vl",
                "import pkg::app::app;\n\nimpl i32 {\n\tfun twice(self): i32 {\n\t\tself * 2\n\t}\n}\n\n\
                 fun print(x: i32, y: i32): i32 {\n\tx + y\n}\n\n\
                 fun main() {\n\tlet _ = print(1, 2);\n\tapp();\n}\n",
            ),
            (
                "app.vl",
                "export fun app() {\n\tlet _ = 4.twice();\n\tprint(\"module\");\n}\n",
            ),
        ],
        "main.vl",
        Platform::default(),
    );
    assert!(errors.is_empty(), "{errors:#?}");
}
