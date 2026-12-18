//! E379: the analyzer's record of which import leaves it USED
//! (`Program::import_uses`, `analyzer/import_uses.rs`).
//!
//! The editor's unused-import fade reads this table, so a form whose lookup
//! does not mark is a false fade and an Organize Imports that breaks a green
//! file. One pin per way a name reaches its import's binding; each asks the
//! table directly, at the leaf as the editor's leaf walk spells it.

use std::path::Path;

use vilan_core::analyzer::SourceId;
use vilan_core::{Platform, Program, Workspace, analyze_source};

use crate::support::std_spec;

/// Analyzes `source` as a one-file program and hands `read` the program, on
/// the big stack the pipeline needs.
fn analyzed<T: Send + 'static>(
    source: &str,
    read: impl FnOnce(&Program) -> T + Send + 'static,
) -> T {
    let source = source.to_string();
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let leaked: &'static str = Box::leak(source.into_boxed_str());
            let (program, errors) = analyze_source(
                leaked,
                &std_spec(),
                Path::new("."),
                Path::new("test.vl"),
                Some(Platform::default()),
                &Workspace::default(),
            );
            let errors: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
            assert!(
                errors.is_empty(),
                "the pin needs a clean program: {errors:?}"
            );
            read(&program.expect("the probe analyzes"))
        })
        .expect("spawn the probe thread")
        .join()
        .expect("the probe thread joins")
}

/// Whether the leaf spelled `leaf` — its first occurrence in `source`, which
/// every pin writes in its import list — is in the analyzer's used set.
fn leaf_is_used(source: &str, leaf: &str) -> bool {
    let start = source
        .find(leaf)
        .unwrap_or_else(|| panic!("`{leaf}` is not in the source"));
    let span = vilan_core::Span::new((), start..start + leaf.len());
    analyzed(source, move |program| {
        program.import_uses.used.contains(&(SourceId(0), span))
    })
}

#[test]
fn e379_a_module_import_used_as_a_path_head_is_used() {
    // The dependency root's shape (`lucide::search()`), with a module: the
    // head of a qualified call is answered by the import's binding.
    assert!(leaf_is_used(
        "import std::math;\n\nfun main() {\n\tprint(math::min(1, 2));\n}\n",
        "math",
    ));
}

#[test]
fn e379_a_module_import_used_as_a_type_path_head_is_used() {
    assert!(leaf_is_used(
        "import std::json;\n\nfun read(value: json::JsonValue) {}\n\nfun main() {}\n",
        "json",
    ));
}

#[test]
fn e379_a_type_import_used_in_a_type_position_is_used() {
    assert!(leaf_is_used(
        "import std::json::JsonValue;\n\nfun read(value: JsonValue) {}\n\nfun main() {}\n",
        "JsonValue",
    ));
}

#[test]
fn e379_a_function_import_called_is_used() {
    assert!(leaf_is_used(
        "import std::math::min;\n\nfun main() {\n\tprint(min(1, 2));\n}\n",
        "min",
    ));
}

#[test]
fn e379_a_struct_import_used_as_a_literal_head_is_used() {
    assert!(leaf_is_used(
        "import std::fetch::Header;\n\nfun main() {\n\tlet header = Header { name = \"a\", value = \"b\" };\n\t\
         print(header.name);\n}\n",
        "Header",
    ));
}

#[test]
fn e379_a_variant_import_used_in_a_pattern_is_used() {
    assert!(leaf_is_used(
        "import std::compare::Ordering::{ self, Less };\n\nfun low(order: Ordering): bool {\n\t\
         match order {\n\t\tLess => true,\n\t\t_ => false,\n\t}\n}\n\nfun main() {\n\tprint(low(Less));\n}\n",
        "Less",
    ));
}

#[test]
fn e379_an_alias_is_used_at_the_alias() {
    // E145: the alias's span is the leaf, and its uses are what mark it.
    assert!(leaf_is_used(
        "import std::math::min as smallest;\n\nfun main() {\n\tprint(smallest(1, 2));\n}\n",
        "smallest",
    ));
}

#[test]
fn e379_a_top_level_use_is_a_leaf_and_is_used() {
    // A top-level `use` is a leaf of the import list (the organizer prunes
    // it), so its binding marks exactly as an import's does.
    assert!(leaf_is_used(
        "import std::compare::Ordering;\nuse Ordering::{ Less };\n\n\
         fun main() {\n\tprint(Less == Ordering::Less);\n}\n",
        "Less",
    ));
}

#[test]
fn e379_a_trait_import_named_by_an_impl_clause_is_used() {
    // std's `impl Dp with Mul` shape: the clause's trait is a lookup.
    assert!(leaf_is_used(
        "import std::display::Display;\n\nstruct Name {\n\ttext: str,\n}\n\n\
         impl Name with Display {\n\tfun to_string(self): str {\n\t\tself.text\n\t}\n}\n\n\
         fun main() {\n\tprint(Name { text = \"a\" }.to_string());\n}\n",
        "Display",
    ));
}

#[test]
fn e379_an_unused_import_is_not_used() {
    assert!(!leaf_is_used(
        "import std::math::min;\n\nfun main() {\n\tprint(1);\n}\n",
        "min",
    ));
}

#[test]
fn e379_an_import_paths_own_segments_are_not_uses() {
    // kolt.local 004's under-pruning half: the `Ordering` segment of the
    // path resolves to what the `self` leaf binds, and is no use of it.
    let source = "import std::compare::Ordering::{ self, Less };\n\nfun main() {\n\tprint(1);\n}\n";
    let self_at = source.find("self").expect("the leaf");
    let less_at = source.find("Less").expect("the leaf");
    let (self_used, less_used) = analyzed(source, move |program| {
        let used = |start: usize, length: usize| {
            program.import_uses.used.contains(&(
                SourceId(0),
                vilan_core::Span::new((), start..start + length),
            ))
        };
        (used(self_at, 4), used(less_at, 4))
    });
    assert!(
        !self_used && !less_used,
        "self: {self_used}, Less: {less_used}"
    );
}

#[test]
fn e379_a_trait_imported_only_for_its_methods_is_used() {
    // B535 (the todo example's `error.debug()`): `Debug`'s method resolves
    // only because the import brings `debug.vl` in; the code never writes
    // the trait's name, and the leaf is used all the same.
    assert!(leaf_is_used(
        "import std::debug::Debug;\n\nfun main() {\n\tprint(\"a\".debug());\n}\n",
        "Debug",
    ));
}

#[test]
fn e379_an_extension_block_reach_is_not_a_leaf_use() {
    // The other side: `join` is an INHERENT block in `display.vl` over
    // `List`, which the import also brings in. That reach is E168's — the
    // editor narrows the statement to the selector the file needs — so the
    // analyzer does not mark the leaf for it.
    assert!(!leaf_is_used(
        "import std::display::Display;\n\nfun main() {\n\tprint([\"a\", \"b\"].join(\",\"));\n}\n",
        "Display",
    ));
}
