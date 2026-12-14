//! `vilan check --fix` (`proposal/index-type.md` §8.1): the fixes the language
//! server offers one at a time, applied to a package in bulk, to a fixed
//! point — the numeric mismatches' conversions, and A154's moved std paths
//! (`std::dom` → `std::web::dom`, `prelude = "std::web"` →
//! `"std::web::prelude"`), the one-command migration across v0.44.0's rename.
//!
//! The edits are not computed here. `vilan_ide::numeric_fix` and
//! `vilan_core::parsing::moved_std_module_edit` are the functions both
//! surfaces call, so the command line can never write a different edit from
//! the one the editor offers for the same diagnostic. This file is the DRIVER
//! §8.1 describes: analyze, apply every fix the diagnostics carry, and repeat
//! until a round applies nothing — then hand over to the ordinary `check`,
//! which reports whatever needs a person (a `-1` sentinel, a `>= 0` loop,
//! signed arithmetic that must convert once at its end) exactly as it would
//! have.
//!
//! The moved paths are found from the ANALYSIS's refusals, not by a second,
//! syntactic reading of the import lines. The refusal is raised exactly where
//! an import stops resolving, which is the real migration case: a v0.43.0
//! package opened with v0.44.0 is refused at every old import, and those
//! refusals are all the analysis must produce — it need not succeed. Reading
//! them is what keeps the command and the editor on one answer: only the
//! analyzer knows which `std::web::X` names the old web prelude (`X` is a name
//! it exports) and which is an ordinary miss, and only it knows which files
//! the program reaches. A round that applies a moved path applies nothing
//! else: a numeric diagnostic read under unresolved imports is not one to act
//! on. The manifest's `prelude` is rewritten before anything is resolved,
//! since an old value is refused before any analysis can run.
//!
//! One-shot, like the rest of the CLI: it runs on the compiler thread, outside
//! the panic fence, and a compiler panic fails the command loudly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use vilan_core::parsing::{StdPathFix, moved_std_module_edit, moved_std_module_of_message};
use vilan_core::{Platform, Span, Workspace};
use vilan_ide::numeric_fix::{NumericFix, apply_numeric_fixes, numeric_fixes};

use super::{Unit, find_project_root, format_options, paint, resolve_workspace, std_dir};

/// Rounds past which the driver stops rather than loop: every round must
/// apply at least one edit to continue, and a real migration settles in a
/// handful. A fix that kept re-creating its own diagnostic would otherwise
/// never end.
const ROUND_LIMIT: usize = 32;

/// What a `--fix` pass did to a project.
#[derive(Default)]
pub(crate) struct Fixed {
    /// Numeric mismatches converted, and the files they were in.
    pub(crate) edits: usize,
    pub(crate) files: BTreeSet<PathBuf>,
    /// Moved std paths rewritten, per file (a manifest's `prelude` among
    /// them).
    pub(crate) moved: BTreeMap<PathBuf, usize>,
    /// Moved std paths left in a file under its package's declared
    /// `generated` root — the project regenerates that file, so the edit
    /// belongs in whatever generates it: per file, the root and the refused
    /// sites' offsets.
    pub(crate) generated: BTreeMap<PathBuf, (PathBuf, BTreeSet<usize>)>,
    /// Moved std paths no one edit rewrites correctly, per file, by offset.
    pub(crate) for_a_hand: BTreeMap<PathBuf, BTreeMap<usize, ForAHand>>,
    /// B570: `auto` annotations rewritten (stale) or filled (bare), and the
    /// files they were in.
    pub(crate) autos: usize,
    pub(crate) auto_files: BTreeSet<PathBuf>,
    /// B711 S2b: handle fields called as methods (`app.user()`, the paren
    /// form of v0.56's store projections) rewritten as field syntax
    /// (`app.user`), and the files they were in.
    pub(crate) field_reads: usize,
    pub(crate) field_read_files: BTreeSet<PathBuf>,
}

/// A moved std path `--fix` leaves to a person, and why.
pub(crate) struct ForAHand {
    line: usize,
    column: usize,
    reason: &'static str,
}

