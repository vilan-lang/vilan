//! The train, scripted (proposal/releases.md §7.2, backlog §L item 2):
//! `scripts/cut-release.sh` and `scripts/fold-release.sh`.
//!
//! releases.md §7.2 is the authority for what a cut is; these two scripts are
//! its executor, and nothing else in the tree exercises them — a cut happens
//! once a week, on one machine, and a script that has quietly stopped ordering
//! entries would first be noticed by a reader of a published release. So the
//! pins here run both scripts, in their read-only modes, against fixture
//! repositories this file builds: a tiny git repo with a fixture `CHANGELOG.md`
//! for the cut, and a second one missing every fold precondition in turn.
//!
//! Both scripts locate their repository as `dirname $0/..`, which is what makes
//! this testable at all: a copy of the script placed in a fixture repo's
//! `scripts/` operates on that repo and nothing else. No test reaches the
//! network: a fixture's `origin` is a name pointing at a path that never
//! exists (nothing fetches or pushes), and the `gh` a script finds on PATH is
//! the fixture's own shim, answering the CI verdict the test chose. The fold
//! fixture removes that origin again — its premise is a repository missing
//! every precondition, and the checks that need one report themselves
//! skipped, which is itself pinned.
//!
//! unix-only: both are POSIX shell scripts and the Windows leg of CI has no
//! shell to run them with (`tests/brew_formula.rs` is gated the same way).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod support;

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The fixture's `gh` (backlog L17): no network. The cut consumes `gh run
/// list --jq …` as one cooked verdict string, so the shim prints exactly
/// that — whatever `$VILAN_FIXTURE_CI` holds, "completed success" when the
/// test says nothing (every pre-L17 pin then doubles as a green-CI pin) —
/// and "unreachable" makes it fail the way an offline or unauthenticated
/// gh does.
const GH_SHIM: &str = r#"#!/bin/sh
set -eu
verdict="${VILAN_FIXTURE_CI:-completed success}"
if [ "$verdict" = unreachable ]; then
    echo "fixture gh: unreachable" >&2
    exit 1
fi
printf '%s\n' "$verdict"
"#;

