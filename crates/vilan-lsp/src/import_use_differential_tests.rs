//! E379 S1: the DELETION DIFFERENTIAL — the executable definition of an
//! unused import.
//!
//! The editor fades an import leaf it calls unused, and Organize Imports
//! deletes exactly the leaves it fades (E114: one predicate for the mark and
//! the fix). So "unused" has a test that needs no knowledge of how the
//! predicate decides: apply the action, analyse again, and the file must
//! still be clean. A leaf the predicate calls unused whose deletion breaks
//! the file is a FALSE fade, whatever rule produced it — the nine fades that
//! were each fixed by one more rule in the predicate (E145, E168, E169, E180,
//! B335, E192, E379's dependency root) are all this one failure.
//!
//! Run over every program the repository holds that the editor could open —
//! std's own sources, the packages, the examples, the corpus programs — and
//! over a fixture with a DEPENDENCY library used every way a name can be
//! spelled, since the corpus has no package with a dependency.
//!
//! What a pass asks of each file, in order:
//!  - analysed as the open document, it carries no diagnostic (otherwise the
//!    action prunes nothing and there is nothing to test: counted, not
//!    failed);
//!  - Organize Imports' real edits, applied, change the text (otherwise
//!    nothing was pruned or sorted, and the file is done);
//!  - the edited buffer, analysed again as the same path, carries no
//!    diagnostic.
//!
//! A red result names the file, the leaves that faded and what the edited
//! buffer then said.
//!
//! E379 S2 added a second question to the same pass, the proof that the
//! analyzer's lookup DOORS are complete: every leaf the REFERENCE INDEX shows
//! a use of — a row in the file's own code, outside its import list, naming
//! what the leaf binds, the evidence the editor's old rule (1) read — must be
//! a leaf the analyzer marked used. A door that resolves a name without
//! marking is a leaf the index sees and the table does not, whether or not
//! deleting it happens to break this corpus.
//! (Only rows that SPELL the bound name count: a markup element head is
//! indexed against std's `view` for navigation, and needs no import, B270.)

use std::path::{Path, PathBuf};

use crate::document::Document;
use crate::document::tests::{analyze_workspace, std_root};

/// One file the action broke: its path, the fades it published, and the
/// first diagnostics of the edited buffer.
struct FalseFade {
    path: PathBuf,
    fades: Vec<String>,
    broke: Vec<String>,
}

/// How a corpus slice fared, for the failure message and the census.
#[derive(Default)]
struct Tally {
    analysed: usize,
    /// Files that carried a diagnostic as written: pruning is off for them.
    /// Each with its first diagnostic, so a fixture that does not check is
    /// named rather than skipped in silence.
    not_clean: Vec<(PathBuf, String)>,
    /// Files the action edited, and which were therefore analysed twice.
    edited: usize,
    false_fades: Vec<FalseFade>,
    /// Leaves the reference index shows a use of that the analyzer's table
    /// does not hold, by file.
    missed_uses: Vec<(PathBuf, Vec<String>)>,
}

impl Tally {
    fn assert_clean(&self, slice: &str) {
        let mut report = String::new();
        for fade in &self.false_fades {
            report.push_str(&format!(
                "\n  {}\n    faded: {}\n    after Organize Imports: {}",
                fade.path.display(),
                fade.fades.join("; "),
                fade.broke.join(" | "),
            ));
        }
        assert!(
            self.false_fades.is_empty(),
            "{slice}: {} of {} files ({} not clean as written, {} edited) break when \
             Organize Imports deletes what the editor fades:{report}",
            self.false_fades.len(),
            self.analysed,
            self.not_clean.len(),
            self.edited,
        );
        assert!(
            self.missed_uses.is_empty(),
            "{slice}: the reference index shows uses the analyzer did not mark: {:?}",
            self.missed_uses
        );
        // The slice must have exercised the action, or a green result says
        // nothing (a path that moved, a corpus that went empty).
        assert!(
            self.analysed > 0,
            "{slice}: the differential analysed no file"
        );
    }
}

/// The buffer after Organize Imports' edits, applied back to front.
fn organized_text(document: &Document, text: &str) -> String {
    let mut edits = document.organize_import_edits();
    edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.into_range().start));
    let mut organized = text.to_string();
    for (span, replacement) in edits {
        organized.replace_range(span.into_range(), &replacement);
    }
    organized
}