/// A154's manifest half, run before the project is resolved (an old `prelude`
/// is refused while the manifest is read, so nothing could be analyzed past
/// it): the `prelude` of the manifest the command addresses — `target`'s, by
/// the discovery `check` itself uses — and of every `[project] packages`
/// member it lists, rewritten when it names a moved std module. Only the value
/// is replaced; the file's comments and layout stay.
pub(crate) fn fix_manifests(target: Option<&Path>, fixed: &mut Fixed) -> Result<(), String> {
    let root = match target {
        Some(path) if path.is_dir() => Some(path.to_path_buf()),
        Some(path) => path.parent().and_then(find_project_root),
        None => std::env::current_dir()
            .ok()
            .and_then(|directory| find_project_root(&directory)),
    };
    let Some(root) = root else {
        return Ok(());
    };
    let Some(text) = fix_manifest(&root, fixed)? else {
        return Ok(());
    };
    // A workspace's members carry their own manifests. A lenient read: a
    // manifest that does not parse is the resolution's to report.
    let members = vilan_core::manifest::Manifest::parse(&text)
        .ok()
        .and_then(|(manifest, _warnings)| manifest.project)
        .map(|project| project.packages)
        .unwrap_or_default();
    for member in members {
        fix_manifest(&root.join(member), fixed)?;
    }
    Ok(())
}

/// [`fix_manifests`] for one package directory: answers the manifest's text
/// as it now stands, or `None` when there is no manifest there.
fn fix_manifest(directory: &Path, fixed: &mut Fixed) -> Result<Option<String>, String> {
    let path = directory.join("vilan.toml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Some((rewritten, rewrites)) = vilan_core::manifest::rewrite_moved_prelude(&text) else {
        return Ok(Some(text));
    };
    std::fs::write(&path, &rewritten)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    let path = path.canonicalize().unwrap_or(path);
    *fixed.moved.entry(path).or_default() += rewrites.len();
    Ok(Some(rewritten))
}

