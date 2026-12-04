//! `scripts/perf_gate.py`'s bookkeeping (M105 S3/S8, `proposal/performance-gates.md` §4 and Q9), run
//! against fixture files: the measurements themselves need a release compiler and minutes, and live in CI's
//! `perf` job and the seal; what can be pinned here is the arithmetic every verdict rests on — the ceiling
//! ratchet (adopt, lower past 2%, reset the bumps at a release) and E121's two-green rule (a row reports
//! red until it has been green at two consecutive seals, then it blocks).
//!
//! unix-only, like `release_scripts.rs`: the script is Linux-only (it reads `/proc` and
//! `perf_event_open`), and the bookkeeping is the same everywhere it can run.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod support;

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root =
            support::scratch_root().join(format!("vilan-perf-gate-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create the scratch directory");
        Scratch(root)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `python3 scripts/perf_gate.py --budgets <budgets> --work <scratch> <arguments>`.
/// Without bytecode: perf_gate.py imports its siblings, and a run would leave
/// an untracked `scripts/__pycache__/` in the checkout.
fn perf_gate(budgets: &Path, work: &Path, arguments: &[&str]) -> (bool, String) {
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(repository_root().join("scripts/perf_gate.py"))
        .arg("--budgets")
        .arg(budgets)
        .arg("--work")
        .arg(work)
        .args(arguments)
        .output()
        .expect("run scripts/perf_gate.py (python3 on PATH)");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

const HEADER: &str = "# fixture budgets\ntolerance = 0.01\n";

#[test]
fn the_ratchet_adopts_a_new_class_lowers_past_two_percent_and_resets_bumps_at_a_release() {
    let scratch = Scratch::new("ratchet");
    let budgets = scratch.path("budgets.toml");
    fs::write(
        &budgets,
        format!(
            "{HEADER}\n[[row]]\nsubject = \"example:math\"\ncounter = \"instructions:u\"\nclass = \"reference\"\n\
             ceiling = 1_000_000\nmeasured_at = \"old\"\n\n[[row]]\nsubject = \"example:watch\"\n\
             counter = \"instructions:u\"\nclass = \"reference\"\nceiling = 2_000_000\nmeasured_at = \"old\"\n\n\
             [[bump]]\nsubject = \"example:math\"\nclass = \"reference\"\nratio = 1.02\nreason = \"x\"\nitem = \"M1\"\n"
        ),
    )
    .expect("write the fixture budgets");
    let measured = scratch.path("measured.json");
    // math 3% under its ceiling (lowered), watch 1% under (kept), a third subject with no row (adopted),
    // and the growth package (never a row).
    fs::write(
        &measured,
        r#"{"vilan": "fixture", "counter": "instructions:u", "class": "reference", "results": {
            "example:math": {"instructions": 970000, "exit": 0},
            "example:watch": {"instructions": 1980000, "exit": 0},
            "genapp:46": {"instructions": 5000000, "exit": 0},
            "plain:160": {"instructions": 9, "exit": 0}}}"#,
    )
    .expect("write the fixture measurement");
    let (ok, report) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "ratchet",
            "--from",
            measured.to_str().expect("utf-8"),
            "--release",
            "--stamp",
            "seal",
        ],
    );
    assert!(ok, "the ratchet failed:\n{report}");
    let written = fs::read_to_string(&budgets).expect("read the ratcheted budgets");
    assert!(
        written.starts_with(HEADER.trim_end()),
        "the header comment survives:\n{written}"
    );
    assert!(
        written.contains("ceiling = 970_000"),
        "math is lowered:\n{written}"
    );
    assert!(
        written.contains("ceiling = 2_000_000"),
        "watch, 1% under, keeps its ceiling:\n{written}"
    );
    assert!(
        written.contains("subject = \"genapp:46\""),
        "a subject with no row is adopted:\n{written}"
    );
    assert!(
        !written.contains("plain:160"),
        "the growth package is never a row:\n{written}"
    );
    assert!(
        !written.contains("[[bump]]"),
        "a release resets the bumps:\n{written}"
    );
}

/// M114: the `ci` class's rows are adopted from the CI `perf` job's own JSON
/// at a tolerance of their own — the job's callgrind count moved by under
/// 0.01% across four runner CPUs, so Q7 holds the class to 0.5% — and a row's
/// tolerance is the one `gate` judges it by.
#[test]
fn the_ratchet_adopts_a_class_at_its_own_tolerance_and_the_gate_reads_it() {
    let scratch = Scratch::new("ratchet-tolerance");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let measured = scratch.path("measured.json");
    fs::write(
        &measured,
        r#"{"vilan": "fixture", "counter": "callgrind", "class": "ci", "results": {
            "example:math": {"instructions": 1000000, "exit": 0}}}"#,
    )
    .expect("write the fixture measurement");
    let (ok, report) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "ratchet",
            "--from",
            measured.to_str().expect("utf-8"),
            "--tolerance",
            "0.005",
        ],
    );
    assert!(ok, "the ratchet failed:\n{report}");
    let written = fs::read_to_string(&budgets).expect("read the ratcheted budgets");
    assert!(
        written.contains("class = \"ci\"") && written.contains("tolerance = 0.005"),
        "the ci row is adopted at its own tolerance:\n{written}"
    );
    // The judgement: 0.6% over the ceiling is red at the row's 0.5% and would
    // be green at the file's 1%.
    let script = format!(
        "import sys; sys.path.insert(0, {scripts:?}); import perf_gate; \
         data = perf_gate.load_budgets({budgets:?}); row = data['row'][0]; \
         print(perf_gate.effective_ceiling(data, row))",
        scripts = repository_root().join("scripts").display().to_string(),
        budgets = budgets.display().to_string(),
    );
    let output = Command::new("python3")
        .args(["-c", &script])
        .output()
        .expect("run python3");
    let ceiling: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("an integer ceiling");
    // 1,000,000 x 1.005, floored (the float product reads 1,004,999).
    assert!(
        (1_004_999..=1_005_000).contains(&ceiling),
        "the gate reads the row's own tolerance, not the file's: {ceiling}"
    );
}

#[test]
fn an_e121_row_reports_until_green_at_two_consecutive_seals_and_then_blocks() {
    let scratch = Scratch::new("e121");
    let budgets = scratch.path("budgets.toml");
    fs::write(
        &budgets,
        format!(
            "{HEADER}\n[[e121]]\nscenario = \"leaf keystroke\"\nmetric = \"diagnostics_cpu_ms\"\n\
             target_ms = 500\ngreen_seals = 0\nblocking = false\n"
        ),
    )
    .expect("write the fixture budgets");
    let harness = |median: u32| {
        let path = scratch.path(&format!("lsp-{median}.json"));
        fs::write(
            &path,
            format!(
                r#"{{"header": {{}}, "open": [], "edits": {{"leaf keystroke": [
                    {{"diagnostics_cpu_ms": {median}}}, {{"diagnostics_cpu_ms": {median}}}, {{"diagnostics_cpu_ms": {median}}}]}}}}"#
            ),
        )
        .expect("write a fixture harness row");
        path
    };
    let red = harness(900);
    let green = harness(400);
    let run = |json: &Path| {
        perf_gate(
            &budgets,
            &scratch.0,
            &[
                "e121",
                "--lsp-json",
                json.to_str().expect("utf-8"),
                "--advance",
            ],
        )
    };
    // Red while reporting: printed, never refused.
    let (ok, report) = run(&red);
    assert!(ok, "a reporting row refused:\n{report}");
    assert!(report.contains("red (reporting)"), "{report}");
    // One green seal is not enough to block; a red in between resets the count.
    let (ok, _) = run(&green);
    assert!(ok);
    let (ok, report) = run(&red);
    assert!(ok, "a row green at one seal blocked:\n{report}");
    let (ok, _) = run(&green);
    assert!(ok);
    assert!(
        fs::read_to_string(&budgets)
            .expect("read")
            .contains("blocking = false"),
        "green, red, green is one consecutive green, not two"
    );
    let (ok, report) = run(&green);
    assert!(ok, "{report}");
    let written = fs::read_to_string(&budgets).expect("read the advanced budgets");
    assert!(
        written.contains("blocking = true"),
        "two consecutive greens make it blocking:\n{written}"
    );
    // From then on a red refuses, and stays blocking.
    let (ok, report) = run(&red);
    assert!(
        !ok,
        "a blocking row went red and the verdict passed:\n{report}"
    );
    assert!(report.contains("RED (blocking)"), "{report}");
    assert!(
        fs::read_to_string(&budgets)
            .expect("read")
            .contains("blocking = true"),
        "a blocking row is never demoted by a red seal"
    );
}

// --- The seal across a breaking release: `--tip-kolt` (Order 46) ------------
//
// Linux-only, like the seal itself (it reads `/proc/loadavg` before anything
// else). The compilers are a fake `vilan` whose `check` fails in a directory
// holding `BROKEN`, and the instrument (`perf_count.measure`) is stubbed where
// a pin runs a whole seal, so what is pinned is the seal's own logic: which
// source each side checks, the refusal, and what the verdict says.

/// A fake `vilan`: `check` exits 1 (with an error line) in a directory that
/// holds `BROKEN`, and (N165) in one whose `src/uses-lucide` marker has no
/// `src/lucide/` beside it - the shape of a kolt archive that lacks its
/// gitignored generated icons (`cannot find 'lucide'`); 0 elsewhere.
#[cfg(target_os = "linux")]
fn fake_vilan(scratch: &Scratch) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = scratch.path("fake-vilan");
    fs::write(
        &path,
        "#!/bin/sh\nif [ -e BROKEN ]; then echo \"error: this source does not check\" >&2; exit 1; fi\n\
         if [ -e src/uses-lucide ] && [ ! -d src/lucide ]; then echo \"error: cannot find 'lucide'\" >&2; exit 1; fi\nexit 0\n",
    )
    .expect("write the fake compiler");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("make it executable");
    path
}