/// A throwaway git repository holding a copy of both scripts, an initial
/// commit, and whatever changelog the test wants. Its `HOME` and git config are
/// redirected at the scratch directory so nothing here can read — or be
/// perturbed by — the machine's own git identity, signing setup, or installed
/// toolchain. Its `origin` is a name only (the path never exists; nothing
/// here fetches or pushes), and the `gh` answering for that origin is the
/// shim in the fixture's own `bin/`, first on `PATH`.
struct Fixture {
    root: PathBuf,
    home: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new(name: &str, changelog: &str) -> Fixture {
        let root = support::scratch_root().join(format!(
            "vilan-release-scripts-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).expect("create the scratch home");
        fs::create_dir_all(root.join("scripts")).expect("create scripts/");
        for script in ["cut-release.sh", "fold-release.sh"] {
            fs::copy(
                repository_root().join("scripts").join(script),
                root.join("scripts").join(script),
            )
            .expect("copy the script into the fixture");
        }
        let bin = root.join("bin");
        fs::create_dir_all(&bin).expect("create the fixture bin/");
        write_shim(&bin.join("gh"), GH_SHIM);
        let fixture = Fixture { root, home, bin };
        fixture.git(&["init", "--initial-branch=next"]);
        fixture.git(&["remote", "add", "origin", "/var/empty/fixture-origin.git"]);
        fs::write(fixture.root.join("CHANGELOG.md"), changelog).expect("write the changelog");
        // A second tracked file so the initial commit is not records-only —
        // the sweep notes a changelog entry that arrived without code, and a
        // fixture should not trip a note it is not testing.
        fs::write(
            fixture.root.join("source.txt"),
            "the code the entries describe\n",
        )
        .expect("write the source stand-in");
        fixture.git(&["add", "CHANGELOG.md", "source.txt"]);
        fixture.git(&["commit", "-m", "the lane's own commit"]);
        fixture
    }

    fn git(&self, arguments: &[&str]) -> Output {
        let output = self
            .command("git")
            .args(arguments)
            .output()
            .expect("run git in the fixture");
        assert!(
            output.status.success(),
            "git {arguments:?} failed in the fixture:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        // The fixture's bin/ (the `gh` shim) shadows the machine's own gh —
        // nothing a script resolves through PATH may reach the network.
        let path = std::env::join_paths(std::iter::once(self.bin.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("assemble the fixture PATH");
        command
            .current_dir(&self.root)
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
        command
    }

    /// Runs one of the copied scripts and returns `(exit ok, stdout+stderr)`.
    /// The fixture's CI answers green — the cut's default world.
    fn script(&self, name: &str, arguments: &[&str]) -> (bool, String) {
        self.script_with_ci(name, arguments, "completed success")
    }

    /// `script`, with the fixture's CI answering `verdict` — the cooked
    /// string the real `gh run list --jq` pipeline yields ("completed
    /// failure", "in_progress ", "none", …; "unreachable" makes the shim
    /// fail the way an offline gh does).
    fn script_with_ci(&self, name: &str, arguments: &[&str], verdict: &str) -> (bool, String) {
        self.script_with(name, arguments, verdict, Some("green"))
    }

    /// `script_with_ci`, with the seal's performance verdict (M105 S6) for
    /// every commit in the fixture set to `perf` — `Some("green")` is the
    /// cut's default world, `Some("red")` a regressed seal, `None` no verdict
    /// at all. The verdicts live under the fixture's own `HOME`.
    fn script_with(
        &self,
        name: &str,
        arguments: &[&str],
        verdict: &str,
        perf: Option<&str>,
    ) -> (bool, String) {
        let verdicts = self.home.join(".vilan").join("perf-verdicts");
        let _ = fs::remove_dir_all(&verdicts);
        if let Some(perf) = perf {
            fs::create_dir_all(&verdicts).expect("create the fixture's verdict directory");
            let commits = self.git(&["rev-list", "--all"]);
            for sha in String::from_utf8_lossy(&commits.stdout).split_whitespace() {
                fs::write(
                    verdicts.join(format!("perf-{sha}.json")),
                    format!(
                        "{{\n \"sha\": \"{sha}\",\n \"verdict\": \"{perf}\",\n \"red\": []\n}}\n"
                    ),
                )
                .expect("write a fixture verdict");
            }
        }
        let output = self
            .command("sh")
            .arg(format!("scripts/{name}"))
            .args(arguments)
            .env("VILAN_FIXTURE_CI", verdict)
            .output()
            .unwrap_or_else(|error| panic!("run scripts/{name}: {error}"));
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.root.join(relative)).expect("read a fixture file")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// One entry of each of the six families, deliberately out of §7.2's order, and every
/// separator irregularity a week of lane merges actually produces: a `---`
/// with no blank line after it, a doubled rule where two lanes each brought
/// their own, and a trailing rule before the next section's heading.
const SCRAMBLED: &str = "\
# Changelog

Preamble that must not move.

## Unreleased

<!-- family: tooling -->
**A tooling entry.** What the toolchain does better.

---

<!-- family: breaking -->
**A breaking entry.** What stopped compiling.

A second paragraph, which belongs to the breaking entry.

---
<!-- family: feature -->
**A feature entry.** What is newly possible.

---
<!-- family: performance -->
**A performance entry.** What costs less now.

---

---

<!-- family: miscompile -->
**A miscompile entry.** What the compiler was wrong about.

---

<!-- family: fix -->
**A fix entry.** What was wrongly refused or reported.

---

## v0.1.0 — 2026-01-01

**An older entry.** It is released and must not move.
";

#[test]
fn the_cut_retitles_the_section_and_orders_it_by_family() {
    let fixture = Fixture::new("order", SCRAMBLED);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
    );
    assert!(ok, "the cut refused a fully classified section:\n{report}");

    // Sweep (a): every entry traces to the commit that introduced it.
    assert_eq!(
        traced_entries(&report),
        6,
        "expected six traced entries:\n{report}"
    );

    // The whole file, byte for byte. The retitle, §7.2's family order, the
    // authored text untouched, exactly one rule between neighbours, and the
    // released section below it left alone.
    let expected = "\
# Changelog

Preamble that must not move.

## v9.9.9 — 2026-01-02

<!-- family: breaking -->
**A breaking entry.** What stopped compiling.

A second paragraph, which belongs to the breaking entry.

---

<!-- family: miscompile -->
**A miscompile entry.** What the compiler was wrong about.

---

<!-- family: fix -->
**A fix entry.** What was wrongly refused or reported.

---

<!-- family: feature -->
**A feature entry.** What is newly possible.

---

<!-- family: performance -->
**A performance entry.** What costs less now.

---

<!-- family: tooling -->
**A tooling entry.** What the toolchain does better.

## v0.1.0 — 2026-01-01

**An older entry.** It is released and must not move.
";
    assert_eq!(
        fs::read_to_string(&out).expect("read the proposed changelog"),
        expected
    );
    // `--out` writes elsewhere and nothing else moves.
    assert!(fixture.read("CHANGELOG.md").contains("## Unreleased"));
}

#[test]
fn the_cut_refuses_an_entry_it_cannot_classify_instead_of_guessing() {
    let unclassifiable = SCRAMBLED.replace(
        "<!-- family: feature -->\n**A feature entry.**",
        "**A feature entry.**",
    );
    let fixture = Fixture::new("unclassified", &unclassifiable);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
    );
    assert!(
        !ok,
        "the cut ordered a section it cannot classify:\n{report}"
    );
    assert!(
        report.contains("carries no `<!-- family: ... -->` marker: A feature entry."),
        "the refusal must name the entry it cannot place:\n{report}"
    );
    assert!(
        report.contains("refusing to cut"),
        "the refusal must say nothing was changed:\n{report}"
    );
    // Refusing is not a reason to stop reporting: the sweep still runs, so one
    // run tells the operator everything that is wrong.
    assert_eq!(traced_entries(&report), 6, "{report}");
    assert!(!out.exists(), "a refused cut must write nothing");

    // An unknown family is refused the same way, naming what it does not know.
    let mistyped = SCRAMBLED.replace("family: feature", "family: refactor");
    let fixture = Fixture::new("unknown-family", &mistyped);
    let (ok, report) = fixture.script("cut-release.sh", &["--date", "2026-01-02", "9.9.9"]);
    assert!(!ok, "an unknown family was accepted:\n{report}");
    assert!(report.contains("the unknown family `refactor`"), "{report}");
}

/// The sweep's own `ok` lines — the CI verdict prints an `ok` too, and the
/// assertions using this count traced ENTRIES, not everything green.
fn traced_entries(report: &str) -> usize {
    report
        .lines()
        // The CI and performance verdicts (L17, M105 S6) print an `ok` line of
        // their own; neither is an entry.
        .filter(|line| {
            line.starts_with("  ok    ")
                && !line.contains("ci.yml")
                && !line.contains("performance verdict")
        })
        .count()
}

/// The 1-based line `needle` sits on, for a refusal that must name it.
fn line_of(text: &str, needle: &str) -> usize {
    text.lines()
        .position(|line| line == needle)
        .map(|index| index + 1)
        .unwrap_or_else(|| panic!("no line of the fixture reads `{needle}`"))
}

fn refuse(name: &str, changelog: &str) -> String {
    let fixture = Fixture::new(name, changelog);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
    );
    assert!(!ok, "the cut accepted a section it must refuse:\n{report}");
    assert!(
        report.contains("refusing to cut"),
        "the refusal must say nothing was changed:\n{report}"
    );
    assert!(!out.exists(), "a refused cut must write nothing");
    assert!(fixture.read("CHANGELOG.md").contains("## Unreleased"));
    report
}

/// The 2026-08-20 shape (backlog L11): a `<!-- family: ... -->` line that a
/// CHANGELOG merge-union left with nothing under it — blank lines, then the
/// next rule. The parser used to let the rule clear the pending family and
/// the dry-run stayed green, so the dangling comment would have ridden into
/// the release section. A marker that reaches a rule, another marker of its
/// kind, or the section's end without a bold head is refused, by line.
#[test]
fn the_cut_refuses_a_marker_that_opens_no_entry() {
    let stranded = SCRAMBLED.replace(
        "---\n\n---\n\n<!-- family: miscompile -->",
        "---\n\n<!-- family: diagnostics -->\n\n\n---\n\n<!-- family: miscompile -->",
    );
    let line = line_of(&stranded, "<!-- family: diagnostics -->");
    let report = refuse("orphan-family", &stranded);
    assert!(
        report.contains(&format!(
            "marker `<!-- family: diagnostics -->` at line {line} opens no entry"
        )),
        "the refusal must name the stranded marker and its line:\n{report}"
    );
    // Refusing is not a reason to stop reporting: the sweep still traces the
    // four entries the section does hold.
    assert_eq!(traced_entries(&report), 6, "{report}");

    // A `commit:` marker is a marker too.
    let stranded = SCRAMBLED.replace(
        "---\n\n---\n\n<!-- family: miscompile -->",
        "---\n\n<!-- commit: 0123abcd -->\n---\n\n<!-- family: miscompile -->",
    );
    let line = line_of(&stranded, "<!-- commit: 0123abcd -->");
    let report = refuse("orphan-commit", &stranded);
    assert!(
        report.contains(&format!(
            "marker `<!-- commit: 0123abcd -->` at line {line} opens no entry"
        )),
        "{report}"
    );

    // Two family markers in a row: the first opens nothing.
    let doubled = SCRAMBLED.replace(
        "<!-- family: feature -->\n**A feature entry.**",
        "<!-- family: diagnostics -->\n<!-- family: feature -->\n**A feature entry.**",
    );
    let line = line_of(&doubled, "<!-- family: diagnostics -->");
    let report = refuse("doubled-family", &doubled);
    assert!(
        report.contains(&format!(
            "marker `<!-- family: diagnostics -->` at line {line} opens no entry"
        )),
        "{report}"
    );
    // The second marker is the one the entry carries: it is placed, and the
    // stranded first marker is the only red.
    assert!(
        !report.contains("carries no `<!-- family: ... -->` marker"),
        "{report}"
    );
    assert_eq!(report.matches("  RED   ").count(), 1, "{report}");

    // A marker the next section's heading cuts off, and one the file ends on.
    let at_heading = SCRAMBLED.replace(
        "---\n\n## v0.1.0",
        "---\n\n<!-- family: diagnostics -->\n## v0.1.0",
    );
    let line = line_of(&at_heading, "<!-- family: diagnostics -->");
    let report = refuse("orphan-at-heading", &at_heading);
    assert!(
        report.contains(&format!(
            "marker `<!-- family: diagnostics -->` at line {line} opens no entry"
        )),
        "{report}"
    );
    let at_end = format!(
        "{}<!-- family: diagnostics -->\n",
        &SCRAMBLED[..SCRAMBLED.find("## v0.1.0").expect("the released section")]
    );
    let line = line_of(&at_end, "<!-- family: diagnostics -->");
    let report = refuse("orphan-at-end", &at_end);
    assert!(
        report.contains(&format!(
            "marker `<!-- family: diagnostics -->` at line {line} opens no entry"
        )),
        "{report}"
    );
}

/// A marker sits directly above its head — the changelog's own writing note
/// says so, every marker in the tree does so, and the only marker a blank
/// line ever followed was the 2026-08-20 orphan. So a blank between the two
/// is refused rather than tolerated, and the head below it is then an entry
/// with no family: both reds name the one fault, from each side.
#[test]
fn the_cut_refuses_a_marker_parted_from_its_head_by_a_blank_line() {
    let parted = SCRAMBLED.replace(
        "<!-- family: feature -->\n**A feature entry.**",
        "<!-- family: feature -->\n\n**A feature entry.**",
    );
    let line = line_of(&parted, "<!-- family: feature -->");
    let report = refuse("parted-marker", &parted);
    assert!(
        report.contains(&format!(
            "marker `<!-- family: feature -->` at line {line} opens no entry"
        )),
        "{report}"
    );
    assert!(
        report.contains("carries no `<!-- family: ... -->` marker: A feature entry."),
        "{report}"
    );
}

/// A marker followed by prose instead of a bold head: the prose was already
/// refused as text that begins no entry, and the marker above it is now
/// refused as well.
#[test]
fn the_cut_refuses_a_marker_followed_by_prose() {
    let prose = SCRAMBLED.replace(
        "<!-- family: feature -->\n**A feature entry.** What is newly possible.",
        "<!-- family: feature -->\nA feature entry, with no bold head to open it.",
    );
    let line = line_of(&prose, "<!-- family: feature -->");
    let report = refuse("marker-then-prose", &prose);
    assert!(
        report.contains(
            "text under `## Unreleased` that begins no entry: A feature entry, with no bold head to open it."
        ),
        "{report}"
    );
    assert!(
        report.contains(&format!(
            "marker `<!-- family: feature -->` at line {line} opens no entry"
        )),
        "{report}"
    );
}

/// The legitimate shapes: a `commit:` marker above or below the `family:`
/// marker, each directly above the head. Both cut, and the rewrite puts the
/// two lines in one order.
#[test]
fn the_cut_accepts_a_commit_marker_on_either_side_of_the_family_marker() {
    let fixture = Fixture::new("commit-marker-order", SCRAMBLED);
    let sha = String::from_utf8_lossy(&fixture.git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let claimed = SCRAMBLED
        .replace(
            "<!-- family: breaking -->",
            &format!("<!-- commit: {sha} -->\n<!-- family: breaking -->"),
        )
        .replace(
            "<!-- family: feature -->",
            &format!("<!-- family: feature -->\n<!-- commit: {sha} -->"),
        );
    fs::write(fixture.root.join("CHANGELOG.md"), claimed).expect("write the changelog");
    fixture.git(&["commit", "-am", "records: name the commits"]);

    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
    );
    assert!(
        ok,
        "the cut refused a commit marker beside a family marker:\n{report}"
    );
    assert_eq!(traced_entries(&report), 6, "{report}");
    let proposed = fs::read_to_string(&out).expect("read the proposed changelog");
    for family in ["breaking", "feature"] {
        let expected =
            format!("<!-- commit: {sha} -->\n<!-- family: {family} -->\n**A {family} entry.**");
        assert!(
            proposed.contains(&expected),
            "expected the {family} entry to carry both markers, commit first:\n{proposed}"
        );
    }
}

// --- The deprecation lifetime sweep (proposal/deprecation.md §3) ------------
//
// `<!-- deprecates: KEY -->` / `<!-- removes: KEY -->` above an entry's head:
// a `removes:` under Unreleased cuts only when a RELEASED section carries the
// matching `deprecates:` — one minor of warning, with no version arithmetic,
// because every train is a minor. These pins ride the same fixture repos as
// the family sweep's; note the cut VERSION matters here (9.9.0, not 9.9.9 —
// a patch cut refuses the markers outright, which is itself pinned below).

/// `refuse`, but cutting the MINOR 9.9.0 (the lifetime sweep's ordinary
/// train; `refuse`'s 9.9.9 would trip the patch rule first).
fn refuse_minor(name: &str, changelog: &str) -> String {
    let fixture = Fixture::new(name, changelog);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.0",
        ],
    );
    assert!(!ok, "the cut accepted a section it must refuse:\n{report}");
    assert!(
        report.contains("refusing to cut"),
        "the refusal must say nothing was changed:\n{report}"
    );
    assert!(!out.exists(), "a refused cut must write nothing");
    assert!(fixture.read("CHANGELOG.md").contains("## Unreleased"));
    report
}

#[test]
fn the_cut_refuses_a_removal_whose_deprecation_never_shipped() {
    // The plant-proven case §3 exists for: a removal jumping the window. No
    // released section carries `deprecates: std::old::thing`, so the cut is
    // REFUSED and the key printed — never guessed.
    let jumped = SCRAMBLED.replace(
        "<!-- family: breaking -->",
        "<!-- family: breaking -->\n<!-- removes: std::old::thing -->",
    );
    let report = refuse_minor("removal-unshipped", &jumped);
    assert!(
        report.contains(
            "RED   removes: std::old::thing - no RELEASED section carries \
             `deprecates: std::old::thing`, so its warning never shipped"
        ),
        "the refusal must name the key and the missing warning:\n{report}"
    );
    assert!(
        report.contains("A breaking entry."),
        "the refusal must name the entry carrying the marker:\n{report}"
    );
}

#[test]
fn a_deprecation_in_the_same_unreleased_section_does_not_license_its_removal() {
    // Warning and removal riding ONE train is exactly the no-window shape the
    // check refuses: the match must sit in a released section.
    let same_train = SCRAMBLED
        .replace(
            "<!-- family: breaking -->",
            "<!-- family: breaking -->\n<!-- removes: std::old::thing -->",
        )
        .replace(
            "<!-- family: tooling -->",
            "<!-- family: tooling -->\n<!-- deprecates: std::old::thing -->",
        );
    let report = refuse_minor("same-train", &same_train);
    assert!(
        report.contains("no RELEASED section carries `deprecates: std::old::thing`"),
        "{report}"
    );
    assert!(
        report.contains("a deprecation in this same Unreleased section does not count"),
        "{report}"
    );
}

#[test]
fn the_cut_accepts_a_removal_whose_deprecation_shipped_and_keeps_the_markers() {
    // The released `deprecates:` licenses the removal; the cut orders,
    // names the shipping train, and the rewrite carries BOTH marker lines
    // into the release section (the CHANGELOG stays the ledger).
    let windowed = SCRAMBLED
        .replace(
            "<!-- family: breaking -->",
            "<!-- family: breaking -->\n<!-- removes: std::old::thing -->",
        )
        .replace(
            "<!-- family: feature -->",
            "<!-- family: feature -->\n<!-- deprecates: std::next::form -->",
        )
        .replace(
            "## v0.1.0 — 2026-01-01\n",
            "## v0.1.0 — 2026-01-01\n\n<!-- deprecates: std::old::thing -->",
        );
    let fixture = Fixture::new("removal-windowed", &windowed);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.0",
        ],
    );
    assert!(ok, "the cut refused a windowed removal:\n{report}");
    assert!(
        report.contains("ok    removes: std::old::thing  (deprecated in v0.1.0)"),
        "the sweep must name the train that shipped the warning:\n{report}"
    );
    assert!(
        report.contains("ok    deprecates: std::next::form  (the window opens with this cut)"),
        "{report}"
    );
    let proposed = fs::read_to_string(&out).expect("read the proposed changelog");
    assert!(
        proposed.contains(
            "<!-- family: breaking -->\n<!-- removes: std::old::thing -->\n**A breaking entry.**"
        ),
        "the rewrite must keep the removal marker above its head:\n{proposed}"
    );
    assert!(
        proposed.contains(
            "<!-- family: feature -->\n<!-- deprecates: std::next::form -->\n**A feature entry.**"
        ),
        "the rewrite must keep the deprecation marker above its head:\n{proposed}"
    );
}

#[test]
fn the_cut_reports_shipped_deprecations_still_pending_removal() {
    // A `deprecates:` with no `removes:` yet is NOT an error (§5.2(1) is a
    // floor) — the sweep reports it, key and shipping train, at every cut.
    let pending = SCRAMBLED.replace(
        "## v0.1.0 — 2026-01-01\n",
        "## v0.1.0 — 2026-01-01\n\n<!-- deprecates: std::old::thing -->",
    );
    let fixture = Fixture::new("pending-report", &pending);
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &["--date", "2026-01-02", "--dry-run", "9.9.0"],
    );
    assert!(ok, "a pending deprecation must not red the cut:\n{report}");
    assert!(
        report.contains("deprecations still in their window (report only)"),
        "{report}"
    );
    assert!(
        report.contains("pending  std::old::thing  (deprecated in v0.1.0, not yet removed"),
        "the report names the key and the train that shipped it:\n{report}"
    );
}