/// Applies the moved-std-path and numeric fixes to every file of `unit`'s
/// package the analysis of its entry under `platform` reports into, to a fixed
/// point. Never edits a file outside the package — std, a dependency — however
/// its diagnostics read, nor one under the package's declared `generated`
/// root (recorded instead, for the report). `Err` is a message for the caller
/// to report.
pub(crate) fn fix_unit(unit: &Unit, platform: Platform, fixed: &mut Fixed) -> Result<(), String> {
    let mut workspace: Workspace = resolve_workspace(unit)?;
    workspace.entry_mode = unit.entry_mode.clone();
    let std_spec = vilan_core::manifest::resolve_std(&std_dir()?);
    let package_root = unit
        .package_dir
        .clone()
        .unwrap_or_else(|| unit.pkg_root.clone());
    let package_root = package_root.canonicalize().unwrap_or(package_root);
    for _ in 0..ROUND_LIMIT {
        let source = std::fs::read_to_string(&unit.entry)
            .map_err(|error| format!("cannot read {}: {error}", unit.entry.display()))?;
        // The analysis borrows its source for the program's lifetime; a
        // one-shot command leaks it, as `compile_to_js` does.
        let leaked: &'static str = Box::leak(source.into_boxed_str());
        let (program, diagnostics) = vilan_core::analyze_source(
            leaked,
            &std_spec,
            &unit.pkg_root,
            &unit.entry,
            Some(platform),
            &workspace,
        );
        let mut by_file: BTreeMap<PathBuf, Vec<NumericFix>> = BTreeMap::new();
        // B570: each stale or unfilled `auto`'s rewrite, over its span, and
        // the imports it needs (B789).
        let mut autos: BTreeMap<PathBuf, Vec<AutoRewrite>> = BTreeMap::new();
        // B711 S2b: each `app.user()` read back as `app.user`.
        let mut field_reads: BTreeMap<PathBuf, Vec<(Span, String)>> = BTreeMap::new();
        let mut moved: BTreeMap<PathBuf, BTreeMap<Span, StdPathFix>> = BTreeMap::new();
        let mut for_a_hand: BTreeMap<PathBuf, BTreeMap<usize, ForAHand>> = BTreeMap::new();
        let mut texts: BTreeMap<PathBuf, String> = BTreeMap::new();
        for (index, diagnostic) in diagnostics.iter().enumerate() {
            // A report re-raised out of a macro world indexes text the author
            // did not write; the fix belongs to the definition it echoes.
            if diagnostic.msg.starts_with("in this macro: ") {
                continue;
            }
            let path = program
                .as_ref()
                .and_then(|program| program.source_path(program.diagnostic_source(index)))
                .map(Path::to_path_buf)
                .unwrap_or_else(|| unit.entry.clone());
            let path = path.canonicalize().unwrap_or(path);
            if !path.starts_with(&package_root) {
                continue;
            }
            let is_moved_path = moved_std_module_of_message(&diagnostic.msg).is_some();
            if is_moved_path
                && let Some(generated) = vilan_core::manifest::generated_root_covering(&path)
            {
                fixed
                    .generated
                    .entry(path)
                    .or_insert_with(|| (generated, BTreeSet::new()))
                    .1
                    .insert(diagnostic.span.start);
                continue;
            }
            if !texts.contains_key(&path) {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                texts.insert(path.clone(), text);
            }
            let text = &texts[&path];
            if is_moved_path {
                match moved_std_module_edit(text, &diagnostic.msg, diagnostic.span) {
                    // One edit per site: a brace list's names are refused one
                    // by one at the same segment.
                    Some(Ok(fix)) => {
                        moved.entry(path).or_default().insert(fix.span, fix);
                    }
                    Some(Err(reason)) => {
                        let (line, column) = line_and_column(text, diagnostic.span.start);
                        for_a_hand.entry(path).or_default().insert(
                            diagnostic.span.start,
                            ForAHand {
                                line,
                                column,
                                reason,
                            },
                        );
                    }
                    None => {}
                }
                continue;
            }
            if let Some(edit) = vilan_core::field_syntax::field_syntax_call_fix(
                text,
                diagnostic.span,
                &diagnostic.msg,
            ) {
                field_reads.entry(path).or_default().push(edit);
                continue;
            }
            if let Some(rewrite) = AutoRewrite::of(diagnostic.span, &diagnostic.msg) {
                autos.entry(path).or_default().push(rewrite);
                continue;
            }
            // The PREFERRED edit only: a counter's declaration where there is
            // one, else the conversion — the one the bulk action takes.
            if let Some(preferred) = numeric_fixes(text, diagnostic.span, &diagnostic.msg)
                .into_iter()
                .next()
            {
                by_file.entry(path).or_default().push(preferred);
            }
        }
        // B570: an unfilled `auto` is a WARNING, and the fill is its fix.
        if let Some(program) = program.as_ref() {
            for (index, warning) in program.warnings.iter().enumerate() {
                let Some(rewrite) = AutoRewrite::of(warning.span, &warning.msg) else {
                    continue;
                };
                let Some(path) = program.source_path(program.warning_source(index)) else {
                    continue;
                };
                let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                if !path.starts_with(&package_root) {
                    continue;
                }
                if !texts.contains_key(&path) {
                    let Ok(text) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    texts.insert(path.clone(), text);
                }
                autos.entry(path).or_default().push(rewrite);
            }
        }
        // The moved paths first, and alone: the round after them reads the
        // program with its imports resolved.
        let mut moved_this_round = 0;
        for (path, fixes) in moved {
            let text = &texts[&path];
            let (rewritten, applied) = apply_moved_paths(text, fixes.into_values());
            if applied == 0 {
                continue;
            }
            let rewritten = kept_canonical(&path, text, rewritten);
            std::fs::write(&path, rewritten)
                .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
            moved_this_round += applied;
            *fixed.moved.entry(path).or_default() += applied;
        }
        if moved_this_round > 0 {
            continue;
        }
        // A round that moved nothing reads every file as it now stands, so
        // its sites for a hand replace any an earlier round recorded.
        fixed.for_a_hand.extend(for_a_hand);
        let mut applied_this_round = 0;
        let mut converted: BTreeSet<PathBuf> = BTreeSet::new();
        for (path, fixes) in by_file {
            let (rewritten, applied) = apply_numeric_fixes(&texts[&path], fixes);
            if applied == 0 {
                continue;
            }
            std::fs::write(&path, rewritten)
                .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
            applied_this_round += applied;
            converted.insert(path.clone());
            fixed.files.insert(path);
        }
        fixed.edits += applied_this_round;
        // B570: the `auto` rewrites, in the same round — a rewrite that
        // changes what callers read re-checks them in the next one.
        let mut autos_this_round = 0;
        for (path, fixes) in autos {
            // A file a conversion just rewrote has moved under these spans;
            // the next round reads it as it now stands.
            if converted.contains(&path) {
                continue;
            }
            let (rewritten, applied) = apply_auto_rewrites(&path, &texts[&path], fixes);
            if applied == 0 {
                continue;
            }
            std::fs::write(&path, rewritten)
                .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
            autos_this_round += applied;
            converted.insert(path.clone());
            fixed.auto_files.insert(path);
        }
        fixed.autos += autos_this_round;
        // B711 S2b: the paren form, in the same round; a chain's next call
        // (`app.user().name()`) is refused only once its receiver types, so
        // the next round finds it.
        let mut field_reads_this_round = 0;
        for (path, fixes) in field_reads {
            // A file an earlier edit of this round rewrote has moved under
            // these spans; the next round reads it as it now stands.
            if converted.contains(&path) {
                continue;
            }
            let (rewritten, applied) = apply_spans(&texts[&path], fixes);
            if applied == 0 {
                continue;
            }
            std::fs::write(&path, rewritten)
                .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
            field_reads_this_round += applied;
            fixed.field_read_files.insert(path);
        }
        fixed.field_reads += field_reads_this_round;
        if applied_this_round == 0 && autos_this_round == 0 && field_reads_this_round == 0 {
            return Ok(());
        }
    }
    Err(format!(
        "`--fix` stopped after {ROUND_LIMIT} rounds that each still found an edit to make in {} — \
         a fix is re-creating its own diagnostic; the files hold every round's edits",
        unit.entry.display()
    ))
}