/// `git` with an identity of its own, so the fixture never reads or touches
/// the developer's configuration.
#[cfg(target_os = "linux")]
fn git(directory: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=vilan test",
            "-c",
            "user.email=test@vilan.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(directory)
        .output()
        .expect("git must be installed");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The base's kolt: a one-commit repository (the seal archives `--commit`),
/// broken when `broken`.
#[cfg(target_os = "linux")]
fn base_kolt(scratch: &Scratch, name: &str, broken: bool) -> PathBuf {
    let repository = scratch.path(name);
    fs::create_dir_all(&repository).expect("create the base repository");
    git(&repository, &["init", "--quiet", "."]);
    fs::write(
        repository.join("vilan.toml"),
        "[package]\nname = \"kolt\"\n",
    )
    .expect("write");
    if broken {
        fs::write(repository.join("BROKEN"), "").expect("write");
    }
    git(&repository, &["add", "-A"]);
    git(&repository, &["commit", "--quiet", "-m", "fixture"]);
    repository
}

/// The tip's prepared tree (no git in it), broken when `broken`.
#[cfg(target_os = "linux")]
fn tip_kolt(scratch: &Scratch, name: &str, broken: bool) -> PathBuf {
    let tree = scratch.path(name);
    fs::create_dir_all(&tree).expect("create the prepared tree");
    fs::write(tree.join("vilan.toml"), "[package]\nname = \"kolt\"\n").expect("write");
    if broken {
        fs::write(tree.join("BROKEN"), "").expect("write");
    }
    tree
}

#[cfg(target_os = "linux")]
#[test]
fn a_seal_with_a_tip_source_refuses_when_either_side_does_not_check_its_own() {
    let scratch = Scratch::new("tip-kolt-refusal");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let verdicts = scratch.path("verdicts");
    let seal = |base: &Path, tip: Option<&Path>| {
        let mut arguments = vec![
            "--scratch".to_string(),
            scratch.0.display().to_string(),
            "seal".to_string(),
            "--tip".to_string(),
            vilan.display().to_string(),
            "--base".to_string(),
            vilan.display().to_string(),
            "--kolt".to_string(),
            base.display().to_string(),
            "--base-std".to_string(),
            scratch.0.display().to_string(),
            "--verdict-dir".to_string(),
            verdicts.display().to_string(),
            "--sha".to_string(),
            "0123456789abcdef".to_string(),
        ];
        if let Some(tip) = tip {
            arguments.extend(["--tip-kolt".to_string(), tip.display().to_string()]);
        }
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        perf_gate(&budgets, &scratch.0, &arguments)
    };
    // The tip's migrated tree does not check under the tip: refused, by name,
    // before anything is measured, and no verdict is written.
    let clean_base = base_kolt(&scratch, "base-clean", false);
    let broken_tip = tip_kolt(&scratch, "tip-broken", true);
    let (ok, report) = seal(&clean_base, Some(&broken_tip));
    assert!(
        !ok,
        "a tip source that does not check was measured:\n{report}"
    );
    assert!(
        report.contains(
            "REFUSED  the tip's source (the prepared tree `tip-broken`) does not check under the tip \
             compiler (exit 1): error: this source does not check"
        ),
        "{report}"
    );
    assert!(report.contains("PERF VERDICT: REFUSED"), "{report}");
    assert!(
        !report.contains("the base's source"),
        "the base checked clean: {report}"
    );
    assert!(
        fs::read_dir(&verdicts).map_or(true, |mut entries| entries.next().is_none()),
        "a refused seal writes no verdict"
    );
    // The base's commit does not check under the base: refused the same way.
    let broken_base = base_kolt(&scratch, "base-broken", true);
    let clean_tip = tip_kolt(&scratch, "tip-clean", false);
    let (ok, report) = seal(&broken_base, Some(&clean_tip));
    assert!(!ok, "{report}");
    assert!(
        report.contains("REFUSED  the base's source (kolt@")
            && report.contains("does not check under the base compiler (exit 1)"),
        "{report}"
    );
    // `--tip-kolt` without the base's `--kolt` is refused at the command line.
    let (ok, report) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "seal",
            "--tip",
            vilan.to_str().expect("utf-8"),
            "--base",
            vilan.to_str().expect("utf-8"),
            "--tip-kolt",
            clean_tip.to_str().expect("utf-8"),
        ],
    );
    assert!(!ok, "{report}");
    assert!(report.contains("the base still needs --kolt"), "{report}");
}

/// A whole seal with a tip source, the instrument stubbed: each side's runs
/// happen in its OWN copy, and the verdict — and the report made from it —
/// says the two sides checked different sources and why; the LSP rows' note
/// rides along when the harness JSONs record different sources.
#[cfg(target_os = "linux")]
#[test]
fn a_seal_with_a_tip_source_measures_each_side_in_its_own_copy_and_says_so() {
    let scratch = Scratch::new("tip-kolt-note");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let base = base_kolt(&scratch, "base", false);
    let tip = tip_kolt(&scratch, "tip", false);
    fs::write(tip.join("MIGRATED"), "").expect("mark the tip's tree");
    let lsp = |name: &str, source: &str| {
        let path = scratch.path(name);
        fs::write(
            &path,
            format!(
                r#"{{"header": "", "source": {source}, "open": {{}}, "edits": {{"leaf keystroke": [{{"diagnostics_cpu_ms": 100}}]}}}}"#
            ),
        )
        .expect("write a harness JSON");
        path
    };
    let lsp_base = lsp(
        "lsp-base.json",
        r#"{"kind": "commit", "sha": "984a1dfb00"}"#,
    );
    let lsp_tip = lsp(
        "lsp-tip.json",
        &format!(r#"{{"kind": "prepared", "path": "{}"}}"#, tip.display()),
    );
    let verdicts = scratch.path("verdicts");
    let report_md = scratch.path("report.md");
    // The seal through `main()`, with `perf_count.measure` answering from the
    // copy it runs in: the tip's copy holds `MIGRATED`, so a tip run there
    // costs 2 and a base run 1 — a ratio of 2.0 proves each side ran where it
    // should. The load and the phase split are stubbed with it.
    let driver = format!(
        r#"
import os, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
def measure(argv, cwd=None, env=None, counter="auto", log=None):
    migrated = os.path.exists(os.path.join(cwd, "MIGRATED"))
    return {{"counter": "instructions:u", "instructions": 2 if migrated else 1,
             "peak_rss_kb": 100, "cpu_s": 1.0, "exit": 0}}
perf_count.measure = measure
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
perf_gate.phase_split = lambda vilan, directory: {{"analyze": 1.0}}
perf_gate.subject_dir = lambda subject, work: work
sys.argv = ["perf_gate.py", "--budgets", {budgets:?}, "--work", {work:?}, "--scratch", {work:?}, "seal",
            "--tip", {vilan:?}, "--base", {vilan:?}, "--kolt", {base:?}, "--tip-kolt", {tip:?},
            "--base-std", {work:?}, "--runs", "1", "--threshold", "5", "--verdict-dir", {verdicts:?},
            "--sha", "0123456789abcdef", "--lsp-json", {lsp_base:?}, {lsp_tip:?}]
perf_gate.main()
"#,
        scripts = repository_root().join("scripts").display().to_string(),
        budgets = budgets.display().to_string(),
        work = scratch.0.display().to_string(),
        vilan = vilan.display().to_string(),
        base = base.display().to_string(),
        tip = tip.display().to_string(),
        verdicts = verdicts.display().to_string(),
        lsp_base = lsp_base.display().to_string(),
        lsp_tip = lsp_tip.display().to_string(),
    );
    let output = Command::new("python3")
        .args(["-c", &driver])
        // The driver imports the scripts as modules; leave no `__pycache__`
        // in the tree.
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run the seal driver");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "the seal failed:\n{text}");
    assert!(
        text.contains("NOTE  the two sides checked DIFFERENT sources: the base kolt@"),
        "{text}"
    );
    assert!(
        text.contains("T3 kolt (base and tip on different sources)")
            && text.contains("instructions x2.000"),
        "each side measured in its own copy:\n{text}"
    );
    let verdict_path = verdicts.join("perf-0123456789abcdef.json");
    let verdict = fs::read_to_string(&verdict_path).expect("the verdict is written");
    assert!(verdict.contains("\"different_sources\": true"), "{verdict}");
    assert!(
        verdict.contains("a breaking release, whose base source does not check under the tip"),
        "{verdict}"
    );
    assert!(
        verdict.contains("the LSP harness replayed its edit script over DIFFERENT sources"),
        "{verdict}"
    );
    let (ok, written) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "report",
            "--verdict",
            verdict_path.to_str().expect("utf-8"),
            "--out",
            report_md.to_str().expect("utf-8"),
        ],
    );
    assert!(ok, "{written}");
    let report = fs::read_to_string(&report_md).expect("the report is written");
    // N146: the tree is NAMED, never located — the report is a tracked file,
    // and the v0.44.0 cut wrote the prepared tree's home path into it twice.
    assert!(
        report.contains("> **Note:** the two sides checked DIFFERENT sources: the base kolt@")
            && report.contains("the tip the prepared tree `tip`"),
        "{report}"
    );
    assert!(
        !report.contains(&scratch.0.display().to_string()),
        "the report carries a machine path:\n{report}"
    );
    assert!(
        report.contains(
            "> **Note:** the LSP harness replayed its edit script over DIFFERENT sources"
        ),
        "{report}"
    );
}