#[test]
fn a_patch_cut_refuses_lifetime_markers_outright() {
    // Deprecations and removals ride minors only (releases.md §4: patches are
    // fixes) — `refuse`'s 9.9.9 cut is the patch here.
    let on_a_patch = SCRAMBLED.replace(
        "<!-- family: breaking -->",
        "<!-- family: breaking -->\n<!-- deprecates: std::old::thing -->",
    );
    let report = refuse("patch-lifetime", &on_a_patch);
    assert!(
        report.contains(
            "RED   `deprecates: std::old::thing` on a PATCH cut - deprecations and removals \
             ride minors only (releases.md §4)"
        ),
        "{report}"
    );
}

#[test]
fn a_stranded_lifetime_marker_is_refused_like_any_other() {
    // The L11 discipline extends to the new markers: one parted from its head
    // by a blank line opens no entry, and an empty KEY names nothing to track.
    let stranded = SCRAMBLED.replace(
        "<!-- family: feature -->\n**A feature entry.**",
        "<!-- deprecates: std::old::thing -->\n\n<!-- family: feature -->\n**A feature entry.**",
    );
    let line = line_of(&stranded, "<!-- deprecates: std::old::thing -->");
    let report = refuse_minor("orphan-lifetime", &stranded);
    assert!(
        report.contains(&format!(
            "marker `<!-- deprecates: std::old::thing -->` at line {line} opens no entry"
        )),
        "{report}"
    );

    let empty = SCRAMBLED.replace(
        "<!-- family: feature -->",
        "<!-- family: feature -->\n<!-- removes: -->",
    );
    let line = line_of(&empty, "<!-- removes: -->");
    let report = refuse_minor("empty-key", &empty);
    assert!(
        report.contains(&format!(
            "marker `<!-- removes: -->` at line {line} names no key"
        )),
        "{report}"
    );
}

#[test]
fn the_sweep_reds_an_entry_whose_commit_is_not_an_ancestor_of_the_tag() {
    // The drift §7.1 was written about: an entry filed under Unreleased whose
    // code sits on a branch that never merged. The entry names its commit, and
    // that commit is not on the line being tagged.
    let fixture = Fixture::new("ancestry", SCRAMBLED);
    fixture.git(&["checkout", "-b", "unmerged-lane"]);
    fs::write(fixture.root.join("source.txt"), "work that never merged\n").expect("write");
    fixture.git(&["commit", "-am", "a lane that never merged"]);
    let stranded = String::from_utf8_lossy(&fixture.git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    fixture.git(&["checkout", "next"]);

    let claimed = SCRAMBLED.replace(
        "<!-- family: feature -->",
        &format!("<!-- commit: {stranded} -->\n<!-- family: feature -->"),
    );
    fs::write(fixture.root.join("CHANGELOG.md"), claimed).expect("write the changelog");
    fixture.git(&["commit", "-am", "records: file the entry"]);

    let (ok, report) = fixture.script("cut-release.sh", &["--date", "2026-01-02", "9.9.9"]);
    assert!(
        !ok,
        "the sweep passed an entry whose code never landed:\n{report}"
    );
    assert!(
        report.contains("is NOT an ancestor of the tag commit"),
        "{report}"
    );
    assert!(report.contains("A feature entry."), "{report}");
}

// --- The commit's CI (releases.md §7.2 step 4, backlog L17) -----------------
//
// v0.37.0 was tagged and published over a Windows CI leg that had been red
// for days: the only suite anyone had run was local (one platform),
// release.yml's gate was ubuntu-only, and nothing in the cut looked at CI on
// the commit being tagged. Now cut-release.sh reads ci.yml's verdict on
// origin at that exact sha and refuses anything but green — fail-CLOSED, so
// "cannot look" (no gh, no origin, unreachable) refuses too. The pins above
// all run against a fixture whose CI answers green, so every one of them
// doubles as the green path's; these are the other verdicts.

/// A cut that must refuse on the CI verdict alone: the section itself is
/// fully classified and every entry traces, so the one red is CI's.
fn refuse_ci(name: &str, verdict: &str) -> String {
    let fixture = Fixture::new(name, SCRAMBLED);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script_with_ci(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
        verdict,
    );
    assert!(
        !ok,
        "the cut accepted the CI verdict `{verdict}`:\n{report}"
    );
    assert!(
        report.contains("refusing to cut"),
        "the refusal must say nothing was changed:\n{report}"
    );
    assert!(!out.exists(), "a refused cut must write nothing");
    // Fail-closed is not fail-degraded: the sweep still traces every entry,
    // so one run tells the operator everything.
    assert_eq!(traced_entries(&report), 6, "{report}");
    report
}

#[test]
fn the_cut_names_the_green_ci_verdict() {
    let fixture = Fixture::new("ci-green", SCRAMBLED);
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &["--date", "2026-01-02", "--dry-run", "9.9.9"],
    );
    assert!(ok, "a green-CI cut refused:\n{report}");
    assert!(
        report.contains("ok    ci.yml is green on origin at"),
        "the report must say what it verified, not just proceed:\n{report}"
    );
}

#[test]
fn the_cut_refuses_red_pending_absent_and_unreadable_ci_each_by_name() {
    // Red: the L17 verdict itself.
    let report = refuse_ci("ci-red", "completed failure");
    assert!(
        report.contains("ci.yml concluded 'failure', not success"),
        "the refusal must name the conclusion:\n{report}"
    );
    assert!(
        report.contains("--allow-red-ci"),
        "the refusal must name the override it is not taking:\n{report}"
    );

    // A cancelled run is not a green run.
    let report = refuse_ci("ci-cancelled", "completed cancelled");
    assert!(report.contains("ci.yml concluded 'cancelled'"), "{report}");

    // Pending: the verdict does not exist yet, and waiting is the remedy.
    let report = refuse_ci("ci-pending", "in_progress ");
    assert!(report.contains("ci.yml is still 'in_progress'"), "{report}");

    // Absent: the commit was never pushed, or CI never triggered.
    let report = refuse_ci("ci-absent", "none");
    assert!(report.contains("ci.yml has NO run at"), "{report}");

    // Unreachable: offline or unauthenticated is a refusal of its own, never
    // a silent pass — the one machine that cannot see CI is exactly the one
    // that must not tag blind.
    let report = refuse_ci("ci-unreachable", "unreachable");
    assert!(report.contains("could not read ci.yml's runs"), "{report}");
}

#[test]
fn the_cut_refuses_with_no_origin_to_verify_against() {
    let fixture = Fixture::new("ci-no-origin", SCRAMBLED);
    fixture.git(&["remote", "remove", "origin"]);
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &["--date", "2026-01-02", "--dry-run", "9.9.9"],
    );
    assert!(!ok, "the cut proceeded with no origin to check:\n{report}");
    assert!(report.contains("no 'origin' remote"), "{report}");
    assert!(report.contains("refusing to cut"), "{report}");
}

#[test]
fn the_cut_refuses_when_no_gh_can_read_ci_at_all() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("ci-no-gh", SCRAMBLED);
    // A PATH built the way the installer fixtures below build theirs: the
    // real tools the script resolves, linked in one by one — and no gh
    // anywhere on it. `command -v gh` failing IS the case under test, so
    // everything else must still work; otherwise the refusal would be an
    // accident of a broken environment rather than the script's own.
    let scrubbed = fixture.root.join("nogh-bin");
    fs::create_dir_all(&scrubbed).expect("create the scrubbed PATH");
    for tool in [
        "git", "grep", "awk", "date", "mktemp", "rm", "tail", "head", "sort", "dirname",
    ] {
        let real = locate(tool).unwrap_or_else(|| panic!("no `{tool}` on this machine's PATH"));
        symlink(real, scrubbed.join(tool)).expect("link a real tool into the scrubbed PATH");
    }
    let output = Command::new("/bin/sh")
        .arg("scripts/cut-release.sh")
        .args(["--date", "2026-01-02", "--dry-run", "9.9.9"])
        .current_dir(&fixture.root)
        .env_clear()
        .env("PATH", &scrubbed)
        .env("HOME", &fixture.home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run scripts/cut-release.sh with no gh on PATH");
    let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
    report.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(
        !output.status.success(),
        "the cut proceeded with no way to read CI:\n{report}"
    );
    assert!(
        report.contains("gh is not installed"),
        "the refusal must name the missing tool:\n{report}"
    );
    assert!(report.contains("refusing to cut"), "{report}");
    // Fail-closed is not fail-degraded here either.
    assert_eq!(traced_entries(&report), 6, "{report}");
}

#[test]
fn allow_red_ci_overrides_loudly_and_lifts_only_the_ci_red() {
    let fixture = Fixture::new("ci-override", SCRAMBLED);
    let out = fixture.root.join("proposed.md");
    let (ok, report) = fixture.script_with_ci(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--allow-red-ci",
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
        "completed failure",
    );
    assert!(ok, "--allow-red-ci did not lift the CI red:\n{report}");
    assert!(
        report.contains("OVERRIDDEN by --allow-red-ci"),
        "the override must print what it is, loudly:\n{report}"
    );
    assert!(
        report.contains("could not verify green"),
        "the override must say what it is riding over:\n{report}"
    );
    assert!(out.exists(), "an overridden cut must actually cut");

    // The flag lifts the CI red and NOTHING else: a section the parser
    // refuses still refuses, override or no override.
    let unclassifiable = SCRAMBLED.replace(
        "<!-- family: feature -->\n**A feature entry.**",
        "**A feature entry.**",
    );
    let fixture = Fixture::new("ci-override-not-a-skeleton-key", &unclassifiable);
    let (ok, report) = fixture.script_with_ci(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--allow-red-ci",
            "--dry-run",
            "9.9.9",
        ],
        "completed failure",
    );
    assert!(
        !ok,
        "--allow-red-ci lifted a refusal that is not CI's:\n{report}"
    );
    assert!(report.contains("refusing to cut"), "{report}");
}

// --- M105 S6: the cut refuses a commit without a green performance verdict ---
//
// The seal's perf leg writes `perf-<sha>.json`; the cut reads it at the commit
// that becomes the tag, fail-closed like the CI check: absent, red or
// unreadable refuses, and `--allow-perf-regression "<reason>"` overrides
// loudly with the reason written into the release section.

#[test]
fn the_cut_names_a_green_performance_verdict() {
    let fixture = Fixture::new("perf-green", SCRAMBLED);
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &["--date", "2026-01-02", "--dry-run", "9.9.9"],
    );
    assert!(ok, "a green verdict refused the cut:\n{report}");
    assert!(
        report.contains("the performance verdict is green at"),
        "the cut must say it read the verdict:\n{report}"
    );
}

#[test]
fn the_cut_refuses_an_absent_a_red_and_an_unreadable_performance_verdict_each_by_name() {
    let fixture = Fixture::new("perf-absent", SCRAMBLED);
    let arguments = ["--date", "2026-01-02", "--dry-run", "9.9.9"];
    let (ok, report) = fixture.script_with("cut-release.sh", &arguments, "completed success", None);
    assert!(
        !ok,
        "the cut proceeded with no performance verdict:\n{report}"
    );
    assert!(
        report.contains("no performance verdict at"),
        "the refusal must say the verdict is missing:\n{report}"
    );
    assert!(report.contains("refusing to cut"), "{report}");

    let (ok, report) = fixture.script_with(
        "cut-release.sh",
        &arguments,
        "completed success",
        Some("red"),
    );
    assert!(!ok, "the cut proceeded over a red verdict:\n{report}");
    assert!(
        report.contains("is RED"),
        "the refusal must name the red:\n{report}"
    );

    let (ok, report) = fixture.script_with(
        "cut-release.sh",
        &arguments,
        "completed success",
        Some("maybe"),
    );
    assert!(
        !ok,
        "the cut proceeded over an unreadable verdict:\n{report}"
    );
    assert!(
        report.contains("unreadable is not green"),
        "the refusal must say it could not read the verdict:\n{report}"
    );
}