/// One `auto` diagnostic's fix (B570): the annotation written over its span,
/// and the imports the written type needs (B789) — the two together or not
/// at all.
struct AutoRewrite {
    span: Span,
    annotation: String,
    imports: Vec<String>,
}

impl AutoRewrite {
    /// The fix `message` carries at `span`, when it is an `auto` diagnostic's.
    fn of(span: Span, message: &str) -> Option<AutoRewrite> {
        let annotation = vilan_core::analyzer::auto_annotation_rewrite(message)?;
        Some(AutoRewrite {
            span,
            annotation: annotation.to_string(),
            imports: vilan_core::analyzer::auto_annotation_imports(message)
                .into_iter()
                .map(str::to_string)
                .collect(),
        })
    }
}

/// `rewrites` applied to `path`'s `text`: every annotation over its span and
/// every import they need, by `vilan_core::formatter::edits_with_imports` —
/// the editor's own placement, the import block kept canonical in a file
/// `vilan fmt` already leaves alone. When the imports cannot be written (the
/// text does not parse), only the rewrites that need none are applied.
/// Answers the text and how many annotations were written.
fn apply_auto_rewrites(path: &Path, text: &str, mut rewrites: Vec<AutoRewrite>) -> (String, usize) {
    rewrites.sort_by_key(|rewrite| (rewrite.span.start, rewrite.span.end));
    rewrites.dedup_by_key(|rewrite| (rewrite.span.start, rewrite.span.end));
    let directory = path.parent().unwrap_or(Path::new("."));
    let options = format_options(vilan_core::manifest::fmt_opinions_covering(directory));
    let written = |rewrites: &[&AutoRewrite]| -> Option<(String, usize)> {
        let imports: Vec<&str> = rewrites
            .iter()
            .flat_map(|rewrite| rewrite.imports.iter().map(String::as_str))
            .collect();
        let annotations = rewrites
            .iter()
            .map(|rewrite| (rewrite.span, rewrite.annotation.clone()))
            .collect();
        let edits =
            vilan_core::formatter::edits_with_imports(text, annotations, &imports, options)?;
        let (rewritten, _) = apply_spans(text, edits);
        Some((rewritten, rewrites.len()))
    };
    let all: Vec<&AutoRewrite> = rewrites.iter().collect();
    written(&all).unwrap_or_else(|| {
        let bare: Vec<&AutoRewrite> = rewrites
            .iter()
            .filter(|rewrite| rewrite.imports.is_empty())
            .collect();
        written(&bare).unwrap_or_else(|| (text.to_string(), 0))
    })
}