/// N146 (4): `seal --advance` counts the seal toward E121's two-green rule
/// WITHOUT writing the tree — the v0.44.0 seal rewrote `perf/budgets.toml`
/// after writing the verdict for the sha, so the tip a cut would tag had no
/// verdict. The count is kept beside the verdicts and recorded IN the verdict;
/// a second seal reads it back.
#[cfg(target_os = "linux")]
#[test]
fn a_seal_that_advances_e121_leaves_the_budgets_untouched_and_keeps_the_count_beside_the_verdicts()
{
    let scratch = Scratch::new("seal-advance");
    let budgets = scratch.path("budgets.toml");
    let fixture = format!(
        "{HEADER}\n[[e121]]\nscenario = \"leaf keystroke\"\nmetric = \"diagnostics_cpu_ms\"\n\
         target_ms = 500\ngreen_seals = 0\nblocking = false\n"
    );
    fs::write(&budgets, &fixture).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let base = base_kolt(&scratch, "base", false);
    let lsp = scratch.path("lsp.json");
    fs::write(
        &lsp,
        r#"{"header": "", "source": {"kind": "commit", "sha": "984a1dfb00"}, "open": {}, "edits": {"leaf keystroke": [{"diagnostics_cpu_ms": 100}]}}"#,
    )
    .expect("write a harness JSON");
    let verdicts = scratch.path("verdicts");
    let seal = |sha: &str| {
        let driver = format!(
            r#"
import os, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
perf_count.measure = lambda argv, cwd=None, env=None, counter="auto", log=None: {{
    "counter": "instructions:u", "instructions": 1, "peak_rss_kb": 100, "cpu_s": 1.0, "exit": 0}}
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
perf_gate.phase_split = lambda vilan, directory: {{"analyze": 1.0}}
perf_gate.subject_dir = lambda subject, work: work
sys.argv = ["perf_gate.py", "--budgets", {budgets:?}, "--work", {work:?}, "--scratch", {work:?}, "seal",
            "--tip", {vilan:?}, "--base", {vilan:?}, "--kolt", {base:?}, "--base-std", {work:?},
            "--runs", "1", "--threshold", "5", "--verdict-dir", {verdicts:?}, "--sha", {sha:?},
            "--lsp-json", {lsp:?}, {lsp:?}, "--advance"]
perf_gate.main()
"#,
            scripts = repository_root().join("scripts").display().to_string(),
            budgets = budgets.display().to_string(),
            work = scratch.0.display().to_string(),
            vilan = vilan.display().to_string(),
            base = base.display().to_string(),
            verdicts = verdicts.display().to_string(),
            lsp = lsp.display().to_string(),
        );
        let output = Command::new("python3")
            .args(["-c", &driver])
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run the seal driver");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "the seal failed:\n{text}");
        fs::read_to_string(verdicts.join(format!("perf-{sha}.json"))).expect("the verdict")
    };
    let first = seal("1111111111");
    assert_eq!(
        fs::read_to_string(&budgets).expect("read"),
        fixture,
        "the seal wrote the tree after its verdict"
    );
    assert!(
        first.contains("\"e121_after\"") && first.contains("\"green_seals\": 1"),
        "the verdict records the advanced count:\n{first}"
    );
    // The second seal reads the first's count from beside the verdicts: two
    // consecutive greens, so the row blocks — and the tree is still untouched.
    let second = seal("2222222222");
    assert!(
        second.contains("\"green_seals\": 2") && second.contains("\"blocking\": true"),
        "the second seal did not read the first's count:\n{second}"
    );
    assert_eq!(fs::read_to_string(&budgets).expect("read"), fixture);
}

/// N146 (3): at a release the ratchet ABSORBS an approved bump — the bumped
/// row's ceiling becomes its measured count, even inside the 2% band — and it
/// reads a seal's VERDICT, whose E121 count lands in the release commit.
/// Resetting the bumps alone left the bumped rows red at the next gate.
#[test]
fn the_release_ratchet_absorbs_a_bump_and_applies_the_verdicts_e121_count() {
    let scratch = Scratch::new("ratchet-absorb");
    let budgets = scratch.path("budgets.toml");
    fs::write(
        &budgets,
        format!(
            "{HEADER}\n[[row]]\nsubject = \"example:todo\"\ncounter = \"instructions:u\"\nclass = \"reference\"\n\
             ceiling = 1_000_000\nmeasured_at = \"old\"\n\n[[bump]]\nsubject = \"example:todo\"\n\
             class = \"reference\"\nratio = 1.03\nreason = \"x\"\nitem = \"M1\"\n\n[[e121]]\n\
             scenario = \"leaf keystroke\"\nmetric = \"diagnostics_cpu_ms\"\ntarget_ms = 500\n\
             green_seals = 0\nblocking = false\n"
        ),
    )
    .expect("write the fixture budgets");
    let verdict = scratch.path("perf-0123.json");
    fs::write(
        &verdict,
        r#"{"sha": "0123456789", "verdict": "green", "counter": "instructions:u", "class": "reference",
            "t2": {"results": {"example:todo": {"instructions": 1020000, "exit": 0}}},
            "e121_after": [{"scenario": "leaf keystroke", "metric": "diagnostics_cpu_ms", "target_ms": 500,
                            "green_seals": 1, "blocking": false}]}"#,
    )
    .expect("write the fixture verdict");
    let (ok, report) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "ratchet",
            "--from",
            verdict.to_str().expect("utf-8"),
            "--release",
        ],
    );
    assert!(ok, "the ratchet failed:\n{report}");
    let written = fs::read_to_string(&budgets).expect("read the ratcheted budgets");
    assert!(
        written.contains("ceiling = 1_020_000"),
        "the bumped row's ceiling absorbs its measured count:\n{written}"
    );
    assert!(!written.contains("[[bump]]"), "{written}");
    assert!(
        written.contains("green_seals = 1"),
        "the verdict's E121 count lands with the release:\n{written}"
    );
}

/// `scripts/lsp-latency.py --source`: the tip's harness replays its edit
/// script over a prepared tree, and every anchor is looked up BEFORE the
/// server starts — a missing anchor, or an edit anchor that occurs twice (the
/// edit would land on the first), refuses the run by name instead of editing
/// the wrong place.
#[cfg(target_os = "linux")]
#[test]
fn the_lsp_harness_refuses_a_source_its_edit_script_does_not_land_in() {
    let scratch = Scratch::new("lsp-source");
    let tree = scratch.path("migrated");
    fs::create_dir_all(tree.join("src")).expect("create the tree");
    let edit = "\tlet theme_modal = create_theme_modal();";
    fs::write(
        tree.join("src/views.vl"),
        format!("fun a() {{\n{edit}\n}}\nfun b() {{\n{edit}\n}}\n// get_prefs().theme.derive\n"),
    )
    .expect("write the views");
    let output = Command::new("python3")
        .arg(repository_root().join("scripts/lsp-latency.py"))
        .args(["--source", tree.to_str().expect("utf-8")])
        .args(["--scratch", scratch.path("work").to_str().expect("utf-8")])
        .args([
            "--lsp",
            "true",
            "--vilan",
            fake_vilan(&scratch).to_str().expect("utf-8"),
            "--scenario",
            "leaf keystroke",
            "--scenario",
            "css keystroke",
        ])
        .output()
        .expect("run scripts/lsp-latency.py");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains(&format!(
            "the edit script does not land in the prepared tree {}",
            tree.canonicalize().expect("the tree").display()
        )),
        "{text}"
    );
    assert!(
        text.contains("leaf keystroke: the edit anchor '\\tlet theme_modal = create_theme_modal();' occurs 2 times in src/views.vl - the edit would land on the first"),
        "{text}"
    );
    assert!(
        text.contains("css keystroke: cannot read src/styles.vl"),
        "{text}"
    );
    assert!(text.contains("Nothing was run."), "{text}");
}

/// Runs `scripts/lsp-latency.py` with `arguments` (no server is ever started
/// by these pins: every one stops at the harness's preflight).
#[cfg(target_os = "linux")]
fn lsp_harness(arguments: &[&str]) -> (bool, String) {
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(repository_root().join("scripts/lsp-latency.py"))
        .args(arguments)
        .output()
        .expect("run scripts/lsp-latency.py");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

/// N165: the harness's copy must CHECK CLEAN under the compiler it will drive
/// before the first edit, else the run refuses and prints the errors. A server
/// that analyzes a broken program stops early, so every row reads a fraction of
/// its true cost: Order 49's seal read x2..x7 on a base archive that lacked
/// kolt's gitignored `src/lucide`, and a human had to read the `errors` column
/// to see it.
#[cfg(target_os = "linux")]
#[test]
fn the_lsp_harness_refuses_a_copy_that_does_not_check_clean_under_the_compiler_it_drives() {
    let scratch = Scratch::new("lsp-unclean");
    let vilan = fake_vilan(&scratch);
    let broken = tip_kolt(&scratch, "broken", true);
    let work = scratch.path("work");
    let (ok, text) = lsp_harness(&[
        "--source",
        broken.to_str().expect("utf-8"),
        "--scratch",
        work.to_str().expect("utf-8"),
        "--lsp",
        "true",
        "--vilan",
        vilan.to_str().expect("utf-8"),
    ]);
    assert!(!ok, "a broken copy was measured:\n{text}");
    assert!(
        text.contains("does not check clean under") && text.contains("exits 1"),
        "{text}"
    );
    assert!(
        text.contains("error: this source does not check"),
        "the compiler's own errors are printed:\n{text}"
    );
    assert!(text.contains("Nothing was run."), "{text}");
    assert!(
        !text.contains("server pid"),
        "no server may start on a broken copy:\n{text}"
    );

    // Without a compiler beside the server and none named, the check cannot
    // run, and the harness says so rather than skipping it.
    let clean = tip_kolt(&scratch, "clean", false);
    let (ok, text) = lsp_harness(&[
        "--source",
        clean.to_str().expect("utf-8"),
        "--scratch",
        work.to_str().expect("utf-8"),
        "--lsp",
        "true",
    ]);
    assert!(!ok, "{text}");
    assert!(
        text.contains("cannot find the `vilan` compiler beside") && text.contains("pass --vilan"),
        "{text}"
    );
}

/// N165, the lucide shape itself: a kolt checkout whose `src/lucide/` is
/// gitignored. The archive of its commit lacks the directory; `prepare_copy`
/// carries it from the checkout (so the copy checks clean and the run goes on
/// to the edit script's anchors), and a checkout that has none - an archive
/// that lacks it - is refused by name, with the compiler's complaint.
#[cfg(target_os = "linux")]
#[test]
fn the_lsp_harness_carries_lucide_and_an_archive_that_lacks_it_goes_red() {
    let scratch = Scratch::new("lsp-lucide");
    let vilan = fake_vilan(&scratch);
    let repository = scratch.path("kolt");
    fs::create_dir_all(repository.join("src")).expect("create the repository");
    git(&repository, &["init", "--quiet", "."]);
    fs::write(
        repository.join("vilan.toml"),
        "[package]\nname = \"kolt\"\n",
    )
    .expect("write");
    fs::write(repository.join("src/uses-lucide"), "").expect("write the marker");
    fs::write(repository.join(".gitignore"), "src/lucide/\n").expect("write");
    git(&repository, &["add", "-A"]);
    git(&repository, &["commit", "--quiet", "-m", "fixture"]);
    let work = scratch.path("work");
    let arguments = |work: &Path| -> Vec<String> {
        [
            "--kolt",
            repository.to_str().expect("utf-8"),
            "--commit",
            "HEAD",
            "--scratch",
            work.to_str().expect("utf-8"),
            "--lsp",
            "true",
            "--vilan",
            vilan.to_str().expect("utf-8"),
            "--scenario",
            "css keystroke",
        ]
        .iter()
        .map(ToString::to_string)
        .collect()
    };
    let run = |work: &Path| {
        let arguments = arguments(work);
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        lsp_harness(&arguments)
    };

    // The checkout has no generated icons: the archive lacks them too, and the
    // copy is refused before anything is edited.
    let (ok, text) = run(&work);
    assert!(!ok, "{text}");
    assert!(
        text.contains("does not check clean under") && text.contains("cannot find 'lucide'"),
        "an archive without src/lucide must go red:\n{text}"
    );

    // The checkout carries them (gitignored, untracked): the copy does too,
    // checks clean, and the run reaches the edit script - which this fixture
    // does not satisfy, and which is where it stops.
    fs::create_dir_all(repository.join("src/lucide")).expect("create src/lucide");
    fs::write(repository.join("src/lucide/icon.vl"), "").expect("write an icon");
    let (ok, text) = run(&scratch.path("work-with-lucide"));
    assert!(!ok, "{text}");
    assert!(
        !text.contains("does not check clean"),
        "the copy carries src/lucide and checks clean:\n{text}"
    );
    assert!(text.contains("the edit script does not land"), "{text}");
}

/// N165: with no `--tip-kolt` the two sides share ONE copy, and that copy must
/// check clean under BOTH compilers before anything is measured. The old rule
/// noted a disagreement and measured anyway - so a base archive that lacked a
/// generated input (kolt's `src/lucide`) produced a broken program's ratios.
#[cfg(target_os = "linux")]
#[test]
fn a_seal_on_one_shared_source_refuses_when_either_compiler_rejects_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new("shared-source-refusal");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let rejecting = scratch.path("rejecting-vilan");
    fs::write(
        &rejecting,
        "#!/bin/sh\necho \"error: the tip rejects this source\" >&2\nexit 1\n",
    )
    .expect("write the rejecting compiler");
    fs::set_permissions(&rejecting, fs::Permissions::from_mode(0o755)).expect("executable");
    let verdicts = scratch.path("verdicts");
    let seal = |tip: &Path, base: &Path, kolt: &Path| {
        perf_gate(
            &budgets,
            &scratch.0,
            &[
                "--scratch",
                scratch.0.to_str().expect("utf-8"),
                "seal",
                "--tip",
                tip.to_str().expect("utf-8"),
                "--base",
                base.to_str().expect("utf-8"),
                "--kolt",
                kolt.to_str().expect("utf-8"),
                "--base-std",
                scratch.0.to_str().expect("utf-8"),
                "--verdict-dir",
                verdicts.to_str().expect("utf-8"),
                "--sha",
                "0123456789abcdef",
            ],
        )
    };
    // The shared source is broken: the base is refused, by name, nothing measured.
    let broken = base_kolt(&scratch, "shared-broken", true);
    let (ok, report) = seal(&vilan, &vilan, &broken);
    assert!(!ok, "a broken shared source was measured:\n{report}");
    assert!(
        report.contains("REFUSED  the base's source (kolt@")
            && report.contains("does not check under the base compiler (exit 1)")
            && report.contains("error: this source does not check"),
        "{report}"
    );
    assert!(report.contains("PERF VERDICT: REFUSED"), "{report}");
    // The source is clean for the base and rejected by the TIP's compiler.
    let clean = base_kolt(&scratch, "shared-clean", false);
    let (ok, report) = seal(&rejecting, &vilan, &clean);
    assert!(!ok, "{report}");
    assert!(
        report.contains("REFUSED  the tip's source (kolt@")
            && report.contains("does not check under the tip compiler (exit 1)")
            && !report.contains("the base's source"),
        "{report}"
    );
    assert!(
        fs::read_dir(&verdicts).map_or(true, |mut entries| entries.next().is_none()),
        "a refused seal writes no verdict"
    );
}