#[test]
fn allow_perf_regression_writes_its_reason_into_the_release_notes_and_lifts_only_the_perf_red() {
    let fixture = Fixture::new("perf-override", SCRAMBLED);
    let out = fixture.root.join("proposed.md");
    let reason = "peak memory +20% on kolt, accepted for M108's exception";
    let (ok, report) = fixture.script_with(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--allow-perf-regression",
            reason,
            "--out",
            out.to_str().expect("utf-8 path"),
            "9.9.9",
        ],
        "completed success",
        Some("red"),
    );
    assert!(
        ok,
        "--allow-perf-regression did not lift the perf red:\n{report}"
    );
    assert!(
        report.contains("OVERRIDDEN by --allow-perf-regression"),
        "the override must print what it is, loudly:\n{report}"
    );
    let proposed = fs::read_to_string(&out).expect("the overridden cut wrote its CHANGELOG");
    let heading = proposed
        .lines()
        .position(|line| line == "## v9.9.9 — 2026-01-02")
        .expect("the release section is retitled");
    let note = proposed.lines().nth(heading + 2).unwrap_or_default();
    assert!(
        note.starts_with("> Performance: ") && note.contains(reason),
        "the reason must open the release section as a note:\n{proposed}"
    );
    // N146: the verdict is NAMED, never located — the note lands in a
    // tracked file, and the v0.44.0 cut wrote the verdict's home path there.
    assert!(
        note.contains("perf-") && !note.contains(&fixture.home.display().to_string()),
        "the note carries the verdict's machine path:\n{note}"
    );

    // It lifts the performance red and nothing else: red CI still refuses.
    let (ok, report) = fixture.script_with(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--allow-perf-regression",
            reason,
            "--dry-run",
            "9.9.9",
        ],
        "completed failure",
        Some("red"),
    );
    assert!(!ok, "--allow-perf-regression lifted the CI red:\n{report}");
    assert!(report.contains("refusing to cut"), "{report}");

    // And a reason is required: the note is the point of the override.
    let (ok, report) = fixture.script_with(
        "cut-release.sh",
        &[
            "--date",
            "2026-01-02",
            "--allow-perf-regression",
            " ",
            "--dry-run",
            "9.9.9",
        ],
        "completed success",
        Some("red"),
    );
    assert!(!ok, "a blank reason was accepted:\n{report}");
    assert!(report.contains("needs a reason"), "{report}");
}

#[test]
fn the_fold_names_each_precondition_it_cannot_meet() {
    let fixture = Fixture::new("fold", SCRAMBLED);
    // This fixture's premise is a repository missing EVERY precondition, the
    // named origin included — without one, the checks that would need the
    // network skip themselves, which the assertions below pin.
    fixture.git(&["remote", "remove", "origin"]);
    let (ok, report) = fixture.script("fold-release.sh", &["v9.9.9", "--dry-run"]);
    assert!(!ok, "the fold passed a repository with no tag:\n{report}");

    for named in ["no tag v9.9.9 in this repository", "no 'origin' remote"] {
        assert!(
            report.contains(named),
            "the fold must name `{named}`:\n{report}"
        );
    }
    // The checks that need the network say so instead of reaching for it.
    assert!(
        report.contains("skip    release.yml's conclusion"),
        "{report}"
    );
    assert!(
        report.contains("skip    the playground manifest"),
        "{report}"
    );
    assert!(report.contains("nothing was run"), "{report}");

    // With a tag, the branch-level preconditions become reachable.
    fixture.git(&["tag", "v9.9.9"]);
    let (ok, report) = fixture.script("fold-release.sh", &["v9.9.9", "--dry-run"]);
    assert!(!ok, "the fold passed a repository with no main:\n{report}");
    assert!(
        report.contains("no branch 'main' in this repository"),
        "{report}"
    );

    // A dirty worktree holding `main`, and a `next` with nowhere to stand.
    fixture.git(&["branch", "main"]);
    fixture.git(&["checkout", "main"]);
    fs::write(
        fixture.root.join("source.txt"),
        "an edit nobody committed\n",
    )
    .expect("write");
    let (ok, report) = fixture.script("fold-release.sh", &["v9.9.9", "--dry-run"]);
    assert!(!ok, "the fold passed a dirty worktree:\n{report}");
    assert!(
        report.contains("the worktree holding main"),
        "the fold must name the dirty worktree:\n{report}"
    );
    assert!(report.contains("has uncommitted changes"), "{report}");
    assert!(
        report.contains("branch 'next' is checked out in no worktree"),
        "{report}"
    );
}

/// N146 (2): the fold reads ORIGIN's main, not the local one. The v0.43.0
/// fold died at `git push origin main`; the resumed run saw a local main
/// carrying the tag, skipped the push, and origin's main sat two releases
/// behind. Here local main carries the merge and origin's does not: the fold
/// plans the push, and verifies origin afterwards.
#[test]
fn the_fold_pushes_a_main_that_carries_the_tag_only_locally() {
    let fixture = Fixture::new("fold-origin", SCRAMBLED);
    let origin = fixture.root.join("origin.git");
    let init = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(&origin)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git init --bare");
    assert!(init.status.success(), "the bare origin");
    fixture.git(&[
        "remote",
        "set-url",
        "origin",
        origin.to_str().expect("utf-8"),
    ]);
    // No network: the manifest fetch fails the way an offline curl does.
    write_shim(&fixture.bin.join("curl"), "#!/bin/sh\nexit 7\n");
    // The release, as it stands after a fold that died at the push: next and
    // the tag on origin, main merged LOCALLY in a worktree of its own.
    fixture.git(&["tag", "v9.9.9"]);
    fixture.git(&["push", "--quiet", "origin", "next", "v9.9.9"]);
    let main_tree = fixture.root.join("main-tree");
    fixture.git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "main",
        main_tree.to_str().expect("utf-8"),
        "v9.9.9",
    ]);
    let (_, report) = fixture.script("fold-release.sh", &["v9.9.9", "--dry-run"]);
    assert!(
        report.contains("main carries v9.9.9 here but origin's main (absent) does not"),
        "the fold trusted the local main:\n{report}"
    );
    assert!(
        report.contains("push origin main")
            && report.contains("git ls-remote origin refs/heads/main"),
        "the fold must push main and verify origin's:\n{report}"
    );
    // Once origin carries it, there is nothing to push.
    fixture.git(&["push", "--quiet", "origin", "main"]);
    let (_, report) = fixture.script("fold-release.sh", &["v9.9.9", "--dry-run"]);
    assert!(
        report.contains("main already carries v9.9.9, and so does origin's"),
        "{report}"
    );
}

/// Both scripts are executable in the tree, and stay that way. A cut that has
/// to be prefixed with `sh` is a cut whose muscle memory is wrong.
#[test]
fn both_scripts_are_committed_executable() {
    use std::os::unix::fs::PermissionsExt;
    for script in ["cut-release.sh", "fold-release.sh"] {
        let path: &Path = &repository_root().join("scripts").join(script);
        let mode = fs::metadata(path)
            .unwrap_or_else(|_| panic!("stat scripts/{script}"))
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0, "scripts/{script} is not executable");
    }
}

/// The release commit stages EVERY workspace member's manifest (N125, from
/// the cut plan's dry run): `bump-version.sh` rewrites `crates/*/Cargo.toml`,
/// and a hand-named list in `cut-release.sh` had gone stale — it named the six
/// manifests v0.40.0 had and omitted `vilan-rt`, `vilan-rt-sqlite` and
/// `vilan-rust`, so a `--commit` cut would have left three bumped manifests
/// unstaged and tagged the wrong tree.
///
/// The pin RUNS the script's own `release_files` (extracted, so nothing else
/// in the script executes) from the repository root and holds its manifests
/// to the root `Cargo.toml`'s `members`, both directions — a crate that joins
/// the workspace joins the release commit, and nothing outside it does — plus
/// its `exclude` list (F1 M2): `crates/vilan-rt-webview` is outside the
/// workspace (D2a) but under `crates/`, so `bump-version.sh` rewrites its
/// version with the rest and the commit must carry it.
#[test]
fn the_release_commit_stages_every_workspace_members_manifest() {
    let root = repository_root();
    let script = fs::read_to_string(root.join("scripts").join("cut-release.sh"))
        .expect("read scripts/cut-release.sh");
    let start = script
        .find("release_files() {")
        .expect("cut-release.sh defines `release_files`");
    let end = start
        + script[start..]
            .find("\n}\n")
            .expect("`release_files` has a closing brace")
        + 3;
    let definition = &script[start..end];
    let listed = Command::new("sh")
        .current_dir(&root)
        .arg("-c")
        .arg(format!("{definition}\nrelease_files"))
        .output()
        .expect("run release_files");
    assert!(listed.status.success(), "release_files failed");
    let staged: std::collections::BTreeSet<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.ends_with("Cargo.toml"))
        .map(str::to_string)
        .collect();

    let workspace = fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");
    let members_start = workspace.find("members = [").expect("a members list");
    let members_end = members_start + workspace[members_start..].find(']').expect("its end");
    let members: std::collections::BTreeSet<String> = workspace[members_start..members_end]
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('"'))
        .map(|line| format!("{}/Cargo.toml", line.trim_matches(|c| c == '"' || c == ',')))
        .collect();

    assert!(!members.is_empty(), "the workspace names its members");
    let excluded: std::collections::BTreeSet<String> = workspace
        .find("\nexclude = [")
        .map(|start| {
            let end = start + workspace[start..].find(']').expect("its end");
            workspace[start..end]
                .split('"')
                .skip(1)
                .step_by(2)
                .map(|path| format!("{path}/Cargo.toml"))
                .collect()
        })
        .unwrap_or_default();
    let bumped: std::collections::BTreeSet<String> = members.union(&excluded).cloned().collect();
    assert_eq!(
        staged, bumped,
        "the release commit must stage exactly the manifests the bump rewrites: the workspace \
         members' and its excluded crates'"
    );
    assert!(
        script.contains("RELEASE_FILES=\"$(release_files)\""),
        "the staged list and the printed `git add` line are both `release_files`"
    );
}

/// S5: the release commit stages every lockfile the bump refreshes — the
/// workspace's and each excluded crate's own (`crates/*/Cargo.lock`): left
/// unstaged, the tag's tree would hold a lock at the old version, and every
/// `cargo build --locked` of that crate (the release's addon build) fails.
#[test]
fn the_release_commit_stages_every_lockfile_the_bump_refreshes() {
    let root = repository_root();
    let script = fs::read_to_string(root.join("scripts").join("cut-release.sh"))
        .expect("read scripts/cut-release.sh");
    let start = script
        .find("release_files() {")
        .expect("cut-release.sh defines `release_files`");
    let end = start
        + script[start..]
            .find("\n}\n")
            .expect("`release_files` has a closing brace")
        + 3;
    let listed = Command::new("sh")
        .current_dir(&root)
        .arg("-c")
        .arg(format!("{}\nrelease_files", &script[start..end]))
        .output()
        .expect("run release_files");
    assert!(listed.status.success(), "release_files failed");
    let staged: std::collections::BTreeSet<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.ends_with("Cargo.lock"))
        .map(str::to_string)
        .collect();
    let mut locks: std::collections::BTreeSet<String> = fs::read_dir(root.join("crates"))
        .expect("list crates/")
        .flatten()
        .filter(|entry| entry.path().join("Cargo.lock").is_file())
        .map(|entry| format!("crates/{}/Cargo.lock", entry.file_name().to_string_lossy()))
        .collect();
    assert!(
        locks.contains("crates/vilan-rt-gfx-node/Cargo.lock"),
        "the addon keeps a lockfile of its own"
    );
    locks.insert("Cargo.lock".to_string());
    assert_eq!(staged, locks);
}

