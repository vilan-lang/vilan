//! B789: the editor's half of an `auto` fill that needs an import — the quick
//! fix carries the annotation AND the import in one action, and the on-save
//! action writes both; the file left behind analyzes clean of them.

use super::*;
use crate::document::tests::analyze_workspace;

/// `edits` applied to `text` from the last to the first.
fn apply(text: &str, mut edits: Vec<(Span, String)>) -> String {
    edits.sort_by_key(|(span, _)| std::cmp::Reverse((span.start, span.end)));
    let mut written = text.to_string();
    for (span, replacement) in edits {
        written.replace_range(span.start..span.end, &replacement);
    }
    written
}

const OWNER: &str = "import std::ui::{ column, row, text };\n\n\
     fun app(): auto {\n\tcolumn().child(toolbar()).child(text())\n}\n\n\
     fun toolbar(): auto {\n\trow()\n}\n\n\
     fun main() {\n\tlet _ = app();\n}\n";

/// The fill whose type needs an import is ONE quick fix with two edits —
/// the annotation and the import, merged into the existing `std::ui` group —
/// and never the annotation alone, which would not resolve.
#[test]
fn the_quick_fix_writes_the_annotation_and_its_import_in_one_action() {
    let (directory, document) = analyze_workspace(&[("main.vl", OWNER)]);
    let at = OWNER.find("auto {").unwrap() + 1;
    let fixes = document.live_auto_import_fixes(Span::from(at..at));
    assert_eq!(fixes.len(), 1, "{fixes:#?}");
    let (title, edits) = &fixes[0];
    assert_eq!(title, "Write `auto Column` and import `std::ui::Column`");
    assert_eq!(edits.len(), 2, "{edits:#?}");
    let written = apply(OWNER, edits.clone());
    assert!(
        written.starts_with(
            "import std::ui::{ Column, column, row, text };\n\nfun app(): auto Column {\n"
        ),
        "{written}"
    );
    let program = document.program.as_ref().expect("analyzed");
    assert!(
        !document
            .quickfixes(program, Span::from(at..at))
            .iter()
            .any(|fix| fix.title.starts_with("Write `auto")),
        "no single-edit rewrite that leaves the import out"
    );
    let _ = std::fs::remove_dir_all(&directory);
    let (second, rewritten) = analyze_workspace(&[("main.vl", &written)]);
    assert!(
        !rewritten
            .warnings
            .iter()
            .any(|warning| warning.msg.contains("`app`")),
        "`app`'s fill is done: {:?}",
        rewritten.warnings
    );
    let _ = std::fs::remove_dir_all(&second);
}

/// The on-save action writes every fill and every import they need — one
/// import per name however many fills want it — and the file it leaves has
/// nothing left for the action to write.
#[test]
fn the_on_save_action_writes_every_fill_and_its_imports() {
    let (directory, document) = analyze_workspace(&[("main.vl", OWNER)]);
    let edits = document.auto_fix_all();
    let written = apply(OWNER, edits);
    let _ = std::fs::remove_dir_all(&directory);
    assert!(
        written.starts_with(
            "import std::ui::{ Column, Row, column, row, text };\n\nfun app(): auto Column {\n"
        ),
        "{written}"
    );
    assert!(written.contains("fun toolbar(): auto Row {"), "{written}");
    let (second, rewritten) = analyze_workspace(&[("main.vl", &written)]);
    assert!(rewritten.auto_fix_all().is_empty(), "{written}");
    let _ = std::fs::remove_dir_all(&second);
}

/// A fill that needs no import keeps its ordinary single-edit quick fix, and
/// offers no import action.
#[test]
fn a_fill_without_an_import_keeps_its_single_edit_fix() {
    let text = "fun greeting(): auto {\n\t\"hi\"\n}\n\nfun main() {\n\tlet _ = greeting();\n}\n";
    let (directory, document) = analyze_workspace(&[("main.vl", text)]);
    let at = text.find("auto").unwrap() + 1;
    let program = document.program.as_ref().expect("analyzed");
    let titles: Vec<String> = document
        .quickfixes(program, Span::from(at..at))
        .into_iter()
        .map(|fix| fix.title)
        .collect();
    assert!(
        titles.contains(&"Write `auto str`".to_string()),
        "{titles:?}"
    );
    assert!(
        document
            .live_auto_import_fixes(Span::from(at..at))
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&directory);
}