/// The seal's T3 kolt row takes peak RSS the way `scripts/rss-probe.py` does:
/// one FRESH process per run, the MEDIAN of the runs. `perf_count.measure` is
/// stubbed with a base whose first run reads 500 MB (a stray load) and four at
/// 100 MB: the max is the tip's ruin (x5.0), the median is the truth (x1.0).
#[cfg(target_os = "linux")]
#[test]
fn the_seals_kolt_row_reports_the_median_of_fresh_runs_peak_rss() {
    let scratch = Scratch::new("t3-rss");
    let vilan = fake_vilan(&scratch);
    let kolt = tip_kolt(&scratch, "kolt", false);
    let driver = format!(
        r#"
import argparse, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
calls = {{"base": 0, "tip": 0}}
def measure(argv, cwd=None, env=None, counter="auto", log=None):
    side = "base" if argv[0] == {base:?} else "tip"
    calls[side] += 1
    # call 1 is each side's warm-up; the base's first MEASURED run is the outlier
    rss = 500000 if (side == "base" and calls[side] == 2) else 100000
    return {{"counter": "instructions:u", "instructions": 1000, "peak_rss_kb": rss, "cpu_s": 1.0, "exit": 0}}
perf_count.measure = measure
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
options = argparse.Namespace(base={base:?}, tip={tip:?}, base_std=None, tip_std=None, runs=5, threshold=1.10, rss_threshold=1.05,
                             max_load=2.0)
sources = {{"base": {{"copy": {kolt:?}, "label": "kolt@x"}}, "tip": {{"copy": {kolt:?}, "label": "kolt@x"}},
           "kolt": "x", "different": False}}
t3 = perf_gate.t3_compare(options, sources)
print("RATIO", round(t3["ratio"]["peak_rss_kb"], 3), "RED", t3["red"])
print("BASE_RUNS", t3["base"]["peak_rss_runs_kb"], "BASE", t3["base"]["peak_rss_kb"])
"#,
        scripts = repository_root().join("scripts").display().to_string(),
        base = vilan.display().to_string(),
        // a second path so `measure` can tell the sides apart
        tip = scratch.path("tip-vilan").display().to_string(),
        kolt = kolt.display().to_string(),
    );
    let output = Command::new("python3")
        .args(["-c", &driver])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run the T3 driver");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(text.contains("RATIO 1.0 RED []"), "{text}");
    assert!(
        text.contains("BASE_RUNS [100000, 100000, 100000, 100000, 500000] BASE 100000"),
        "the runs are listed and the figure is their median:\n{text}"
    );
}

/// N165: `scripts/rss-probe.py` (moved here from the Order 49 sweep) reads each
/// run's OWN peak. The fake compiler allocates 150 MB on its first run and 30 MB
/// on the others: the first form of the probe read `RUSAGE_CHILDREN`, the max
/// over every child ever reaped, so every run after the first read 150 MB and
/// "median" was the MAX (the +28% RSS that was never there, incr-49's bisect).
#[cfg(target_os = "linux")]
#[test]
fn the_rss_probe_reads_each_fresh_runs_own_peak_not_the_max_over_children() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new("rss-probe");
    let fake = scratch.path("fake-vilan");
    fs::write(
        &fake,
        "#!/usr/bin/env python3\n\
         import os\n\
         n = int(open('count').read()) if os.path.exists('count') else 0\n\
         open('count', 'w').write(str(n + 1))\n\
         block = bytearray((150 if n == 0 else 30) * 1024 * 1024)\n\
         for i in range(0, len(block), 4096):\n    block[i] = 1\n",
    )
    .expect("write the fake compiler");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("executable");
    let directory = scratch.path("package");
    fs::create_dir_all(&directory).expect("create the package");
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(repository_root().join("scripts/rss-probe.py"))
        .arg(&fake)
        .arg(&directory)
        .arg("3")
        .output()
        .expect("run scripts/rss-probe.py");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let runs: Vec<u64> = text
        .split("runs:")
        .nth(1)
        .and_then(|rest| rest.split('|').next())
        .expect("a runs list")
        .split_whitespace()
        .map(|run| run.trim_end_matches("KB").parse().expect("a number of KB"))
        .collect();
    assert_eq!(runs.len(), 3, "{text}");
    assert!(
        runs[0] < 100 * 1024 && runs[1] < 100 * 1024,
        "the two 30 MB runs read their own peaks, not the first run's 150 MB: {text}"
    );
    assert!(
        runs[2] > 140 * 1024,
        "the 150 MB run still reads as 150 MB: {text}"
    );
    let median: u64 = text
        .split("median peakRSS=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("a median")
        .parse()
        .expect("KB");
    assert_eq!(median, runs[1], "the median is the middle run: {text}");
}