/// S5: `bump-version.sh` leaves EVERY lockfile a `--locked` build reads at the
/// new version — the workspace's, and each crate's outside it, whose lock
/// records its own version and its path dependencies'. Before S5 it refreshed
/// the workspace's only, and `cargo build --locked` of the dev host's addon
/// (how the release builds it) failed after every bump.
///
/// A fixture tree in the repository's shape: a workspace of one member that
/// excludes two crates, `outer` (a path dependency on `inner`) and `inner`,
/// each with its own lockfile; no registry dependency, so nothing reaches the
/// network. `npm` is a shim (the extension's bump is not this pin's subject).
#[test]
fn the_bump_refreshes_the_lockfiles_of_the_crates_outside_the_workspace() {
    let Some(cargo) = locate("cargo") else {
        eprintln!("skipped: no `cargo` on PATH");
        return;
    };
    let root = support::scratch_root().join(format!("vilan-bump-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let write = |relative: &str, text: &str| {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, text).expect("write a fixture file");
    };
    fs::create_dir_all(root.join("scripts")).expect("scripts/");
    fs::copy(
        repository_root().join("scripts/bump-version.sh"),
        root.join("scripts/bump-version.sh"),
    )
    .expect("copy the script");
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/member\"]\nexclude = [\"crates/outer\", \"crates/inner\"]\n\
         resolver = \"2\"\n",
    );
    let package = |name: &str, extra: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{extra}")
    };
    write("crates/member/Cargo.toml", &package("member", ""));
    write(
        "crates/outer/Cargo.toml",
        &package(
            "outer",
            "\n[dependencies]\ninner = { path = \"../inner\" }\n\n[workspace]\n",
        ),
    );
    write(
        "crates/inner/Cargo.toml",
        &package("inner", "\n[workspace]\n"),
    );
    for name in ["member", "outer", "inner"] {
        write(&format!("crates/{name}/src/lib.rs"), "");
    }
    write("CHANGELOG.md", "## Unreleased\n");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).expect("bin/");
    write_shim(&bin.join("npm"), "#!/bin/sh\nexit 0\n");
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::iter::once(
                cargo.parent().expect("cargo's directory").to_path_buf(),
            ))
            .chain(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            )),
    )
    .expect("a PATH");
    let cargo_in = |directory: &str, arguments: &[&str]| {
        Command::new(&cargo)
            .args(arguments)
            .current_dir(root.join(directory))
            .env("PATH", &path)
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .expect("run cargo")
    };
    // The three lockfiles, at 0.1.0.
    for directory in [".", "crates/outer", "crates/inner"] {
        let output = cargo_in(directory, &["generate-lockfile", "--offline"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let bumped = Command::new("sh")
        .arg("scripts/bump-version.sh")
        .arg("0.2.0")
        .current_dir(&root)
        .env("PATH", &path)
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .expect("run bump-version.sh");
    assert!(
        bumped.status.success(),
        "the bump failed:\n{}{}",
        String::from_utf8_lossy(&bumped.stdout),
        String::from_utf8_lossy(&bumped.stderr)
    );

    for (lock, packages) in [
        ("Cargo.lock", &["member"][..]),
        ("crates/outer/Cargo.lock", &["outer", "inner"][..]),
        ("crates/inner/Cargo.lock", &["inner"][..]),
    ] {
        let text = fs::read_to_string(root.join(lock)).expect("read a lockfile");
        for package in packages {
            assert!(
                text.contains(&format!("name = \"{package}\"\nversion = \"0.2.0\"")),
                "{lock} does not record {package} at 0.2.0:\n{text}"
            );
        }
    }
    for directory in ["crates/outer", "crates/inner"] {
        let output = cargo_in(
            directory,
            &["metadata", "--locked", "--offline", "--format-version", "1"],
        );
        assert!(
            output.status.success(),
            "`cargo metadata --locked` in {directory} after the bump:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = fs::remove_dir_all(&root);
}

/// N152: the cut's awk programs run under EVERY awk the release tooling may
/// meet, and the one construct that split them is a regex interval: mawk
/// 1.3.4 20200120 (Ubuntu 22.04, the self-hosted runner's image) reads `{3,}`
/// as literal text, so `/^-{3,}[ \t]*$/` never matched a `---` rule, the rule
/// stayed inside the entry above it, and the rewrite doubled every separator.
/// The pins above run under whichever awk this machine has; this one reads
/// the script and refuses an interval anywhere but a `grep -E` line, so a
/// newer awk on the developer's box cannot hide one again.
#[test]
fn the_cuts_awk_programs_use_no_regex_interval() {
    let script = fs::read_to_string(repository_root().join("scripts").join("cut-release.sh"))
        .expect("read scripts/cut-release.sh");
    let interval_at = |line: &str| -> Option<usize> {
        let bytes = line.as_bytes();
        (0..bytes.len()).find(|&start| {
            if bytes[start] != b'{' || (start > 0 && bytes[start - 1] == b'$') {
                return false;
            }
            let rest = &line[start + 1..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return false;
            }
            let tail = rest[digits..].trim_start_matches(|c: char| c == ',' || c.is_ascii_digit());
            tail.starts_with('}')
        })
    };
    let offenders: Vec<String> = script
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with('#') && !line.contains("grep -E"))
        .filter(|(_, line)| interval_at(line).is_some())
        .map(|(number, line)| format!("{}: {line}", number + 1))
        .collect();
    assert!(
        offenders.is_empty(),
        "a regex interval in cut-release.sh outside `grep -E` - mawk 1.3.4 20200120 reads it as \
         literal text (N152); spell the repetition out (`---+` for `-{{3,}}`):\n{}",
        offenders.join("\n")
    );
}

/// N152: an applying cut over a performance verdict runs perf_gate.py, which
/// needs Python 3.11+ — and an older one is refused with the other reds,
/// BEFORE anything changes. The apply step used to call it after the version
/// bump (and to skip it silently when `python3` was missing), so a stale
/// Python left a cut half-applied.
#[test]
fn an_applying_cut_refuses_a_python_older_than_3_11_before_changing_anything() {
    let fixture = Fixture::new("old-python", SCRAMBLED);
    fs::write(
        fixture.root.join("scripts/perf_gate.py"),
        "raise SystemExit(1)\n",
    )
    .expect("write the perf_gate stand-in");
    write_shim(
        &fixture.bin.join("python3"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'Python 3.10.12'; exit 0; fi\nexit 1\n",
    );
    let before = fixture.read("CHANGELOG.md");
    let (ok, report) = fixture.script("cut-release.sh", &["--date", "2026-01-02", "9.9.9"]);
    assert!(!ok, "the cut applied under Python 3.10:\n{report}");
    assert!(
        report.contains("Python 3.10.12 is older than 3.11"),
        "the refusal names the Python it found and the floor:\n{report}"
    );
    assert!(report.contains("refusing to cut"), "{report}");
    assert_eq!(
        fixture.read("CHANGELOG.md"),
        before,
        "nothing changed before the refusal"
    );
    // A dry run renders nothing, so it needs no Python and says nothing of it.
    let (ok, report) = fixture.script(
        "cut-release.sh",
        &["--date", "2026-01-02", "--dry-run", "9.9.9"],
    );
    assert!(ok, "a dry run needs no Python:\n{report}");
    assert!(!report.contains("tools (N152)"), "{report}");
}

/// N146: the cut runs the hygiene pin's home-path check on what it WROTE
/// before anything is staged — the v0.44.0 cut wrote two machine paths into
/// tracked files and they were removed by hand. The pin runs the script's own
/// check (extracted, so nothing else executes) over a scratch tree, with a
/// path planted and without.
#[test]
fn the_cut_refuses_a_machine_path_in_what_it_wrote() {
    let root = repository_root();
    let script = fs::read_to_string(root.join("scripts").join("cut-release.sh"))
        .expect("read scripts/cut-release.sh");
    let start = script
        .find("home_paths=\"$(grep")
        .expect("cut-release.sh checks what it wrote for home paths");
    let end = start + script[start..].find("\nfi\n").expect("the check closes") + 4;
    let check = &script[start..end];
    let run = |changelog: &str| {
        let scratch = support::scratch_root().join(format!(
            "vilan-cut-hygiene-{}-{}",
            std::process::id(),
            changelog.len()
        ));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(scratch.join("perf")).expect("create the scratch tree");
        fs::write(scratch.join("CHANGELOG.md"), changelog).expect("write");
        fs::write(scratch.join("perf/budgets.toml"), "tolerance = 0.01\n").expect("write");
        let output = Command::new("sh")
            .current_dir(&scratch)
            .arg("-c")
            .arg(format!(
                "say() {{ printf '%s\\n' \"$*\"; }}\nfail() {{ say \"$*\"; exit 1; }}\nVERSION=9.9.9\n{check}"
            ))
            .output()
            .expect("run the check");
        let _ = fs::remove_dir_all(&scratch);
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    };
    let (ok, report) = run("## v9.9.9\n\n> Performance: see perf-0123.json\n");
    assert!(ok, "a clean tree was refused:\n{report}");
    let planted = format!(
        "## v9.9.9\n\n> Performance: see /{}/someone/perf-0123.json\n",
        "home"
    );
    let (ok, report) = run(&planted);
    assert!(
        !ok,
        "a home path in CHANGELOG.md was let through:\n{report}"
    );
    assert!(report.contains("CHANGELOG.md:3:"), "{report}");
}

// --- The installer's checksum step (backlog §L item 15, the "S half") ------
//
// `scripts/install.sh` downloads a release tarball, verifies it against the
// release's `sha256sums.txt`, and only then unpacks it into the install
// directory. Nothing else in the tree runs that script, and the branch that
// decides whether verification happens AT ALL is chosen by what `command -v`
// finds on PATH — so the two pins below give the script a PATH of their own
// and vary exactly that one thing.
//
// Neither pin reaches the network, and both run the script's `main` end to
// end (it is invoked unconditionally on the last line, so there is no honest
// way to source the file and call `checksum` alone). Hermetic instead by
// construction: the fixture's PATH is a directory holding symlinks to the
// real tools the script looks up, a `curl` shim that writes the two
// "downloads" from local data, and a `tar` shim that plants the two binaries
// extraction would have produced. Nothing outside the fixture is read or
// written, and the install directory is redirected with `$VILAN_INSTALL_DIR`.

/// The tools `scripts/install.sh` resolves through PATH beyond the two the
/// fixture shims. They are symlinked into the fixture's own `bin/` so the
/// scrubbed PATH is still a working environment — which is what makes the
/// ABSENCE of a sha256 tool from it deliberate rather than incidental.
const INSTALLER_TOOLS: [&str; 9] = [
    "uname", "mktemp", "grep", "rm", "mkdir", "chmod", "tail", "sed", "head",
];

/// The fixture's `curl`: no network. It writes whatever the installer asked
/// for at the path the installer named — the tarball and the VS Code
/// extension as a few bytes of stand-in text each, and `sha256sums.txt` with
/// a line for both, each either the stand-in's true digest or a placeholder
/// that cannot match it, per `$VILAN_FIXTURE_SUMS`: `real` (both true),
/// `bogus` (both placeholders), `bogus-vsix` (only the extension's).
///
/// The sums arrive BEFORE the extension is downloaded, so its digest is taken
/// over a stand-in written beside them — the same bytes the later download
/// writes.
const CURL_SHIM: &str = r#"#!/bin/sh
set -eu
out=""
url=""
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
dir="${out%/*}"
digest() {
    if command -v sha256sum > /dev/null 2>&1; then
        sha256sum "$1"
    else
        shasum -a 256 "$1"
    fi
}
placeholder() {
    printf '%s  %s\n' \
        0000000000000000000000000000000000000000000000000000000000000000 "$1"
}
case "$url" in
    *sha256sums.txt)
        asset=""
        for candidate in "$dir"/vilan-*.tar.gz; do asset="${candidate##*/}"; done
        mkdir "$dir/stand-ins"
        printf 'a stand-in for the extension\n' > "$dir/stand-ins/vilan-vscode.vsix"
        if [ "$VILAN_FIXTURE_SUMS" = bogus ]; then
            placeholder "$asset" > "$out"
        else
            (cd "$dir" && digest "$asset") > "$out"
        fi
        if [ "$VILAN_FIXTURE_SUMS" = real ]; then
            (cd "$dir/stand-ins" && digest vilan-vscode.vsix) >> "$out"
        else
            placeholder vilan-vscode.vsix >> "$out"
        fi
        ;;
    *.vsix) printf 'a stand-in for the extension\n' > "$out" ;;
    *) printf 'a stand-in for the release tarball\n' > "$out" ;;
esac
"#;

/// The fixture's VS Code CLI (`code` on PATH, or a VS Code Server's
/// `code-server`): records its arguments and the bytes of the extension it was
/// handed in `$HOME/editor.log`, then exits with `$VILAN_FIXTURE_EDITOR_EXIT`
/// — or, for an install by gallery id (no `.vsix` argument), with
/// `$VILAN_FIXTURE_GALLERY_EXIT` when that is set: an unreachable gallery
/// (E230).
const EDITOR_SHIM: &str = r#"#!/bin/sh
printf '%s\n' "${0##*/} $*" >> "$HOME/editor.log"
from_file=""
for argument in "$@"; do
    case "$argument" in
        # builtins only: the fixture PATH holds no `cat`.
        *.vsix)
            from_file=1
            while IFS= read -r line; do printf '%s\n' "$line"; done < "$argument" >> "$HOME/editor.log"
            ;;
    esac