/// `(span, replacement)` edits applied to `text` from the last to the first,
/// one per span, an overlapping one skipped (the next round recomputes it).
fn apply_spans(text: &str, mut fixes: Vec<(Span, String)>) -> (String, usize) {
    fixes.sort_by_key(|(span, _)| std::cmp::Reverse((span.start, span.end)));
    fixes.dedup_by_key(|(span, _)| (span.start, span.end));
    let mut rewritten = text.to_string();
    let mut applied = 0;
    let mut floor = usize::MAX;
    for (span, replacement) in fixes {
        if span.end > floor || rewritten.get(span.into_range()).is_none() {
            continue;
        }
        rewritten.replace_range(span.into_range(), &replacement);
        floor = span.start;
        applied += 1;
    }
    (rewritten, applied)
}

/// `fixes` applied to `text` (each replaces its span), from the last to the
/// first so every span still indexes the text it was computed on; a fix whose
/// span overlaps one already applied is skipped (the next round recomputes
/// it). Answers the text and how many were applied.
fn apply_moved_paths(text: &str, fixes: impl Iterator<Item = StdPathFix>) -> (String, usize) {
    let mut fixes: Vec<StdPathFix> = fixes.collect();
    fixes.sort_by_key(|fix| std::cmp::Reverse((fix.span.start, fix.span.end)));
    let mut rewritten = text.to_string();
    let mut applied = 0;
    let mut floor = usize::MAX;
    for fix in fixes {
        if fix.span.end > floor {
            continue;
        }
        rewritten.replace_range(fix.span.into_range(), &fix.replacement);
        floor = fix.span.start;
        applied += 1;
    }
    (rewritten, applied)
}

/// `rewritten` (the moved paths written into `original`), reprinted the way
/// `vilan fmt` prints `path` when `original` already read that way: a new path
/// can change where an import sorts (`std::dom` → `std::web::dom` moves it
/// below `std::option`), and a file the author keeps canonical stays
/// canonical. A file that was not canonical is not reformatted — that is the
/// author's choice, not this command's — and a reprint the printer declines
/// leaves the rewrite as it is.
fn kept_canonical(path: &Path, original: &str, rewritten: String) -> String {
    let directory = path.parent().unwrap_or(Path::new("."));
    let options = format_options(vilan_core::manifest::fmt_opinions_covering(directory));
    if vilan_core::formatter::reprint_with(original, options).as_deref() != Ok(original) {
        return rewritten;
    }
    vilan_core::formatter::reprint_with(&rewritten, options).unwrap_or(rewritten)
}

/// The 1-based line and column (in characters) of byte `offset` in `text`.
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    (
        before.matches('\n').count() + 1,
        before[line_start..].chars().count() + 1,
    )
}

/// `path` as the report prints it: relative to the working directory when it
/// lies under it, else whole. Built from path components, never by splitting
/// on a separator, so it reads the same on Windows.
fn shown(path: &Path) -> String {
    std::env::current_dir()
        .ok()
        .map(|directory| directory.canonicalize().unwrap_or(directory))
        .and_then(|directory| path.strip_prefix(directory).ok().map(Path::to_path_buf))
        .unwrap_or_else(|| path.to_path_buf())
        .display()
        .to_string()
}