/// E358: every edit sample keeps the phase lines of its own stderr window —
/// one `lsp-context` line per analysis the server ran and the `hot-set` line —
/// and counts its analyses from them, and a sample over 1.5x its row's median
/// instructions, or with more analyses than its median, is listed under the
/// table WITH those lines. A `parse repair` sample read 50.2 G against a 17.4 G
/// median on the N186 exhibit, and nothing recorded said what ran.
#[cfg(target_os = "linux")]
#[test]
fn e358_the_lsp_harness_names_an_outliers_analyses() {
    let probe = r#"
import contextlib, importlib.util, io, sys
spec = importlib.util.spec_from_file_location("latency", sys.argv[1])
latency = importlib.util.module_from_spec(spec)
spec.loader.exec_module(latency)
window = [
    "[vilan phase] hot-set 1/40 interface-moved 0 global-moved 0 unknown-interfaces 0 hot-world 1",
    "[vilan phase] lsp-context 1ms lsp-analyze 300ms lsp-index 2ms lsp-landed 3ms lsp-legs 0ms legs 1",
    "[vilan] something else",
    "[vilan phase] lsp-context 1ms lsp-analyze 290ms lsp-index 2ms lsp-landed 3ms lsp-legs 0ms legs 1",
]
record = latency.phase_record(window)
print("analyses:", record["analyses"], "kept:", len(record["phase"]))
def sample(instructions, analyses, tag):
    return {"instructions": instructions, "analyses": analyses, "phase": [f"[vilan phase] lsp-context {tag}"]}
rows = {
    "parse repair": [sample(17.0e9, 1, "a"), sample(17.4e9, 1, "b"), sample(50.2e9, 2, "c"), sample(18.0e9, 1, "d")],
    "leaf keystroke": [sample(1.0e9, 1, "e"), sample(1.1e9, 2, "f"), sample(1.0e9, 1, "g")],
    "steady": [sample(2.0e9, 1, "h"), sample(2.1e9, 1, "i"), sample(2.9e9, 1, "j")],
}
print("found:", [(name, run) for name, run, _ in latency.outliers(rows)])
printed = io.StringIO()
with contextlib.redirect_stdout(printed):
    latency.print_outliers(rows)
print(printed.getvalue())
"#;
    let output = Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(probe)
        .arg(repository_root().join("scripts/lsp-latency.py"))
        .output()
        .expect("run the outlier probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(text.contains("analyses: 2 kept: 3"), "{text}");
    // The heavy sample and the one with an extra analysis; a sample 1.38x its
    // median with the median's analyses is not one.
    assert!(
        text.contains("found: [('parse repair', 3), ('leaf keystroke', 2)]"),
        "{text}"
    );
    assert!(
        text.contains(
            "- parse repair, run 3: 50.20 G, 2 analyses\n    [vilan phase] lsp-context c"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "- leaf keystroke, run 2: 1.10 G, 2 analyses\n    [vilan phase] lsp-context f"
        ),
        "{text}"
    );
}

/// N150: a hover or completion anchor is resolved in the EDITED buffer —
/// `measure_edit` asks the keystroke-path requests before the edit is undone —
/// so the preflight checks it against the text AFTER the scenario's edit too.
/// The committed `shared.vl keystroke` row anchored its completion on
/// `\t\tself.uuid.hash()` while its edit inserted a space inside the `\t\t`:
/// the preflight passed against the unedited tree and every run stopped
/// mid-scenario with "the completion anchor … is not in src/shared.vl".
#[cfg(target_os = "linux")]
#[test]
fn the_lsp_harness_checks_the_keystroke_anchors_against_the_edited_text() {
    let scratch = Scratch::new("lsp-edited-anchors");
    let tree = scratch.path("tree");
    fs::create_dir_all(tree.join("src")).expect("create the tree");
    fs::write(
        tree.join("src/shared.vl"),
        "impl Hashable for UserId {\n\tfun hash(self): i64 {\n\t\tself.uuid.hash()\n\t}\n}\n",
    )
    .expect("write shared.vl");
    // The harness is imported, not run: its preflight and its anchor lookup are
    // the two functions under test, and no server is needed to ask them.
    let probe = r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("latency", sys.argv[1])
latency = importlib.util.module_from_spec(spec)
spec.loader.exec_module(latency)
root = pathlib.Path(sys.argv[2])
shared = next(s for s in latency.SCENARIOS if s["name"] == "shared.vl keystroke")
print("committed problems:", len(latency.anchor_problems(root, [shared])))
text = (root / shared["file"]).read_text()
needle, delta = shared["edit"]
at = text.find(needle) + delta
edited = text[:at] + shared["text"] + text[at:]
for kind in ("hover", "completion"):
    try:
        latency.anchor_offset(edited, shared[kind], shared, kind)
        print(kind, "resolves after the edit")
    except SystemExit as refusal:
        print(kind, "REFUSED after the edit:", refusal)
spanning = dict(shared, completion=("\t\tself.uuid.hash()", len("\t\tself.")))
print("spanning:", "\n".join(latency.anchor_problems(root, [spanning])))
"#;
    let output = Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(probe)
        .arg(repository_root().join("scripts/lsp-latency.py"))
        .arg(&tree)
        .output()
        .expect("run the anchor probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("committed problems: 0"),
        "the committed row lands: {text}"
    );
    assert!(text.contains("hover resolves after the edit"), "{text}");
    assert!(
        text.contains("completion resolves after the edit"),
        "the committed completion anchor survives its own edit: {text}"
    );
    assert!(
        text.contains(
            "the completion anchor '\\t\\tself.uuid.hash()' is not in src/shared.vl after the scenario's edit"
        ),
        "an anchor the edit destroys is refused before anything runs: {text}"
    );
}

/// N148: `measure --subject` measures any subject `subject_dir` builds, not
/// only the budgets' — the filter used to drop every subject no row named, so
/// `--subject plain:640` (M113's size) or a typo measured nothing and exited
/// 0 — and it refuses an unparseable subject by name before running anything.
#[test]
fn measure_takes_any_buildable_subject_and_refuses_an_unparseable_one_by_name() {
    let scratch = Scratch::new("measure-subjects");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let (ok, report) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "measure",
            "--vilan",
            vilan.to_str().expect("utf-8"),
            "--subject",
            "plain:many",
            "--subject",
            "exmaple:canvas",
        ],
    );
    assert!(
        !ok,
        "an unparseable subject measured nothing and passed:\n{report}"
    );
    assert!(
        report.contains("--subject 'plain:many': plain's argument is a module count"),
        "{report}"
    );
    assert!(
        report.contains("--subject 'exmaple:canvas': unknown subject kind 'exmaple'"),
        "{report}"
    );
    // The selection itself, asked without a counter: a size no budget row
    // names is measured, in the order the flags gave, once.
    let probe = r#"
import importlib.util, sys
spec = importlib.util.spec_from_file_location("perf_gate", sys.argv[1])
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
data = gate.load_budgets(sys.argv[2])
print("selected:", " ".join(gate.selected_subjects(data, ["plain:640", "example:canvas", "plain:640"])))
"#;
    let output = Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(probe)
        .arg(repository_root().join("scripts/perf_gate.py"))
        .arg(&budgets)
        .output()
        .expect("run the selection probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("selected: plain:640 example:canvas\n"),
        "{text}"
    );
}

/// M112: `calibrate --kolt-tree` compares the generated app's phase split with
/// a PREPARED kolt tree, running no git in it — what a lane that may read kolt
/// only through a scratch copy can calibrate against. The fake compiler prints
/// the same `VILAN_PHASE_TIMING` line in both packages, so the split agrees.
#[cfg(target_os = "linux")]
#[test]
fn calibrate_takes_a_prepared_kolt_tree_and_runs_no_git_in_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new("calibrate-tree");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = scratch.path("fake-vilan");
    fs::write(
        &vilan,
        "#!/bin/sh\necho '[vilan phase] base 30.0ms/30.0cpu checks 50.0ms/50.0cpu emission-walk 20.0ms/20.0cpu' >&2\nexit 0\n",
    )
    .expect("write the fake compiler");
    fs::set_permissions(&vilan, fs::Permissions::from_mode(0o755)).expect("make it executable");
    // A tree that is not a repository: an archive of it would fail.
    let tree = tip_kolt(&scratch, "kolt-tree", false);
    let (ok, report) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "--scratch",
            scratch.0.to_str().expect("utf-8"),
            "calibrate",
            "--vilan",
            vilan.to_str().expect("utf-8"),
            "--kolt-tree",
            tree.to_str().expect("utf-8"),
        ],
    );
    assert!(ok, "calibrate against a prepared tree failed:\n{report}");
    assert!(
        report.contains("kolt@tree") && report.contains("calibrated"),
        "the split names the prepared tree and agrees:\n{report}"
    );
}

/// N166: the seal judges the T3 kolt row's peak RSS at ITS OWN threshold
/// (`--rss-threshold`, `VILAN_PERF_RSS_THRESHOLD`, default 1.05) - RSS is
/// deterministic where CPU is not, so it carries the tighter gate - while the
/// CPU and instruction rows stay on `--threshold`. A tip 7% over the base in
/// RSS (CPU and instructions equal, `--threshold 5` as everywhere here) is red
/// by default, names both thresholds in its output, and is green again once
/// the RSS threshold is loosened by environment or flag; 4% is green.
#[cfg(target_os = "linux")]
#[test]
fn a_seal_judges_peak_rss_at_its_own_threshold_and_names_both() {
    let scratch = Scratch::new("seal-rss");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let base = base_kolt(&scratch, "base", false);
    let tip = tip_kolt(&scratch, "tip", false);
    fs::write(tip.join("MIGRATED"), "").expect("mark the tip's tree");
    let verdicts = scratch.path("verdicts");
    let seal = |tip_rss: u64, extra: &[&str], env: Option<&str>| {
        let driver = format!(
            r#"
import os, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
def measure(argv, cwd=None, env=None, counter="auto", log=None):
    migrated = os.path.exists(os.path.join(cwd, "MIGRATED"))
    return {{"counter": "instructions:u", "instructions": 1,
             "peak_rss_kb": {tip_rss} if migrated else 100, "cpu_s": 1.0, "exit": 0}}
perf_count.measure = measure
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
perf_gate.phase_split = lambda vilan, directory: {{"analyze": 1.0}}
perf_gate.subject_dir = lambda subject, work: work
sys.argv = ["perf_gate.py", "--budgets", {budgets:?}, "--work", {work:?}, "--scratch", {work:?}, "seal",
            "--tip", {vilan:?}, "--base", {vilan:?}, "--kolt", {base:?}, "--tip-kolt", {tip:?},
            "--base-std", {work:?}, "--runs", "1", "--threshold", "5", "--verdict-dir", {verdicts:?},
            "--sha", "0123456789abcdef"] + {extra:?}
perf_gate.main()
"#,
            scripts = repository_root().join("scripts").display().to_string(),
            budgets = budgets.display().to_string(),
            work = scratch.0.display().to_string(),
            vilan = vilan.display().to_string(),
            base = base.display().to_string(),
            tip = tip.display().to_string(),
            verdicts = verdicts.display().to_string(),
            extra = extra,
        );
        let mut command = Command::new("python3");
        command
            .args(["-c", &driver])
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env_remove("VILAN_PERF_RSS_THRESHOLD");
        if let Some(value) = env {
            command.env("VILAN_PERF_RSS_THRESHOLD", value);
        }
        let output = command.output().expect("run the seal driver");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    };
    let (ok, text) = seal(107, &[], None);
    assert!(
        !ok && text.contains("kolt check peak RSS x1.070 > 1.05 (the RSS threshold)"),
        "a 7% RSS rise passed the seal's default RSS threshold:\n{text}"
    );
    assert!(
        text.contains("thresholds: CPU and instructions 5.00, peak RSS 1.05"),
        "the seal names both thresholds:\n{text}"
    );
    let verdict = fs::read_to_string(verdicts.join("perf-0123456789abcdef.json")).expect("verdict");
    assert!(
        verdict.contains("\"rss_threshold\": 1.05") && verdict.contains("\"verdict\": \"red\""),
        "{verdict}"
    );
    let (ok, text) = seal(104, &[], None);
    assert!(ok, "a 4% RSS rise is inside 1.05:\n{text}");
    let (ok, text) = seal(107, &[], Some("1.10"));
    assert!(
        ok && text.contains("peak RSS 1.10"),
        "the environment variable sets the RSS threshold:\n{text}"
    );
    let (ok, text) = seal(107, &["--rss-threshold", "1.08"], Some("1.01"));
    assert!(ok, "the flag beats the environment:\n{text}");
    // The CPU threshold is untouched by it: a 7% CPU rise stays inside 1.10.
}

// --- N174: a scenario whose anchors are missing is SKIPPED, not the run refused ---