/// The differential over one document: `analyse` is how a buffer for this
/// file is analysed (a corpus file through its real path, a fixture file
/// through its workspace).
fn differential(path: &Path, text: &str, analyse: &dyn Fn(&str) -> Document, tally: &mut Tally) {
    tally.analysed += 1;
    let before = analyse(text);
    if let Some(first) = before.diagnostics.first() {
        tally
            .not_clean
            .push((path.to_path_buf(), first.msg.clone()));
        return;
    }
    let missed = leaves_the_index_uses_but_the_table_missed(&before, text);
    if !missed.is_empty() {
        tally.missed_uses.push((path.to_path_buf(), missed));
    }
    let after_text = organized_text(&before, text);
    if after_text == text {
        return;
    }
    tally.edited += 1;
    let after = analyse(&after_text);
    if after.diagnostics.is_empty() {
        return;
    }
    let fades = before
        .unused_import_spans()
        .into_iter()
        .map(|(span, message)| {
            let leaf = text.get(span.into_range()).unwrap_or("?");
            format!("`{leaf}` ({message})")
        })
        .collect();
    let broke = after
        .diagnostics
        .iter()
        .take(3)
        .map(|diagnostic| diagnostic.msg.clone())
        .collect();
    tally.false_fades.push(FalseFade {
        path: path.to_path_buf(),
        fades,
        broke,
    });
}

/// The leaves of `document`'s import list the reference index shows a use of
/// and the analyzer's table does not hold (E379 S2) — each spelled as the
/// file writes it.
///
/// The index's evidence is the old rule (1)'s: an occurrence of what the leaf
/// binds (its alias, for an `as` alias) in this file's code outside its
/// import statements. Two of that rule's rows are not evidence and are left
/// out: a selector's subject, which is inside an import statement (its pins
/// are E192's), and a row in code a derive GENERATED — an expansion walks
/// under a scope of its own whose imports it writes itself (the derive-import
/// leak fix), so its `impl Json for ..` names the expansion's `Json`, not the
/// file's, and the deletion differential is what holds a derive's real needs.
fn leaves_the_index_uses_but_the_table_missed(document: &Document, text: &str) -> Vec<String> {
    use crate::references::Definition;
    let Some(program) = document.program.as_ref() else {
        return Vec::new();
    };
    let entry = document.focus;
    let import_spans = vilan_core::formatter::import_statement_spans(text);
    let in_import_list = |span: vilan_core::span::Span| {
        import_spans
            .iter()
            .any(|statement| statement.start <= span.start && span.end <= statement.end)
    };
    let mut missed = Vec::new();
    for leaf_span in vilan_core::formatter::import_leaf_name_spans(text) {
        if program
            .impl_selector_members
            .contains_key(&(entry, leaf_span))
        {
            continue;
        }
        let Some(definition_id) = document.import_path_definition(program, leaf_span) else {
            continue;
        };
        let alias = program.import_alias_spans.get(&(entry, leaf_span)).copied();
        let definition = Definition::Entity(alias.unwrap_or(definition_id));
        // A row counts only where the file SPELLS the name the leaf binds: a
        // lookup answered by the binding is a written occurrence of it. A row
        // spelled otherwise is the index attributing a site for navigation —
        // a markup element head (`<svg`, `<div`) is recorded against std's
        // `view`, though its desugar calls `view` scope-independently (B270)
        // and needs no import.
        let bound_name = text.get(leaf_span.into_range()).unwrap_or_default();
        let indexed = document
            .reference_index()
            .occurrences_of(definition)
            .any(|occurrence| {
                occurrence.source == entry
                    && !in_import_list(occurrence.span)
                    && text.get(occurrence.span.into_range()) == Some(bound_name)
            });
        if indexed && !program.import_uses.used.contains(&(entry, leaf_span)) {
            missed.push(text.get(leaf_span.into_range()).unwrap_or("?").to_string());
        }
    }
    missed
}

/// Every `.vl` file under `root`, sorted so a census reads the same on every
/// run.
fn vilan_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "vl") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// The repository's `vilan/` tree.
fn vilan_tree() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan")
}