/// A generated ROOT as the report prints it: the shown file's path with the
/// components below the root dropped. The root comes back from the manifest
/// in its own resolved spelling, which on Windows need not share a prefix
/// with the working directory's (a verbatim `\\?\` form against a plain one),
/// so `shown(root)` printed it whole there; the FILE's shown path is already
/// relative, and how deep it lies under the root is a count of components.
fn shown_root(path: &Path, root: &Path) -> String {
    let resolved = vilan_core::util::canonical_path_of_unwritten(path);
    let depth = resolved
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(root))
        .map(|below| below.components().count());
    match depth {
        Ok(depth) => {
            let mut shown_path = PathBuf::from(shown(path));
            for _ in 0..depth {
                shown_path.pop();
            }
            shown_path.display().to_string()
        }
        Err(_) => shown(root),
    }
}

fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

/// What `--fix` prints before the check's own report: the moved std paths it
/// rewrote — a total, then one line per file with its count — and the ones it
/// left (in a generated file, or for a hand, each with its reason), when there
/// were any; then the numeric line, always, in its own words.
pub(crate) fn report(fixed: &Fixed) {
    let fixed_word = paint::out(paint::Style::GREEN, "fixed");
    let moved: usize = fixed.moved.values().sum();
    if moved > 0 {
        let files = fixed.moved.len();
        println!(
            "{fixed_word} {moved} moved std path{} in {files} file{}",
            plural(moved, "", "s"),
            plural(files, "", "s"),
        );
        for (path, count) in &fixed.moved {
            println!("  {}: {count}", shown(path));
        }
    }
    let generated: usize = fixed.generated.values().map(|(_, sites)| sites.len()).sum();
    if generated > 0 {
        println!(
            "{} {generated} moved std path{} in generated files — the project regenerates them, \
             so change what generates them",
            paint::out(paint::Style::YELLOW, "left"),
            plural(generated, "", "s"),
        );
        for (path, (root, sites)) in &fixed.generated {
            println!(
                "  {}: {} (under the package's `generated` root, {})",
                shown(path),
                sites.len(),
                shown_root(path, root),
            );
        }
    }
    let for_a_hand: usize = fixed.for_a_hand.values().map(BTreeMap::len).sum();
    if for_a_hand > 0 {
        println!(
            "{} {for_a_hand} moved std path{} for a hand — no one edit rewrites {} correctly",
            paint::out(paint::Style::YELLOW, "left"),
            plural(for_a_hand, "", "s"),
            plural(for_a_hand, "it", "them"),
        );
        for (path, sites) in &fixed.for_a_hand {
            for site in sites.values() {
                println!(
                    "  {}:{}:{}: {}",
                    shown(path),
                    site.line,
                    site.column,
                    site.reason
                );
            }
        }
    }
    let edits = fixed.edits;
    let files = fixed.files.len();
    println!(
        "{fixed_word} {edits} numeric mismatch{} in {files} file{}",
        plural(edits, "", "es"),
        plural(files, "", "s"),
    );
    if fixed.autos > 0 {
        let files = fixed.auto_files.len();
        println!(
            "{fixed_word} {} `auto` annotation{} in {files} file{}",
            fixed.autos,
            plural(fixed.autos, "", "s"),
            plural(files, "", "s"),
        );
    }
    if fixed.field_reads > 0 {
        let files = fixed.field_read_files.len();
        println!(
            "{fixed_word} {} handle field{} called as a method in {files} file{}",
            fixed.field_reads,
            plural(fixed.field_reads, "", "s"),
            plural(files, "", "s"),
        );
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    /// `--fix` writes files and `--watch` re-runs on every write: the two are
    /// refused together at the command line, before anything is analyzed.
    #[test]
    fn fix_is_refused_beside_watch() {
        let parsed = super::super::Cli::try_parse_from(["vilan", "check", "--fix", "--watch"]);
        let error = parsed.err().expect("the pair is refused");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(super::super::Cli::try_parse_from(["vilan", "check", "--fix"]).is_ok());
    }
}