/// A fake `vilan-lsp` for the harness: framed JSON-RPC over stdio, every request answered `null`,
/// an empty `publishDiagnostics` for each `didOpen` / `didChange`.
#[cfg(target_os = "linux")]
fn fake_lsp(scratch: &Scratch) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = scratch.path("fake-vilan-lsp");
    fs::write(
        &path,
        r#"#!/usr/bin/env python3
import json, sys
if "--version" in sys.argv:
    print("vilan-lsp fake")
    sys.exit(0)
def send(message):
    body = json.dumps(message).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()
stream = sys.stdin.buffer
while True:
    length = None
    while True:
        line = stream.readline()
        if not line:
            sys.exit(0)
        line = line.strip()
        if not line:
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1])
    message = json.loads(stream.read(length))
    method = message.get("method")
    if method == "exit":
        sys.exit(0)
    if "id" in message:
        send({"jsonrpc": "2.0", "id": message["id"], "result": None})
    if method in ("textDocument/didOpen", "textDocument/didChange"):
        document = message["params"]["textDocument"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": document["uri"], "diagnostics": []}})
"#,
    )
    .expect("write the fake server");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("make it executable");
    path
}

/// N174: Order 51's seal measured NO LSP rows because two scenarios' anchors had left kolt and the
/// harness refused the whole run. A scenario whose anchors are missing is now skipped by name (the
/// reason on stderr, `skipped` in the JSON, the `repair` row named too) and the others run.
#[cfg(target_os = "linux")]
#[test]
fn the_lsp_harness_skips_a_scenario_whose_anchors_are_missing_and_runs_the_rest() {
    let scratch = Scratch::new("lsp-skip");
    let tree = scratch.path("tree");
    fs::create_dir_all(tree.join("src")).expect("create the tree");
    fs::write(
        tree.join("src/views.vl"),
        "fun a() {\n\tlet theme_modal = create_theme_modal();\n\tget_prefs().theme.derive(1);\n}\n",
    )
    .expect("write the views");
    // channel.vl holds none of the parse-break anchors; styles.vl does not exist.
    fs::write(tree.join("src/channel.vl"), "fun b() {}\n").expect("write channel.vl");
    let json = scratch.path("out.json");
    let (ok, text) = lsp_harness(&[
        "--source",
        tree.to_str().expect("utf-8"),
        "--scratch",
        scratch.path("work").to_str().expect("utf-8"),
        "--lsp",
        fake_lsp(&scratch).to_str().expect("utf-8"),
        "--vilan",
        fake_vilan(&scratch).to_str().expect("utf-8"),
        "--runs",
        "1",
        "--scenario",
        "leaf keystroke",
        "--scenario",
        "css keystroke",
        "--scenario",
        "parse break",
        "--json",
        json.to_str().expect("utf-8"),
    ]);
    assert!(ok, "a run with one landing scenario refused:\n{text}");
    assert!(
        text.contains("SKIPPED css keystroke: css keystroke: cannot read src/styles.vl")
            && text.contains("SKIPPED parse break: parse break: the edit anchor")
            && text.contains("SKIPPED parse repair:"),
        "each skipped scenario is named with its reason:\n{text}"
    );
    assert!(
        text.contains("SKIPPED (anchors missing in this source; not measured): css keystroke, parse break, parse repair"),
        "{text}"
    );
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&json).expect("the JSON is written"))
            .expect("the JSON parses");
    assert_eq!(
        written["skipped"],
        serde_json::json!(["css keystroke", "parse break", "parse repair"])
    );
    let edits = written["edits"].as_object().expect("the edits");
    assert!(
        edits.contains_key("leaf keystroke"),
        "the landing scenario ran: {written}"
    );
    assert!(
        !edits.contains_key("css keystroke") && !edits.contains_key("parse break"),
        "a skipped scenario has no row: {written}"
    );
}

/// N174: the seal reads the skipped list. A skipped MANDATE row (`mandate = true`: leaf, css, parse
/// break) is RED - on the tip's harness run through `e121`, on the base's through the seal - an
/// informational one a note, and the report prints the skipped rows and a row's series break.
#[cfg(target_os = "linux")]
#[test]
fn a_seal_is_red_on_a_skipped_mandate_row_and_notes_an_informational_one() {
    let scratch = Scratch::new("lsp-skip-seal");
    let budgets = scratch.path("budgets.toml");
    fs::write(
        &budgets,
        format!(
            "{HEADER}\n[[e121]]\nscenario = \"leaf keystroke\"\nmetric = \"diagnostics_cpu_ms\"\ntarget_ms = 500\n\
             green_seals = 0\nblocking = false\nmandate = true\n\
             \n[[e121]]\nscenario = \"parse break\"\nmetric = \"diagnostics_cpu_ms\"\ntarget_ms = 500\n\
             green_seals = 0\nblocking = false\nmandate = true\nseries = \"re-anchored\"\n\
             \n[[e121]]\nscenario = \"model.vl keystroke\"\nmetric = \"diagnostics_cpu_ms\"\ntarget_ms = 500\n\
             green_seals = 0\nblocking = false\n"
        ),
    )
    .expect("write the fixture budgets");
    let harness = |name: &str, skipped: &[&str]| {
        let path = scratch.path(name);
        let names = skipped
            .iter()
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let reasons = skipped
            .iter()
            .map(|n| format!("\"{n}\": [\"{n}: the edit anchor 'x' is not in src/y.vl\"]"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = ["leaf keystroke", "parse break", "model.vl keystroke"]
            .iter()
            .filter(|n| !skipped.contains(n))
            .map(|n| format!("\"{n}\": [{{\"diagnostics_cpu_ms\": 100}}]"))
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            &path,
            format!(
                r#"{{"header": "", "source": {{"kind": "commit", "sha": "aaaa"}}, "open": {{}}, "edits": {{{rows}}}, "skipped": [{names}], "skipped_reasons": {{{reasons}}}}}"#
            ),
        )
        .expect("write a harness JSON");
        path
    };
    // The tip's harness run skipped a mandate row: RED through `e121`.
    let tip_mandate = harness("tip-mandate.json", &["parse break"]);
    let (ok, text) = perf_gate(
        &budgets,
        &scratch.0,
        &["e121", "--lsp-json", tip_mandate.to_str().expect("utf-8")],
    );
    assert!(
        !ok && text.contains(
            "E121 parse break: SKIPPED by the harness, a mandate row that was not measured"
        ),
        "a skipped mandate row passed:\n{text}"
    );
    // An informational row skipped: the verdict stays green and the row reads `skipped`.
    let tip_note = harness("tip-note.json", &["model.vl keystroke"]);
    let (ok, text) = perf_gate(
        &budgets,
        &scratch.0,
        &["e121", "--lsp-json", tip_note.to_str().expect("utf-8")],
    );
    assert!(ok, "a skipped informational row went red:\n{text}");
    assert!(text.contains("skipped"), "{text}");
    // The seal: the BASE's run skipped a mandate row (nothing to compare the tip's against) is red;
    // the tip's informational skip is a note beside the rows; the report carries both and the series.
    let vilan = fake_vilan(&scratch);
    let base = base_kolt(&scratch, "base", false);
    let lsp_base = harness("lsp-base.json", &["parse break"]);
    let lsp_tip = harness("lsp-tip.json", &["model.vl keystroke"]);
    let verdicts = scratch.path("verdicts");
    let driver = format!(
        r#"
import os, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
def measure(argv, cwd=None, env=None, counter="auto", log=None):
    return {{"counter": "instructions:u", "instructions": 1,
             "peak_rss_kb": 100, "cpu_s": 1.0, "exit": 0}}
perf_count.measure = measure
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
perf_gate.phase_split = lambda vilan, directory: {{"analyze": 1.0}}
perf_gate.subject_dir = lambda subject, work: work
sys.argv = ["perf_gate.py", "--budgets", {budgets:?}, "--work", {work:?}, "--scratch", {work:?}, "seal",
            "--tip", {vilan:?}, "--base", {vilan:?}, "--kolt", {base:?},
            "--base-std", {work:?}, "--runs", "1", "--threshold", "5", "--verdict-dir", {verdicts:?},
            "--sha", "0123456789abcdef", "--lsp-json", {lsp_base:?}, {lsp_tip:?}]
sys.exit(perf_gate.main())
"#,
        scripts = repository_root().join("scripts").display().to_string(),
        budgets = budgets.display().to_string(),
        work = scratch.0.display().to_string(),
        vilan = vilan.display().to_string(),
        base = base.display().to_string(),
        verdicts = verdicts.display().to_string(),
        lsp_base = lsp_base.display().to_string(),
        lsp_tip = lsp_tip.display().to_string(),
    );
    let output = Command::new("python3")
        .args(["-c", &driver])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run the seal driver");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(
        !output.status.success(),
        "a base-skipped mandate row passed the seal:\n{text}"
    );
    assert!(
        text.contains("LSP SKIPPED (base) parse break: mandate row - RED")
            && text.contains("LSP SKIPPED (tip) model.vl keystroke: informational row - a note")
            && text.contains("LSP rows measured (2): leaf keystroke, parse break"),
        "the skipped list prints beside the rows:\n{text}"
    );
    assert!(
        text.contains("PERF VERDICT: RED")
            && text.contains("LSP parse break: SKIPPED on the base side, a mandate row"),
        "{text}"
    );
    let verdict_path = verdicts.join("perf-0123456789abcdef.json");
    let report_md = scratch.path("report.md");
    let (ok, written) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "report",
            "--verdict",
            verdict_path.to_str().expect("utf-8"),
            "--out",
            report_md.to_str().expect("utf-8"),
        ],
    );
    assert!(ok, "{written}");
    let report = fs::read_to_string(&report_md).expect("the report is written");
    assert!(
        report.contains("> **Skipped (tip):** `model.vl keystroke`")
            && report.contains("> **Skipped (base):** `parse break`"),
        "{report}"
    );
    assert!(
        report.contains("> **Series break, parse break:** re-anchored"),
        "{report}"
    );
    assert!(
        report.contains("Rows measured (2): leaf keystroke, parse break."),
        "{report}"
    );
}