/// The differential over every `.vl` file under `vilan/<relative>` that
/// writes an import (a file with none has nothing to fade).
fn corpus_slice(relative: &str) -> Tally {
    let mut tally = Tally::default();
    for path in vilan_files(&vilan_tree().join(relative)) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !text.lines().any(|line| line.starts_with("import ")) {
            continue;
        }
        let analyse = |buffer: &str| Document::analyze(buffer, &std_root(), &path);
        differential(&path, &text, &analyse, &mut tally);
    }
    tally
}

#[test]
fn deleting_what_the_editor_fades_breaks_no_std_source() {
    corpus_slice("std").assert_clean("std");
}

#[test]
fn deleting_what_the_editor_fades_breaks_no_package_or_example() {
    let mut tally = corpus_slice("packages");
    let examples = corpus_slice("examples");
    tally.analysed += examples.analysed;
    tally.not_clean.extend(examples.not_clean);
    tally.edited += examples.edited;
    tally.false_fades.extend(examples.false_fades);
    tally.assert_clean("packages and examples");
}

#[test]
fn deleting_what_the_editor_fades_breaks_no_corpus_program() {
    corpus_slice("test").assert_clean("vilan/test");
}

/// The dependency library every fixture program imports: a function, a
/// struct with an impl, an enum, a trait, a nested module whose `impl` is
/// the only thing a method call can reach, and a glob re-export.
const LIBRARY: &[(&str, &str)] = &[
    ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
    (
        "shapes/src/lib.vl",
        "export import pkg::extras::*;\n\n\
         export fun area(): i32 {\n\t1\n}\n\n\
         export struct Point {\n\tx: i32,\n}\n\n\
         export impl Point {\n\tfun origin(): Point {\n\t\tPoint { x = 0 }\n\t}\n}\n\n\
         [derive(PartialEq)]\nexport enum Mode {\n\tOn,\n\tOff,\n}\n\n\
         export trait Describe {\n\tfun describe(self): str;\n}\n",
    ),
    (
        "shapes/src/extras.vl",
        "export fun helper(): i32 {\n\t2\n}\n",
    ),
    // A derive macro the app can reach only through its import: macro
    // expansion scopes a file's macros by its import statements
    // (`macros::scope_for`), so deleting the import strands the derive.
    (
        "shapes/src/derives.vl",
        "export macro fun Named(item: Item): Source {\n\t\
         source(\"fun named_marker(): i32 {\\n\\t7\\n}\\n\")\n}\n",
    ),
    (
        "shapes/src/ext.vl",
        "export impl i32 {\n\tfun doubled(self): i32 {\n\t\tself * 2\n\t}\n}\n",
    ),
];

const APP_MANIFEST: (&str, &str) = (
    "app/vilan.toml",
    "[package]\nname = \"app\"\n\n[package.dependencies]\nshapes = { path = \"../shapes\" }\n",
);