done
if [ -z "$from_file" ] && [ -n "${VILAN_FIXTURE_GALLERY_EXIT:-}" ]; then
    if [ "$VILAN_FIXTURE_GALLERY_EXIT" != 0 ]; then
        echo "Failed Installing Extensions: the gallery is unreachable" >&2
    fi
    exit "$VILAN_FIXTURE_GALLERY_EXIT"
fi
if [ "${VILAN_FIXTURE_EDITOR_EXIT:-0}" != 0 ]; then
    echo "the editor refused the extension" >&2
fi
exit "${VILAN_FIXTURE_EDITOR_EXIT:-0}"
"#;

/// The fixture's `tar`: unpacks nothing, plants the two executables the
/// installer expects to find after extraction so `main` can run to its end —
/// and the dev host's addon named `$VILAN_FIXTURE_ADDON`, when that is set
/// (S5). A listing (`-t…`) names what an extraction would plant.
const TAR_SHIM: &str = r#"#!/bin/sh
set -eu
dest="."
list=""
while [ $# -gt 0 ]; do
    case "$1" in
        -C) dest="$2"; shift 2 ;;
        -t*) list=1; shift ;;
        *) shift ;;
    esac
done
if [ -n "$list" ]; then
    printf './vilan\n./vilan-lsp\n'
    [ -z "${VILAN_FIXTURE_ADDON:-}" ] || printf './%s\n' "$VILAN_FIXTURE_ADDON"
    exit 0
fi
printf '#!/bin/sh\necho vilan 9.9.9 fixture\n' > "$dest/vilan"
printf '#!/bin/sh\necho vilan-lsp 9.9.9 fixture\n' > "$dest/vilan-lsp"
[ -z "${VILAN_FIXTURE_ADDON:-}" ] || printf 'the new addon\n' > "$dest/$VILAN_FIXTURE_ADDON"
"#;

/// The first entry of the TEST process's PATH holding `name` — the fixture's
/// own PATH is built out of what this finds.
fn locate(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// Whichever sha256 checker this machine has, if it has one at all — the same
/// two names, in the same order, `checksum()` itself looks for.
fn sha256_tool() -> Option<PathBuf> {
    locate("sha256sum").or_else(|| locate("shasum"))
}

/// A scratch tree holding a copy of `scripts/install.sh` and the PATH it will
/// be run with. `sha256_tool` is the one variable: `Some` links that checker
/// into the fixture PATH, `None` leaves the script with no way to verify what
/// it downloaded.
struct Installer {
    root: PathBuf,
    bin: PathBuf,
}

impl Installer {
    fn new(name: &str, sha256_tool: Option<&Path>) -> Installer {
        use std::os::unix::fs::symlink;

        let root = support::scratch_root().join(format!(
            "vilan-install-script-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).expect("create the fixture PATH");
        fs::create_dir_all(root.join("home")).expect("create the scratch home");
        fs::create_dir_all(root.join("scripts")).expect("create scripts/");
        fs::copy(
            repository_root().join("scripts").join("install.sh"),
            root.join("scripts").join("install.sh"),
        )
        .expect("copy install.sh into the fixture");

        for tool in INSTALLER_TOOLS {
            let real = locate(tool).unwrap_or_else(|| panic!("no `{tool}` on this machine's PATH"));
            symlink(real, bin.join(tool)).expect("link a real tool into the fixture PATH");
        }
        if let Some(tool) = sha256_tool {
            let linked = tool.file_name().expect("the checker's own name");
            symlink(tool, bin.join(linked)).expect("link the sha256 tool into the fixture PATH");
        }
        write_shim(&bin.join("curl"), CURL_SHIM);
        write_shim(&bin.join("tar"), TAR_SHIM);
        Installer { root, bin }
    }

    /// Runs the copied installer and returns `(exit ok, stdout+stderr)`.
    /// `correct_sums` decides what the fixture's `curl` puts in
    /// `sha256sums.txt`: the download's true digest, or a placeholder that
    /// cannot match it.
    fn run(&self, correct_sums: bool) -> (bool, String) {
        self.run_with(if correct_sums { "real" } else { "bogus" }, &[], &[])
    }

    /// `run` with the fixture's sums mode by name (see `CURL_SHIM`), the
    /// installer's own arguments, and extra environment.
    fn run_with(
        &self,
        sums: &str,
        arguments: &[&str],
        environment: &[(&str, &str)],
    ) -> (bool, String) {
        // `/bin/sh` by absolute path: the child's PATH is the fixture's, and
        // the point of this fixture is that nothing else on the machine is
        // reachable from inside the script.
        let output = Command::new("/bin/sh")
            .arg("scripts/install.sh")
            .args(arguments)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", &self.bin)
            .env("HOME", self.home())
            .env("TMPDIR", &self.root)
            .env(
                "VILAN_INSTALL_DIR",
                self.installed().parent().expect("bin/"),
            )
            .env("VILAN_FIXTURE_SUMS", sums)
            .envs(environment.iter().copied())
            .output()
            .expect("run scripts/install.sh");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    /// Where a completed install would leave the compiler.
    fn installed(&self) -> PathBuf {
        self.root.join("install").join("vilan")
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Puts `code` on the fixture's PATH.
    fn with_code_on_path(self) -> Installer {
        write_shim(&self.bin.join("code"), EDITOR_SHIM);
        self
    }

    /// Plants a VS Code Server under the fixture's home, the way Remote-SSH /
    /// Tunnels / WSL leave one: `~/.vscode-server/bin/<commit>/bin/code-server`.
    fn with_vscode_server(self) -> Installer {
        let cli = self.home().join(".vscode-server/bin/0123abcd/bin");
        fs::create_dir_all(&cli).expect("create the server's bin/");
        write_shim(&cli.join("code-server"), EDITOR_SHIM);
        self
    }

    /// What the fixture's VS Code CLI was asked to do, or `""` if it never ran.
    fn editor_log(&self) -> String {
        fs::read_to_string(self.home().join("editor.log")).unwrap_or_default()
    }
}

impl Drop for Installer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_shim(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).expect("write a fixture shim");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make the shim executable");
}

/// The green side of item 15: with a checker on PATH the verification is
/// real. The correct digest lets the install through to its end, and a
/// digest that does not match the bytes stops it — which is what proves the
/// comparison is actually performed rather than merely reached.
#[test]
fn the_installer_verifies_the_download_when_a_sha256_tool_is_present() {
    let Some(tool) = sha256_tool() else {
        // A host with neither `sha256sum` nor `shasum` is the world the
        // ignored pin below describes, not this one's; there is nothing here
        // to verify with.
        return;
    };
    let installer = Installer::new("verified", Some(&tool));

    let (ok, report) = installer.run(true);
    assert!(ok, "a matching checksum did not install:\n{report}");
    assert!(
        report.contains("installed vilan 9.9.9"),
        "the install must run past the checksum step to its end:\n{report}"
    );
    assert!(
        !report.contains("skipping"),
        "a verified install must not claim anything was skipped:\n{report}"
    );
    assert!(installer.installed().exists(), "nothing was installed");

    // The same run against a digest that cannot match: refused, by name.
    let installer = Installer::new("mismatched", Some(&tool));
    let (ok, report) = installer.run(false);
    assert!(!ok, "a mismatched checksum installed anyway:\n{report}");
    assert!(
        report.contains("checksum mismatch for vilan-"),
        "the refusal must name the asset it could not verify:\n{report}"
    );
    assert!(
        !installer.installed().exists(),
        "a refused install must leave nothing behind:\n{report}"
    );
}

/// Item 15's S half: `checksum()` fails CLOSED. "No sha256 tool on PATH" is a
/// reason to stop, never a reason to SKIP verification — the one machine that
/// cannot check the bytes is exactly the one that must not install them blind.
/// The refusal speaks in `install:`'s own voice on stderr with a non-zero exit,
/// and "skipping" is not an outcome the installer may offer on either stream.
#[test]
fn the_installer_refuses_when_no_sha256_tool_can_verify_the_download() {
    let installer = Installer::new("unverifiable", None);
    let (ok, report) = installer.run(false);

    assert!(
        !ok,
        "install.sh exited 0 with no way to verify what it downloaded:\n{report}"
    );
    assert!(
        report.contains("install: ") && report.contains("sha256"),
        "the refusal must say, in install's own voice, that it has no sha256 \
         tool to verify with:\n{report}"
    );
    assert!(
        !report.contains("skipping"),
        "skipping verification is not an outcome the installer may offer:\n{report}"
    );
    assert!(
        !installer.installed().exists(),
        "an unverified archive was installed:\n{report}"
    );
}

// --- E229: the installer delivers the VS Code extension --------------------
//
// The release has shipped `vilan-vscode.vsix` since the extension existed and
// no installer ever installed it, so an editor could run an extension a whole
// order older than its language server without anything noticing (the owner's
// ran 0.40.0 against a 0.41.1 toolchain — no `vilan.autoClosing.generics`, the
// doubled `>` of E214 live a full order after its fix). The installer now
// installs it wherever a VS Code CLI is found, verified against the same
// `sha256sums.txt` as the toolchain, behind an opt-out.

/// `code` on PATH: the extension is downloaded and verified with the
/// toolchain, and then installed from the GALLERY by id (E230) — an
/// unversioned gallery install is one VS Code keeps updated, where a vsix
/// install is pinned — forced over whatever is there, and the summary says so.
#[test]
fn e229_the_installer_installs_the_extension_when_code_is_on_path() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("e229-code", Some(&tool)).with_code_on_path();
    let (ok, report) = installer.run_with("real", &[], &[]);
    assert!(ok, "the install failed:\n{report}");
    assert!(
        installer.installed().exists(),
        "the toolchain was not installed:\n{report}"
    );
    assert_eq!(
        installer.editor_log(),
        "code --install-extension vilan-lang.vilan --force\n",
        "`code` must be asked for the gallery id, forced over an older one"
    );
    assert!(
        report.contains("VS Code extension: installed vilan-lang.vilan from the gallery")
            && report.contains("reload VS Code"),
        "the summary must say the extension was installed and what to do next:\n{report}"
    );
}

/// E230: the gallery unreachable, the release's own vsix — the file the
/// installer downloaded and VERIFIED before anything was installed.
#[test]
fn e230_an_unreachable_gallery_falls_back_to_the_verified_vsix() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("e230-offline", Some(&tool)).with_code_on_path();
    let (ok, report) = installer.run_with("real", &[], &[("VILAN_FIXTURE_GALLERY_EXIT", "1")]);
    assert!(ok, "the install failed:\n{report}");
    let log = installer.editor_log();
    let calls: Vec<&str> = log.lines().collect();
    assert_eq!(
        calls[0], "code --install-extension vilan-lang.vilan --force",
        "{log}"
    );
    assert!(
        calls[1].starts_with("code --install-extension ")
            && calls[1].ends_with("vilan-vscode.vsix --force"),
        "{log}"
    );
    assert!(
        log.contains("a stand-in for the extension"),
        "`code` must be handed the DOWNLOADED file, not a path to nothing:\n{log}"
    );
    assert!(
        report.contains(
            "VS Code extension: installed vilan-vscode.vsix (the gallery was unreachable)"
        ),
        "{report}"
    );
}

/// The opt-out, both spellings: `--no-vscode` (`sh -s -- --no-vscode` through
/// the pipe) and `VILAN_NO_VSCODE=1`. Neither downloads the extension nor
/// touches the editor, and the summary says why.
#[test]
fn e229_the_extension_install_is_opted_out_by_flag_or_environment() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    for (name, arguments, environment) in [
        ("e229-flag", &["--no-vscode"][..], &[][..]),
        ("e229-env", &[][..], &[("VILAN_NO_VSCODE", "1")][..]),
    ] {
        let installer = Installer::new(name, Some(&tool)).with_code_on_path();
        // `bogus-vsix`: had the extension been downloaded and verified, the
        // run would have been refused — the opt-out skips the download itself.
        let (ok, report) = installer.run_with("bogus-vsix", arguments, environment);
        assert!(ok, "{name}: the opted-out install failed:\n{report}");
        assert!(
            installer.installed().exists(),
            "{name}: no toolchain:\n{report}"
        );
        assert_eq!(installer.editor_log(), "", "{name}: the editor was touched");
        assert!(
            report.contains("VS Code extension: not installed (--no-vscode / VILAN_NO_VSCODE)"),
            "{name}: the summary must name the opt-out:\n{report}"
        );
        assert!(
            !report.contains("downloading vilan-vscode.vsix"),
            "{name}:\n{report}"
        );
    }
}

/// No VS Code on the machine: the toolchain installs as before, nothing is
/// downloaded for an editor that is not there, and the summary says where the
/// extension is for an editor installed later.
#[test]
fn e229_without_a_vscode_cli_the_summary_says_where_the_extension_is() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("e229-none", Some(&tool));
    let (ok, report) = installer.run_with("bogus-vsix", &[], &[]);
    assert!(ok, "the install failed:\n{report}");
    assert!(
        report.contains("VS Code extension: not installed (no `code` on PATH)")
            && report.contains("vilan-vscode.vsix on https://github.com/vilan-lang/vilan/releases"),
        "the summary must say why and where:\n{report}"
    );
}