/// N186 (6) + (5): an LSP row is JUDGED on its median instructions edit-to-idle, with the CPU to
/// diagnostics reported beside (CPU held a +-7 % floor base-vs-base at the Order 55 seal, instructions
/// 0.3 %); a row without an instruction count falls back to CPU and says so. A RED verdict does not
/// advance E121's state (pass 1 of the Order 55 seal moved `shared.vl keystroke` 6 -> 7 on a red verdict).
/// `e121-reset` starts a new series: the rows' counts go to 0, non-blocking, the old state kept beside.
#[cfg(target_os = "linux")]
#[test]
fn an_lsp_row_is_judged_on_instructions_and_only_a_green_seal_advances_e121() {
    let scratch = Scratch::new("lsp-instructions");
    let budgets = scratch.path("budgets.toml");
    let fixture = format!(
        "{HEADER}\n[[e121]]\nscenario = \"leaf keystroke\"\nmetric = \"diagnostics_cpu_ms\"\n\
         target_ms = 500\ngreen_seals = 0\nblocking = false\n\
         \n[[e121]]\nscenario = \"css keystroke\"\nmetric = \"diagnostics_cpu_ms\"\n\
         target_ms = 500\ngreen_seals = 4\nblocking = true\n"
    );
    fs::write(&budgets, &fixture).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let base = base_kolt(&scratch, "base", false);
    // (cpu ms, instructions) per sample; `None` = the counter refused.
    let harness = |name: &str, leaf: &[(u32, Option<u64>)]| {
        let path = scratch.path(name);
        let samples = leaf
            .iter()
            .map(|(cpu, count)| {
                let count = count.map_or("null".to_string(), |c| c.to_string());
                format!("{{\"diagnostics_cpu_ms\": {cpu}, \"instructions\": {count}}}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            &path,
            format!(
                r#"{{"header": "", "source": {{"kind": "commit", "sha": "aaaa"}}, "open": {{}}, "edits": {{"leaf keystroke": [{samples}], "css keystroke": [{{"diagnostics_cpu_ms": 100, "instructions": 1000}}]}}}}"#
            ),
        )
        .expect("write a harness JSON");
        path
    };
    let verdicts = scratch.path("verdicts");
    let seal = |sha: &str, lsp_base: &Path, lsp_tip: &Path| {
        let driver = format!(
            r#"
import os, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
perf_count.measure = lambda argv, cwd=None, env=None, counter="auto", log=None: {{
    "counter": "instructions:u", "instructions": 1, "peak_rss_kb": 100, "cpu_s": 1.0, "exit": 0}}
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
perf_gate.phase_split = lambda vilan, directory: {{"analyze": 1.0}}
perf_gate.subject_dir = lambda subject, work: work
sys.argv = ["perf_gate.py", "--budgets", {budgets:?}, "--work", {work:?}, "--scratch", {work:?}, "seal",
            "--tip", {vilan:?}, "--base", {vilan:?}, "--kolt", {base:?}, "--base-std", {work:?},
            "--runs", "1", "--verdict-dir", {verdicts:?}, "--sha", {sha:?},
            "--lsp-json", {lsp_base:?}, {lsp_tip:?}, "--advance"]
sys.exit(perf_gate.main())
"#,
            scripts = repository_root().join("scripts").display().to_string(),
            budgets = budgets.display().to_string(),
            work = scratch.0.display().to_string(),
            vilan = vilan.display().to_string(),
            base = base.display().to_string(),
            verdicts = verdicts.display().to_string(),
            lsp_base = lsp_base.display().to_string(),
            lsp_tip = lsp_tip.display().to_string(),
        );
        let output = Command::new("python3")
            .args(["-c", &driver])
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run the seal driver");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    };
    let state = verdicts.join("e121-state.json");
    // CPU x1.30 on noise, instructions x1.003: green, judged on instructions, CPU beside; it advances.
    let base_json = harness(
        "base.json",
        &[(400, Some(1_000_000)), (420, Some(1_000_000))],
    );
    let noisy = harness(
        "noisy.json",
        &[(530, Some(1_003_000)), (540, Some(1_003_000))],
    );
    let (ok, text) = seal("1111111111", &base_json, &noisy);
    assert!(ok, "a CPU-noise row went red:\n{text}");
    assert!(
        text.contains("LSP row leaf keystroke: instructions edit-to-idle")
            && text.contains("(x1.003, judged)")
            && text.contains("(x1.30, reported)"),
        "{text}"
    );
    let advanced = fs::read_to_string(&state).expect("a green seal writes the state");
    assert!(advanced.contains("\"green_seals\": 5"), "{advanced}");
    // Instructions x1.20: RED, and the state is NOT advanced.
    let heavier = harness(
        "heavier.json",
        &[(400, Some(1_200_000)), (410, Some(1_200_000))],
    );
    let (ok, text) = seal("2222222222", &base_json, &heavier);
    assert!(
        !ok && text.contains("LSP leaf keystroke: instructions edit-to-idle x1.200"),
        "{text}"
    );
    assert!(
        text.contains("E121  NOT advanced: the verdict is red"),
        "{text}"
    );
    assert_eq!(
        fs::read_to_string(&state).expect("the state"),
        advanced,
        "a red seal advanced the E121 state"
    );
    // No instruction count on one side: the row is judged on CPU and says so.
    let uncounted = harness("uncounted.json", &[(600, None), (600, None)]);
    let (ok, text) = seal("3333333333", &base_json, &uncounted);
    assert!(
        !ok && text.contains("(no instruction count: judged on CPU)"),
        "{text}"
    );
    // e121-reset: a new series - every row back to 0, non-blocking, the old state kept beside it.
    let (ok, text) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "e121-reset",
            "--all",
            "--verdict-dir",
            verdicts.to_str().expect("utf-8"),
        ],
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("green_seals 5, blocking true")
            && text.contains("-> green_seals 0, blocking false"),
        "{text}"
    );
    let reset = fs::read_to_string(&state).expect("the reset state");
    assert!(
        !reset.contains("\"green_seals\": 5") && !reset.contains("\"blocking\": true"),
        "{reset}"
    );
    assert_eq!(
        fs::read_to_string(&budgets).expect("read"),
        fixture,
        "e121-reset wrote the budgets without --write-budgets"
    );
    let (ok, text) = perf_gate(
        &budgets,
        &scratch.0,
        &[
            "e121-reset",
            "--scenario",
            "no such row",
            "--verdict-dir",
            verdicts.to_str().expect("utf-8"),
        ],
    );
    assert!(
        !ok && text.contains("no [[e121]] row is named no such row"),
        "{text}"
    );
}

// --- N208: kolt's two layouts, and one check-cache table per side ---

/// N208 (1): the harness reads which layout a copy holds - kolt's FLAT tree
/// (every module in `src/`, `src/shared.vl`) before 2026-11-09, its PACKAGES
/// tree (`src/shared/lib.vl` beside the client entry `src/client/main.vl`,
/// library packages under `lib/`) after - and picks that layout's scenario
/// table. The flat table stays the committed `SCENARIOS` (a run on the seal's
/// exhibit measures what it always did), the packages table keeps every row's
/// NAME (a row name is a series in `perf/budgets.toml`) and gives each role a
/// file of the new tree, and a tree that is neither is measured as flat.
#[cfg(target_os = "linux")]
#[test]
fn n208_the_lsp_harness_reads_kolts_layout_and_takes_that_layouts_scenarios() {
    let scratch = Scratch::new("lsp-layouts");
    let flat = scratch.path("flat");
    fs::create_dir_all(flat.join("src")).expect("create the flat tree");
    fs::write(flat.join("src/shared.vl"), "").expect("write");
    fs::write(flat.join("src/client.vl"), "").expect("write");
    let packages = scratch.path("packages");
    fs::create_dir_all(packages.join("src/shared")).expect("create the packages tree");
    fs::create_dir_all(packages.join("src/client")).expect("create the packages tree");
    fs::write(packages.join("src/shared/lib.vl"), "").expect("write");
    fs::write(packages.join("src/client/main.vl"), "").expect("write");
    // A shared folder without the client entry is not the packages layout.
    let neither = scratch.path("neither");
    fs::create_dir_all(neither.join("src/shared")).expect("create the third tree");
    fs::write(neither.join("src/shared/lib.vl"), "").expect("write");
    let probe = r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("latency", sys.argv[1])
latency = importlib.util.module_from_spec(spec)
spec.loader.exec_module(latency)
print("layouts:", [latency.detect_layout(pathlib.Path(path)) for path in sys.argv[2:5]])
flat, packages = latency.LAYOUTS["flat"], latency.LAYOUTS["packages"]
print("flat is the committed table:", flat["scenarios"] is latency.SCENARIOS and flat["session"] is latency.SESSION)
print("same names:", [s["name"] for s in flat["scenarios"]] == [s["name"] for s in packages["scenarios"]])
for scenario in packages["scenarios"]:
    print("package row:", scenario["name"], "->", scenario["file"], scenario.get("also_open", []))
print("package session:", [place["file"] for place in packages["session"]], packages["companions"])
print("probes:", [(probe["name"], probe["kind"], probe["file"]) for probe in packages["probes"]])
"#;
    let output = Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(probe)
        .arg(repository_root().join("scripts/lsp-latency.py"))
        .args([&flat, &packages, &neither])
        .output()
        .expect("run the layout probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("layouts: ['flat', 'packages', 'flat']"),
        "{text}"
    );
    assert!(text.contains("flat is the committed table: True"), "{text}");
    assert!(text.contains("same names: True"), "{text}");
    for row in [
        "package row: leaf keystroke -> src/client/app/views.vl []",
        "package row: leaf keystroke, world mode -> src/client/app/views.vl ['src/client/main.vl']",
        "package row: shared.vl keystroke -> src/shared/lib.vl []",
        "package row: model.vl keystroke -> src/client/app/model.vl []",
        "package row: model.vl keystroke, importers open -> src/client/app/model.vl \
         ['src/client/main.vl', 'src/client/channels/channel.vl', 'src/client/app/views.vl']",
        "package row: css keystroke -> src/client/ui/styles.vl []",
        "package row: parse break -> src/client/channels/channel.vl []",
    ] {
        assert!(text.contains(row), "missing `{row}`:\n{text}");
    }
    assert!(
        text.contains(
            "package session: ['src/client/app/views.vl', 'src/client/ui/theme.vl', \
             'src/client/app/model.vl', 'src/client/ui/styles.vl'] ['src/client/main.vl']"
        ),
        "{text}"
    );
    assert!(
        text.contains("('burst of ten keystrokes', 'burst', 'src/client/app/views.vl')")
            && text.contains(
                "('switch to a second file', 'switch', 'src/client/channels/channel.vl')"
            ),
        "{text}"
    );
}

/// v0.57.0: an anchor may name its text in more than one SPELLING, for a line a
/// breaking release rewrites between the base's source and the tip's migrated
/// copy (B711 S2b: `g.talk()` became `g.talk`; the seal's first pass SKIPPED the
/// `parse break` mandate row on the tip for it). `settled` picks, per tree, the
/// first spelling the file holds - so one scenario lands on both sides - and the
/// first written when the file holds none, which the preflight then names. A
/// probe's `prime` place is settled with it, and both committed tables carry the
/// two spellings of the `parse break` row.
#[test]
fn an_anchor_with_two_spellings_lands_on_the_base_and_on_the_migrated_tip() {
    let scratch = Scratch::new("anchor-spellings");
    let trees: Vec<PathBuf> = ["called", "field", "neither"]
        .iter()
        .map(|name| scratch.path(name))
        .collect();
    for (tree, line) in trees.iter().zip([
        "\tlet name = current(g.talk());\n",
        "\tlet name = current(g.talk);\n",
        "\tlet other = 1;\n",
    ]) {
        fs::create_dir_all(tree.join("src")).expect("create the tree");
        fs::write(tree.join("src/channel.vl"), line).expect("write");
    }
    let probe = r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("latency", sys.argv[1])
latency = importlib.util.module_from_spec(spec)
spec.loader.exec_module(latency)
spellings = ("\tlet name = current(g.talk());", "\tlet name = current(g.talk);")
scenario = {"name": "row", "file": "src/channel.vl", "edit": (spellings, 1), "text": " ",
            "hover": (("current(g.talk());", "current(g.talk);"), 3),
            "prime": {"file": "src/channel.vl", "edit": (spellings, 1), "text": " "}}
for path in sys.argv[2:5]:
    root = pathlib.Path(path)
    place = latency.settled(root, scenario)
    print(root.name, "edit:", repr(place["edit"]), "hover:", repr(place["hover"]),
          "prime:", repr(place["prime"]["edit"]), "problems:", latency.scenario_problems(root, place))
print("untouched:", scenario["edit"][0] is spellings)
for table in (latency.SCENARIOS, latency.PACKAGE_SCENARIOS):
    row = [s for s in table if s["name"] == "parse break"][0]
    print("committed:", [len(row[kind][0]) for kind in ("edit", "hover", "completion")],
          all(isinstance(row[kind][0], tuple) for kind in ("edit", "hover", "completion")))
"#;
    let output = Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(probe)
        .arg(repository_root().join("scripts/lsp-latency.py"))
        .args(&trees)
        .output()
        .expect("run the spellings probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    for row in [
        "called edit: ('\\tlet name = current(g.talk());', 1) hover: ('current(g.talk());', 3) \
         prime: ('\\tlet name = current(g.talk());', 1) problems: []",
        "field edit: ('\\tlet name = current(g.talk);', 1) hover: ('current(g.talk);', 3) \
         prime: ('\\tlet name = current(g.talk);', 1) problems: []",
        "neither edit: ('\\tlet name = current(g.talk());', 1) hover: ('current(g.talk());', 3)",
        "untouched: True",
    ] {
        assert!(text.contains(row), "missing `{row}`:\n{text}");
    }
    // The tree that holds neither spelling is refused by the first one's name.
    assert!(
        text.contains(
            "row: the edit anchor '\\\\tlet name = current(g.talk());' is not in src/channel.vl"
        ),
        "{text}"
    );
    assert_eq!(
        text.matches("committed: [2, 2, 2] True").count(),
        2,
        "{text}"
    );
}

/// N208 (1): the packages layout's generated inputs (`lib/lucide/src/icons`,
/// `lib/search-dict/data`) are carried into the archive's copy beside the flat
/// layout's, by BOTH scripts from one list - and a path the archive already
/// holds is left alone, a dangling symlink included. kolt@755da23 tracks
/// `src/search-dict -> ../lib/search-dict/data`; `exists()` follows the link,
/// so both scripts tried to copy through it and the harness stopped with
/// `FileExistsError` before its first edit.
#[cfg(target_os = "linux")]
#[test]
fn n208_both_scripts_carry_the_packages_layouts_generated_inputs_past_a_tracked_symlink() {
    let scratch = Scratch::new("generated-inputs");
    let repository = scratch.path("kolt");
    fs::create_dir_all(repository.join("src")).expect("create the repository");
    fs::create_dir_all(repository.join("lib/lucide/src")).expect("create lib/lucide");
    git(&repository, &["init", "--quiet", "."]);
    fs::write(
        repository.join("vilan.toml"),
        "[package]\nname = \"kolt\"\n",
    )
    .expect("write");
    fs::write(repository.join("lib/lucide/src/lib.vl"), "").expect("write");
    fs::write(
        repository.join(".gitignore"),
        "lib/lucide/src/icons/\nlib/search-dict/data/\n",
    )
    .expect("write");
    std::os::unix::fs::symlink(
        "../lib/search-dict/data",
        repository.join("src/search-dict"),
    )
    .expect("the tracked symlink");
    git(&repository, &["add", "-A"]);
    git(&repository, &["commit", "--quiet", "-m", "fixture"]);
    // The generated halves, untracked, as the owner's checkout holds them.
    fs::create_dir_all(repository.join("lib/lucide/src/icons")).expect("create the icons");
    fs::write(repository.join("lib/lucide/src/icons/lib.vl"), "// icons\n").expect("write");
    fs::create_dir_all(repository.join("lib/search-dict/data")).expect("create the data");
    fs::write(repository.join("lib/search-dict/data/words.txt"), "kolt\n").expect("write");
    let probe = r#"
import argparse, importlib.util, os, pathlib, sys
spec = importlib.util.spec_from_file_location("latency", os.path.join(sys.argv[1], "lsp-latency.py"))
latency = importlib.util.module_from_spec(spec)
spec.loader.exec_module(latency)
sys.path.insert(0, sys.argv[1])
import perf_gate
repository, work = sys.argv[2], pathlib.Path(sys.argv[3])
print("one list:", perf_gate.UNTRACKED_INPUTS == latency.UNTRACKED_INPUTS)
root, sha = latency.prepare_copy(repository, "HEAD", work / "latency")
def carried(copy):
    copy = pathlib.Path(copy)
    return ((copy / "lib/lucide/src/icons/lib.vl").read_text().strip(),
            (copy / "src/search-dict").is_symlink(),
            (copy / "src/search-dict/words.txt").read_text().strip())
print("latency carried:", carried(root))
os.makedirs(work / "seal")
options = argparse.Namespace(kolt=repository, commit="HEAD", tip_kolt=None, base_std=str(work))
sources = perf_gate.prepare_sources(options, str(work / "seal"))
print("seal base carried:", carried(sources["base"]["copy"]))
print("seal tip carried:", carried(sources["tip"]["copy"]))
print("own copies:", sources["base"]["copy"] != sources["tip"]["copy"], sources["different"])
"#;
    let output = Command::new("python3")
        .args(["-I", "-B", "-c"])
        .arg(probe)
        .arg(repository_root().join("scripts"))
        .arg(&repository)
        .arg(scratch.path("work"))
        .output()
        .expect("run the generated-inputs probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(text.contains("one list: True"), "{text}");
    let carried = "('// icons', True, 'kolt')";
    assert!(
        text.contains(&format!("latency carried: {carried}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("seal base carried: {carried}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("seal tip carried: {carried}")),
        "{text}"
    );
    assert!(text.contains("own copies: True False"), "{text}");
}

/// N208 (2): with no `--tip-kolt` the two sides check ONE source but each in
/// its OWN copy. `vilan check` keeps a per-package table (macro expansions,
/// const sites) keyed by the package's PATH and stamped with the toolchain's
/// build; two compilers alternating in one copy overwrote each other's table,
/// so every measured run missed - the same kolt read 46.1 G instructions at a
/// seal on one shared copy and 33.7 G at a seal with a tip tree (two copies,
/// two warm tables). The seal's T3 runs are stubbed to record where each side
/// ran.
#[cfg(target_os = "linux")]
#[test]
fn n208_a_seal_on_one_source_measures_each_side_in_a_copy_of_its_own() {
    let scratch = Scratch::new("one-source-two-copies");
    let budgets = scratch.path("budgets.toml");
    fs::write(&budgets, HEADER).expect("write the fixture budgets");
    let vilan = fake_vilan(&scratch);
    let base = base_kolt(&scratch, "base", false);
    let verdicts = scratch.path("verdicts");
    let driver = format!(
        r#"
import os, sys
sys.path.insert(0, {scripts:?})
import perf_count, perf_gate
seen = {{}}
def measure(argv, cwd=None, env=None, counter="auto", log=None):
    seen.setdefault(argv[0], set()).add(os.path.realpath(cwd))
    return {{"counter": "instructions:u", "instructions": 1, "peak_rss_kb": 100, "cpu_s": 1.0, "exit": 0}}
perf_count.measure = measure
perf_count.hardware_counter_available = lambda: True
perf_gate.loadavg = lambda: 0.5
perf_gate.phase_split = lambda vilan, directory: {{"analyze": 1.0}}
perf_gate.subject_dir = lambda subject, work: work
sys.argv = ["perf_gate.py", "--budgets", {budgets:?}, "--work", {work:?}, "--scratch", {work:?}, "seal",
            "--tip", {vilan:?}, "--base", {tip_name:?}, "--kolt", {base:?}, "--base-std", {work:?},
            "--runs", "2", "--threshold", "5", "--verdict-dir", {verdicts:?}, "--sha", "0123456789abcdef"]
try:
    perf_gate.main()
except SystemExit:
    pass
copies = {{os.path.basename(binary): sorted(os.path.basename(path) for path in paths) for binary, paths in seen.items()}}
print("COPIES", sorted(copies.items()))
"#,
        scripts = repository_root().join("scripts").display().to_string(),
        budgets = budgets.display().to_string(),
        work = scratch.0.display().to_string(),
        vilan = vilan.display().to_string(),
        // The base under another name, so the stub can tell the sides apart.
        tip_name = {
            let alias = scratch.path("base-vilan");
            std::os::unix::fs::symlink(&vilan, &alias).expect("alias the compiler");
            alias.display().to_string()
        },
        base = base.display().to_string(),
        verdicts = verdicts.display().to_string(),
    );
    let output = Command::new("python3")
        .args(["-c", &driver])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run the seal driver");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(
        text.contains("COPIES [('base-vilan', ['kolt']), ('fake-vilan', ['kolt-tip'])]"),
        "each side ran in its own copy, and only there:\n{text}"
    );
}