/// One fixture program per spelling, each a whole app file. The first word
/// of each name says which form it pins.
pub(crate) const DEPENDENCY_USES: &[(&str, &str)] = &[
    (
        "root_as_call_head",
        "import shapes;\n\nfun main() {\n\tprint(shapes::area());\n}\n",
    ),
    (
        "root_in_type_position",
        "import shapes;\n\nfun origin(): shapes::Point {\n\tshapes::Point::origin()\n}\n\n\
         fun main() {\n\tprint(origin().x);\n}\n",
    ),
    (
        "root_as_struct_literal_head",
        "import shapes;\n\nfun main() {\n\tlet point = shapes::Point { x = 3 };\n\tprint(point.x);\n}\n",
    ),
    (
        "root_in_a_pattern",
        "import shapes;\n\nfun on(mode: shapes::Mode): bool {\n\tmatch mode {\n\t\t\
         shapes::Mode::On => true,\n\t\tshapes::Mode::Off => false,\n\t}\n}\n\n\
         fun main() {\n\tprint(on(shapes::Mode::On));\n}\n",
    ),
    (
        "root_as_variant_path",
        "import shapes;\n\nfun main() {\n\tlet mode = shapes::Mode::Off;\n\t\
         print(mode == shapes::Mode::Off);\n}\n",
    ),
    (
        "root_through_an_alias",
        "import shapes as geometry;\n\nfun main() {\n\tprint(geometry::area());\n}\n",
    ),
    (
        "root_through_a_glob_reexport",
        "import shapes;\n\nfun main() {\n\tprint(shapes::helper());\n}\n",
    ),
    (
        "leaf_through_a_glob_reexport",
        "import shapes::helper;\n\nfun main() {\n\tprint(helper());\n}\n",
    ),
    (
        "leaf_as_a_call",
        "import shapes::area;\n\nfun main() {\n\tprint(area());\n}\n",
    ),
    (
        "leaf_in_type_position",
        "import shapes::Point;\n\nfun show(point: Point) {\n\tprint(point.x);\n}\n\n\
         fun main() {}\n",
    ),
    (
        "leaf_as_struct_literal_head",
        "import shapes::Point;\n\nfun main() {\n\tlet point = Point { x = 3 };\n\tprint(point.x);\n}\n",
    ),
    (
        "leaf_as_a_static_head",
        "import shapes::Point;\n\nfun main() {\n\tprint(Point::origin().x);\n}\n",
    ),
    (
        "leaf_in_a_pattern",
        "import shapes::Mode;\n\nfun on(mode: Mode): bool {\n\tmatch mode {\n\t\t\
         Mode::On => true,\n\t\tMode::Off => false,\n\t}\n}\n\n\
         fun main() {\n\tprint(on(Mode::On));\n}\n",
    ),
    (
        "leaf_as_a_variant",
        "import shapes::Mode::{ self, On };\n\nfun main() {\n\tlet mode: Mode = On;\n\t\
         print(mode == On);\n}\n",
    ),
    (
        "leaf_through_an_alias",
        "import shapes::area as size;\n\nfun main() {\n\tprint(size());\n}\n",
    ),
    (
        "leaf_as_a_trait_bound",
        "import shapes::Describe;\n\nfun say<T: Describe>(value: T): str {\n\tvalue.describe()\n}\n\n\
         fun main() {}\n",
    ),
    (
        "leaf_as_an_implemented_trait",
        "import shapes::Describe;\n\nstruct Name {\n\ttext: str,\n}\n\n\
         impl Name with Describe {\n\tfun describe(self): str {\n\t\tself.text\n\t}\n}\n\n\
         fun main() {\n\tprint(Name { text = \"a\" }.describe());\n}\n",
    ),
    (
        "module_whose_impl_a_method_reaches",
        "import shapes::ext;\n\nfun main() {\n\tlet two = 2;\n\tprint(two.doubled());\n}\n",
    ),
    (
        "module_as_a_qualified_head",
        "import shapes::ext;\n\nfun main() {\n\tprint(shapes_free());\n}\n\n\
         fun shapes_free(): i32 {\n\t3.doubled()\n}\n",
    ),
    (
        "leaf_as_a_dependency_derive",
        "import shapes::derives::Named;\n\n[derive(Named)]\nstruct Row {\n\tid: i32,\n}\n\n\
         fun main() {\n\tprint(named_marker());\n}\n",
    ),
    (
        "std_derive_names_the_import",
        "import std::json::Json;\n\n[derive(Json)]\nstruct Row {\n\tid: i32,\n}\n\n\
         fun main() {\n\tprint(Row { id = 1 }.id);\n}\n",
    ),
];

/// Analyses `source` as `app/src/main.vl` of an app depending on [`LIBRARY`].
fn analyze_dependency_use(source: &str) -> (PathBuf, Document) {
    let mut files: Vec<(&str, &str)> = vec![("app/src/main.vl", source), APP_MANIFEST];
    files.extend_from_slice(LIBRARY);
    analyze_workspace(&files)
}

#[test]
fn deleting_what_the_editor_fades_breaks_no_dependency_use() {
    let mut tally = Tally::default();
    for (form, source) in DEPENDENCY_USES {
        let (directory, _) = analyze_dependency_use("fun main() {}\n");
        let entry = directory.join("app/src/main.vl");
        let analyse = |buffer: &str| Document::analyze(buffer, &std_root(), &entry);
        differential(Path::new(form), source, &analyse, &mut tally);
        let _ = std::fs::remove_dir_all(&directory);
    }
    // Every fixture program is written to check: a form that does not is a
    // fixture bug, and the differential would skip it in silence.
    assert!(
        tally.not_clean.is_empty(),
        "every dependency-use fixture must check clean as written: {:?}",
        tally.not_clean
    );
    tally.assert_clean("dependency uses");
}