/// No `code` on PATH but a VS Code Server in the home directory (Remote-SSH,
/// Tunnels, a WSL shell without the Windows launcher): the server's own CLI
/// installs the extension where the remote editor loads it from.
#[test]
fn e229_a_vscode_server_cli_installs_the_extension_when_code_is_absent() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("e229-server", Some(&tool)).with_vscode_server();
    let (ok, report) = installer.run_with("real", &[], &[]);
    assert!(ok, "the install failed:\n{report}");
    let log = installer.editor_log();
    assert!(
        log.starts_with("code-server --install-extension ") && log.contains("--force"),
        "the server's CLI must be asked to install the vsix:\n{log}"
    );
    assert!(
        report.contains("VS Code extension: installed vilan-lang.vilan from the gallery"),
        "{report}"
    );
}

/// The extension is verified like the toolchain, and BEFORE anything is
/// installed: a digest that does not match refuses the whole install, by name.
#[test]
fn e229_an_extension_that_does_not_verify_refuses_the_whole_install() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("e229-mismatch", Some(&tool)).with_code_on_path();
    let (ok, report) = installer.run_with("bogus-vsix", &[], &[]);
    assert!(!ok, "an unverifiable extension installed anyway:\n{report}");
    assert!(
        report.contains("checksum mismatch for vilan-vscode.vsix"),
        "{report}"
    );
    assert!(
        !installer.installed().exists(),
        "a refused install must leave nothing behind — the toolchain included:\n{report}"
    );
    assert_eq!(
        installer.editor_log(),
        "",
        "the editor was handed an unverified file"
    );
}

/// The editor refusing the extension is REPORTED, never a failed install: the
/// toolchain is already in place, and the summary quotes the editor's reason.
#[test]
fn e229_an_editor_that_refuses_the_extension_does_not_fail_the_install() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("e229-refused", Some(&tool)).with_code_on_path();
    let (ok, report) = installer.run_with("real", &[], &[("VILAN_FIXTURE_EDITOR_EXIT", "1")]);
    assert!(ok, "the editor's refusal failed the install:\n{report}");
    assert!(installer.installed().exists());
    assert!(
        report.contains("VS Code extension: NOT installed")
            && report.contains("the editor refused the extension"),
        "the summary must say the extension is missing, and why:\n{report}"
    );
}

/// An option the installer does not know is refused rather than ignored — a
/// misspelled `--no-vscode` must not install the extension anyway.
/// S5: the archive's dev host addon lands beside `vilan` (the whole archive
/// is unpacked there), another version's addon is removed, a source
/// checkout's plain-named one is left, and the summary says what happened.
#[test]
fn the_installer_places_the_dev_host_addon_and_removes_other_versions() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("addon", Some(&tool));
    let install = installer.installed().parent().expect("bin/").to_path_buf();
    fs::create_dir_all(&install).expect("the install directory");
    for old in ["libvilan_rt_gfx_node-0.1.0.so", "libvilan_rt_gfx_node.so"] {
        fs::write(install.join(old), "an old addon").expect("seed");
    }
    let (ok, report) = installer.run_with(
        "real",
        &["--no-vscode"],
        &[("VILAN_FIXTURE_ADDON", "libvilan_rt_gfx_node-9.9.9.so")],
    );
    assert!(ok, "the install failed:\n{report}");
    assert_eq!(
        fs::read_to_string(install.join("libvilan_rt_gfx_node-9.9.9.so")).expect("the addon"),
        "the new addon\n"
    );
    assert!(
        !install.join("libvilan_rt_gfx_node-0.1.0.so").exists(),
        "another version's addon survived:\n{report}"
    );
    assert!(
        install.join("libvilan_rt_gfx_node.so").exists(),
        "a source checkout's plain-named addon was removed"
    );
    assert!(
        report.contains(
            "JavaScript dev host: installed its node addon, libvilan_rt_gfx_node-9.9.9.so"
        ),
        "{report}"
    );
}

/// An archive from a release before the addon shipped installs as before,
/// says there is no addon, and removes nothing.
#[test]
fn the_installer_installs_an_archive_without_the_addon_cleanly() {
    let Some(tool) = sha256_tool() else {
        return;
    };
    let installer = Installer::new("no-addon", Some(&tool));
    let install = installer.installed().parent().expect("bin/").to_path_buf();
    fs::create_dir_all(&install).expect("the install directory");
    fs::write(
        install.join("libvilan_rt_gfx_node-0.1.0.so"),
        "an old addon",
    )
    .expect("seed");
    let (ok, report) = installer.run_with("real", &["--no-vscode"], &[]);
    assert!(ok, "the install failed:\n{report}");
    assert!(report.contains("installed vilan 9.9.9"), "{report}");
    assert!(
        report.contains("JavaScript dev host: this release carries no node addon"),
        "{report}"
    );
    assert!(install.join("libvilan_rt_gfx_node-0.1.0.so").exists());
}

#[test]
fn e229_an_unknown_installer_option_is_refused() {
    let installer = Installer::new("e229-unknown", sha256_tool().as_deref());
    let (ok, report) = installer.run_with("real", &["--no-vs-code"], &[]);
    assert!(!ok, "a misspelled option was ignored:\n{report}");
    assert!(report.contains("unknown option: --no-vs-code"), "{report}");
    assert!(!installer.installed().exists());
}

// ---------------------------------------------------------------------------
// N161: `perf_gate.py ratchet --release` resets only the bumps of the classes it
// MEASURED. The seal's verdict measures the `reference` class; the `ci` class is
// measured by CI's own `perf` job, so a `ci` bump reset with nothing absorbed
// turned the v0.46.0 release commit's own CI red (math x1.019, watch x1.019, todo
// x1.005). Two paths absorb it - the green CI run's `perf-measured` artifact,
// given (`--ci-from`) or fetched with `gh` (`--ci-run-of`, which the cut passes) -
// and without either the bump stays in budgets.toml and the ratchet says so.
// ---------------------------------------------------------------------------

/// A reference row and a `ci` row for one subject, each with its own bump.
const N161_BUDGETS: &str = r#"# fixture budgets
tolerance = 0.01

[[row]]
subject = "example:math"
counter = "instructions:u"
class = "reference"
ceiling = 1_000_000
measured_at = "old"

[[row]]
subject = "example:math"
counter = "callgrind"
class = "ci"
ceiling = 500_000
measured_at = "old"
tolerance = 0.005

[[bump]]
subject = "example:math"
class = "reference"
ratio = 1.02
reason = "x"
item = "M1"

[[bump]]
subject = "example:math"
class = "ci"
ratio = 1.02
reason = "y"
item = "M2"
"#;

/// The seal's verdict: the `reference` class only.
const N161_VERDICT: &str = r#"{"sha": "0123456789", "verdict": "green", "counter": "instructions:u",
    "class": "reference", "t2": {"results": {"example:math": {"instructions": 1010000, "exit": 0}}}}"#;

/// CI's `perf-measured/measured.json`: the `ci` class, callgrind.
const N161_CI_MEASURED: &str = r#"{"counter": "callgrind", "class": "ci",
    "results": {"example:math": {"instructions": 505000, "exit": 0}}}"#;

/// `perf_gate.py ratchet --release` over the fixture budgets, `PATH` as given.
/// Returns (the report, the budgets as written).
fn n161_release_ratchet(name: &str, path: &str, extra: &[&str], ci_json: bool) -> (String, String) {
    let scratch = support::scratch_root().join(format!("vilan-n161-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("create the scratch directory");
    let budgets = scratch.join("budgets.toml");
    fs::write(&budgets, N161_BUDGETS).expect("write the fixture budgets");
    let verdict = scratch.join("perf-0123.json");
    fs::write(&verdict, N161_VERDICT).expect("write the fixture verdict");
    let ci = scratch.join("ci-measured.json");
    fs::write(&ci, N161_CI_MEASURED).expect("write CI's measurement");
    let mut command = Command::new("python3");
    command
        .env("PATH", path)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(repository_root().join("scripts/perf_gate.py"))
        .arg("--budgets")
        .arg(&budgets)
        .arg("--work")
        .arg(&scratch)
        .args(["ratchet", "--release", "--from"])
        .arg(&verdict)
        .args(extra);
    if ci_json {
        command.arg("--ci-from").arg(&ci);
    }
    let output = command.output().expect("run scripts/perf_gate.py");
    let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
    report.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "the ratchet failed:\n{report}");
    let written = fs::read_to_string(&budgets).expect("read the ratcheted budgets");
    let _ = fs::remove_dir_all(&scratch);
    (report, written)
}

/// A PATH holding python3 and, when `gh` is `Some`, that shim as `gh` - and
/// nothing else, so the machine's own gh (authenticated, networked) can never
/// answer for the fixture.
fn n161_path(name: &str, gh: Option<&str>) -> String {
    let bin = support::scratch_root().join(format!("vilan-n161-bin-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&bin);
    fs::create_dir_all(&bin).expect("create the PATH directory");
    let python = locate("python3").expect("python3 on PATH");
    std::os::unix::fs::symlink(&python, bin.join("python3")).expect("link python3");
    if let Some(body) = gh {
        write_shim(&bin.join("gh"), body);
    }
    bin.to_string_lossy().into_owned()
}

#[test]
fn n161_a_release_ratchet_keeps_the_ci_bump_a_reference_verdict_never_measured() {
    // No second measurement, and nothing to fetch it with: the reference bump
    // is absorbed and reset, the ci bump and its ceiling are LEFT, and the
    // ratchet says so.
    let path = n161_path("kept", None);
    let (report, written) = n161_release_ratchet("kept", &path, &[], false);
    assert!(
        written.contains("ceiling = 1_010_000"),
        "the reference bump is absorbed:\n{written}"
    );
    assert_eq!(
        written.matches("[[bump]]").count(),
        1,
        "exactly the ci bump survives:\n{written}"
    );
    assert!(
        written.contains("class = \"ci\"\nratio = 1.02"),
        "the surviving bump is the ci one:\n{written}"
    );
    assert!(
        written.contains("ceiling = 500_000"),
        "the ci row is untouched:\n{written}"
    );
    assert!(
        report.contains("KEPT the bump on example:math x1.02 (class ci)"),
        "the ratchet says what it left:\n{report}"
    );
    // And with --ci-run-of but no gh on PATH: kept, with the reason.
    let (report, written) = n161_release_ratchet(
        "kept-no-gh",
        &path,
        &["--ci-run-of", "0123456789abcdef"],
        false,
    );
    assert_eq!(written.matches("[[bump]]").count(), 1, "{written}");
    assert!(report.contains("gh is not installed"), "{report}");
}

#[test]
fn n161_a_release_ratchet_absorbs_the_ci_bump_from_a_given_measurement() {
    let path = n161_path("given", None);
    let (report, written) = n161_release_ratchet("given", &path, &[], true);
    assert!(
        written.contains("ceiling = 1_010_000") && written.contains("ceiling = 505_000"),
        "both classes' bumped rows take their measured count:\n{written}"
    );
    assert!(
        !written.contains("[[bump]]"),
        "both bumps are settled and reset:\n{written}"
    );
    assert!(
        written.contains("tolerance = 0.005"),
        "the ci row keeps its own tolerance:\n{written}"
    );
    assert!(!report.contains("KEPT"), "{report}");
}

/// A `gh` that answers `run list` with a run id and `run download` with CI's
/// measurement, the way the real one prints the cooked `--jq` result and writes
/// the artifact's files under `-D`.
const N161_GH: &str = r#"#!/bin/sh
case "$1 $2" in
    "run list")
        if [ "${VILAN_FIXTURE_RUNS:-1}" = 0 ]; then exit 0; fi
        echo 424242
        ;;
    "run download")
        while [ $# -gt 0 ]; do [ "$1" = -D ] && dir="$2"; shift; done
        # printf is a builtin: the fixture PATH holds python3 and this shim only.
        printf '%s\n' '{"counter": "callgrind", "class": "ci",' \
            ' "results": {"example:math": {"instructions": 505000, "exit": 0}}}' \
            > "$dir/measured.json"
        ;;
    *) exit 1 ;;
esac
"#;

#[test]
fn n161_the_cut_fetches_the_ci_measurement_with_gh_when_a_ci_bump_is_waiting() {
    let path = n161_path("fetched", Some(N161_GH));
    let (report, written) = n161_release_ratchet(
        "fetched",
        &path,
        &["--ci-run-of", "0123456789abcdef", "--ci-repo", "owner/repo"],
        false,
    );
    assert!(
        written.contains("ceiling = 505_000") && !written.contains("[[bump]]"),
        "the ci bump is absorbed from the fetched run:\n{written}"
    );
    assert!(
        written.contains("ci rows from CI's perf job at 0123456789"),
        "the row's stamp says where its count came from:\n{written}"
    );
    assert!(!report.contains("KEPT"), "{report}");
}

#[test]
fn n161_a_run_with_no_green_ci_at_the_commit_leaves_the_bump_and_says_why() {
    let path = n161_path(
        "norun",
        Some(&N161_GH.replace("${VILAN_FIXTURE_RUNS:-1}", "0")),
    );
    let (report, written) =
        n161_release_ratchet("norun", &path, &["--ci-run-of", "0123456789abcdef"], false);
    assert_eq!(written.matches("[[bump]]").count(), 1, "{written}");
    assert!(
        report.contains("ci.yml has no green run at 0123456789"),
        "{report}"
    );
}

#[test]
fn n161_the_cut_passes_the_ratchet_the_commit_it_tags_from() {
    // The apply step cannot be run in a fixture (it bumps real manifests), so
    // the wiring is held as text: the ratchet call carries `--ci-run-of` with
    // the TARGET sha, and the repo when the CI check found one.
    let script = fs::read_to_string(repository_root().join("scripts/cut-release.sh"))
        .expect("read cut-release.sh");
    let call = script
        .lines()
        .skip_while(|line| !line.contains("perf_gate.py ratchet --from"))
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        call.contains("--release") && call.contains("--ci-run-of \"$TARGET\""),
        "the cut's ratchet call must name the commit whose green CI run holds the ci counts:\n{call}"
    );
}

/// The release workflow's `build` job, as text: from its key to the next
/// job's (`vsix:`).
fn release_build_job() -> String {
    let workflow = fs::read_to_string(repository_root().join(".github/workflows/release.yml"))
        .expect("read release.yml");
    let start = workflow.find("\n  build:\n").expect("a `build` job");
    let end = start
        + workflow[start..]
            .find("\n  vsix:\n")
            .expect("the `vsix` job after it");
    workflow[start..end].to_string()
}

/// One step of `job`, by its name, up to the next step.
fn step<'a>(job: &'a str, name: &str) -> &'a str {
    let start = job
        .find(&format!("- name: {name}\n"))
        .unwrap_or_else(|| panic!("no step named {name:?} in the build job"));
    let rest = &job[start + 1..];
    let end = rest.find("\n      - ").map_or(rest.len(), |at| at + 1);
    &rest[..end]
}

/// S5: both packaging steps (the tarball's and the Windows zip's) put the dev
/// host's addon in the archive under its versioned name with its notices,
/// every leg builds it (the Linux legs in the pinned manylinux container, and
/// assert the glibc floor), the build-machine path check covers it, and the
/// smoke runs on every leg that can run its own target.
#[test]
fn every_release_archive_carries_the_dev_host_addon_and_is_smoked() {
    let job = release_build_job();
    for (name, addon, notices) in [
        (
            "Package",
            "cp \"$ADDON_BUILT\" \"dist/$ADDON_SHIPPED\"",
            "dist/THIRD-PARTY-NOTICES-gfx-node.txt",
        ),
        (
            "Package (Windows)",
            "Copy-Item $env:ADDON_BUILT \"dist/$env:ADDON_SHIPPED\"",
            "dist/THIRD-PARTY-NOTICES-gfx-node.txt",
        ),
    ] {
        let packaging = step(&job, name);
        assert!(
            packaging.contains(addon),
            "{name} does not pack the addon:\n{packaging}"
        );
        assert!(
            packaging.contains(notices),
            "{name} does not pack its notices:\n{packaging}"
        );
    }
    let tarball = step(&job, "Package");
    assert!(
        tarball.contains("\"$ADDON_SHIPPED\" THIRD-PARTY-NOTICES-gfx-node.txt"),
        "the tarball's file list does not name the addon and its notices:\n{tarball}"
    );
    let build = step(&job, "Build (build paths remapped away)");
    assert!(
        build.contains("echo \"ADDON_SHIPPED=${addon_file%.*}-$version.${addon_file##*.}\""),
        "the shipped name is not `<stem>-<version>.<extension>`:\n{build}"
    );
    assert!(
        build.contains("crates/vilan-rt-gfx-node/Cargo.toml") && build.contains("bump-version.sh"),
        "the build does not hold the addon's version to the toolchain's:\n{build}"
    );
    let native = step(&job, "Build the dev host's addon");
    assert!(
        native.contains("--locked --target ${{ matrix.addon_target }}")
            && native.contains("--manifest-path crates/vilan-rt-gfx-node/Cargo.toml"),
        "{native}"
    );
    let linux = step(
        &job,
        "Build the dev host's addon (glibc 2.28, manylinux_2_28)",
    );
    assert!(
        linux.contains("scripts/gfx-addon-manylinux.sh ${{ matrix.addon_target }}"),
        "{linux}"
    );
    let floor = step(&job, "The addon loads on glibc 2.28");
    assert!(
        floor.contains("scripts/check-glibc-floor.sh \"$ADDON_BUILT\" 2.28"),
        "{floor}"
    );
    let paths = step(&job, "No build-machine paths in the binaries");
    assert!(paths.contains("\"$ADDON_BUILT\""), "{paths}");
    let smoke = step(&job, "The shipped toolchain runs a GPU app on the dev host");
    assert!(
        smoke.contains("if: matrix.target != 'x86_64-apple-darwin'")
            && smoke.contains("scripts/dev-host-smoke.sh \"$RUNNER_TEMP/smoke\""),
        "{smoke}"
    );
    // Every Linux leg's addon is a glibc build, every other leg's is its own
    // target's.
    let targets: Vec<&str> = job
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- target: "))
        .collect();
    let addon_targets: Vec<&str> = job
        .lines()
        .filter_map(|line| line.trim().strip_prefix("addon_target: "))
        .collect();
    assert_eq!(targets.len(), 5, "{targets:?}");
    assert_eq!(targets.len(), addon_targets.len(), "{addon_targets:?}");
    for (target, addon) in targets.iter().zip(&addon_targets) {
        let expected = target.replace("-unknown-linux-musl", "-unknown-linux-gnu");
        assert_eq!(*addon, expected, "the addon's target on the {target} leg");
    }

    // The manylinux images are pinned by digest, one per Linux architecture.
    let script = fs::read_to_string(repository_root().join("scripts/gfx-addon-manylinux.sh"))
        .expect("read scripts/gfx-addon-manylinux.sh");
    for architecture in ["x86_64", "aarch64"] {
        let pinned = format!("IMAGE=\"quay.io/pypa/manylinux_2_28_{architecture}@sha256:");
        let at = script
            .find(&pinned)
            .unwrap_or_else(|| panic!("the {architecture} image is not pinned by digest"));
        let digest = &script[at + pinned.len()..][..64];
        assert!(
            digest
                .chars()
                .all(|character| character.is_ascii_hexdigit()),
            "{digest}"
        );
    }
}

/// S5 changes what each archive holds, not which archives a release has: the
/// asset list `publish` asserts is the one it was.
#[test]
fn the_release_asset_list_is_unchanged_by_the_addon() {
    let workflow = fs::read_to_string(repository_root().join(".github/workflows/release.yml"))
        .expect("read release.yml");
    let start = workflow.find("<<'ASSETS'\n").expect("the asset list") + "<<'ASSETS'\n".len();
    let end = start + workflow[start..].find("ASSETS\n").expect("its end");
    let listed: Vec<&str> = workflow[start..end].lines().map(str::trim).collect();
    assert_eq!(
        listed,
        [
            "install.ps1",
            "install.sh",
            "sha256sums.txt",
            "vilan-aarch64-apple-darwin.tar.gz",
            "vilan-aarch64-unknown-linux-musl.tar.gz",
            "vilan-playground-wasm.tar.gz",
            "vilan-vscode.vsix",
            "vilan-x86_64-apple-darwin.tar.gz",
            "vilan-x86_64-pc-windows-msvc.zip",
            "vilan-x86_64-unknown-linux-musl.tar.gz",
            "",
        ]
    );
}

/// `install-dev.sh` takes one option, `--no-gfx-addon`, and refuses another
/// by name before it builds anything.
#[test]
fn install_dev_refuses_an_unknown_option_naming_its_one() {
    let output = Command::new("sh")
        .arg(repository_root().join("scripts/install-dev.sh"))
        .arg("--no-such-option")
        .env("VILAN_INSTALL_DIR", "/var/empty/never-written")
        .output()
        .expect("run install-dev.sh");
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains(
            "install-dev: unknown option: --no-such-option (the one option is --no-gfx-addon)"
        ),
        "{said}"
    );
}
