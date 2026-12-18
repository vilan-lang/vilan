//! The typed `vilan.toml` manifest: a declarative description of a *package* (an
//! app), a *library* (an importable, target-layered unit), or a *project* (a
//! workspace grouping members). Both the `vilan` CLI and the language server parse
//! a manifest through here, so the schema — and its validation — has a single
//! source of truth.
//!
//! P1 makes resolution fully declarative (no inference): a package names its
//! source `root` (default `src`) and `entry` (default `main.vl`, resolved against
//! the root) and its default `target`. The workspace (`[project]`) and dependency
//! schema parse here too, but resolving them across packages is later work — see
//! `proposal/project-model-p1.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::analyzer::{Layer, PackageSpec, Workspace};
use crate::git_dep::{GitDeps, GitRef, GitSource};
use crate::options::{BuildOptions, Preset};
use crate::target::{Backend, Platform, PlatformPattern};

/// A parsed `vilan.toml`. Exactly one of `[package]` (an app) / `[library]` (an
/// importable library) / `[project]` (a workspace) is present for a current-shape
/// manifest. A `[package]` may declare several build entries with
/// `[entry.<name>]` sections (proposal/platform-coloring.md §4.2) — the
/// single-package full-stack form.
#[derive(Debug, Default, Deserialize)]
pub struct Manifest {
    pub package: Option<Package>,
    pub library: Option<Library>,
    pub project: Option<Project>,
    pub build: Option<Build>,
    /// `[fmt]` — `vilan fmt`'s per-package knobs (E205).
    pub fmt: Option<Fmt>,
    /// `[macro]` — expansion budgets (macro-engine.md §5): `fuel` (interpreter
    /// steps per macro run, default 1_000_000) and `depth` (expansion fixpoint
    /// rounds, default 16).
    #[serde(rename = "macro", default)]
    pub macro_: Option<MacroSection>,
    /// `[lints]` — the opt-in warnings (E221): each key a lint, each value
    /// `"allow"` (the default) or `"warn"`.
    pub lints: Option<LintsSection>,
    /// `[check]` — what `vilan check` asks of the package beyond correctness
    /// (B570 S4): `auto = "off" | "exported" | "all"`.
    pub check: Option<CheckSection>,
    /// `[entry.<name>]` — the package's build entries, each with its own
    /// platform. Empty for the classic single-entry form.
    #[serde(rename = "entry", default)]
    pub entries: BTreeMap<String, EntryDecl>,
    /// The retired `[server]` form — parsed only so `validate` can point its
    /// users at `[entry.server]` instead of an unknown-key shrug.
    pub server: Option<EntrySection>,
    /// The retired `[client]` form (see `server`).
    pub client: Option<EntrySection>,
}

/// Every top-level section a `vilan.toml` may contain — the whitelist behind
/// the unknown-key warning, and the set any surface that *describes* the
/// manifest (the language server's completion, the editor's JSON schema) is
/// pinned against. `server` / `client` are here only so [`Manifest::validate`]
/// can point their users at the replacement; they are not valid content.
///
/// Read off [`Manifest`]'s own derive ([`serde_field_names`]), so a section
/// added to the struct is known here the day it is added (N215).
pub fn known_sections() -> &'static [&'static str] {
    serde_field_names::<Manifest>()
}

/// The top-level sections that are parsed only to be refused — never offered
/// as the near miss of an unknown key.
const RETIRED_SECTIONS: &[&str] = &["server", "client"];

/// The keys a struct's derived `Deserialize` reads, as the manifest spells
/// them (every `rename` applied), in declaration order.
///
/// This is how the unknown-key check (N215) knows a table's keys without a
/// second, hand-kept list that could drift from the struct: serde's derive
/// hands its field list to `Deserializer::deserialize_struct`, and this
/// deserializer does nothing but keep that argument. Every manifest table is a
/// plain derived struct (no `flatten`, which would hide its fields the same
/// way an untagged enum does — why [`DependencyTable`] is a struct of its own).
fn serde_field_names<T: serde::de::DeserializeOwned>() -> &'static [&'static str] {
    struct FieldNames<'out>(&'out mut &'static [&'static str]);
    impl<'de> serde::Deserializer<'de> for FieldNames<'_> {
        type Error = serde::de::value::Error;
        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("not a derived struct"))
        }
        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(serde::de::Error::custom("only the field names were wanted"))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }
    let mut fields: &'static [&'static str] = &[];
    // The `Err` is the point: the derive stops at the first thing it asks for.
    let _ = T::deserialize(FieldNames(&mut fields));
    fields
}

/// One table of the manifest whose keys are a closed set: where the set comes
/// from (a struct's derive), and which of its keys hold further tables. The
/// unknown-key walk (N215, [`unknown_key_warnings`]) and the listing other
/// surfaces are pinned against ([`known_tables`]) both read this one tree.
struct TableShape {
    keys: fn() -> &'static [&'static str],
    children: &'static [(&'static str, ChildShape)],
}

/// How a key of a [`TableShape`] holds further tables.
#[derive(Clone, Copy)]
enum ChildShape {
    /// `[parent.key]`: one table of this shape.
    Table(&'static TableShape),
    /// `[parent.key.<name>]`: a map whose keys are the USER's names — entry
    /// names, dependency names, layer names, never checked — each value a
    /// table of this shape (a value that is not a table, a bare dependency
    /// version string, has no keys to check).
    MapOf(&'static TableShape),
    /// `[[parent.key]]`: an array of tables of this shape.
    ArrayOf(&'static TableShape),
}

static DEPENDENCY_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<DependencyTable>,
    children: &[],
};
static PACKAGE_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<Package>,
    children: &[("dependencies", ChildShape::MapOf(&DEPENDENCY_SHAPE))],
};
static LAYER_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<LayerDecl>,
    children: &[],
};
static LIBRARY_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<Library>,
    children: &[
        ("layer", ChildShape::MapOf(&LAYER_SHAPE)),
        ("dependencies", ChildShape::MapOf(&DEPENDENCY_SHAPE)),
    ],
};
static PROJECT_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<Project>,
    children: &[("dependencies", ChildShape::MapOf(&DEPENDENCY_SHAPE))],
};
static ENTRY_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<EntryDecl>,
    children: &[],
};
static HOOK_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<HookDeclaration>,
    children: &[],
};
static BUILD_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<Build>,
    children: &[("hook", ChildShape::ArrayOf(&HOOK_SHAPE))],
};
static FMT_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<Fmt>,
    children: &[],
};
static MACRO_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<MacroSection>,
    children: &[],
};
// `[lints]` and `[check]` refuse an unknown key outright
// (`deny_unknown_fields`), so the walk never finds one there; they are in the
// tree so that [`known_tables`] lists every table.
static LINTS_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<LintsSection>,
    children: &[],
};
static CHECK_SHAPE: TableShape = TableShape {
    keys: serde_field_names::<CheckSection>,
    children: &[],
};
/// The whole file. The retired `[server]` / `[client]` sections are absent on
/// purpose: validation refuses them, so their keys are not worth checking.
static ROOT_SHAPE: TableShape = TableShape {
    keys: known_sections,
    children: &[
        ("package", ChildShape::Table(&PACKAGE_SHAPE)),
        ("library", ChildShape::Table(&LIBRARY_SHAPE)),
        ("project", ChildShape::Table(&PROJECT_SHAPE)),
        ("build", ChildShape::Table(&BUILD_SHAPE)),
        ("fmt", ChildShape::Table(&FMT_SHAPE)),
        ("macro", ChildShape::Table(&MACRO_SHAPE)),
        ("lints", ChildShape::Table(&LINTS_SHAPE)),
        ("check", ChildShape::Table(&CHECK_SHAPE)),
        ("entry", ChildShape::MapOf(&ENTRY_SHAPE)),
    ],
};

/// Every closed-key table of the manifest below the top level, as
/// `(header pattern, keys)`: the pattern spelled the way the language
/// server's listing spells it — `package`, `library.layer.*`, `entry.*`,
/// `build.hook`, `package.dependencies.*` — where `*` is a name the user
/// chooses. This is the set the listing and the editor's JSON schema are
/// pinned against (`vilan-lsp`'s `manifest_completion` tests), which is what
/// keeps those two from drifting from the structs (N215).
pub fn known_tables() -> Vec<(String, &'static [&'static str])> {
    fn walk(shape: &TableShape, prefix: &str, tables: &mut Vec<(String, &'static [&'static str])>) {
        for (key, child) in shape.children {
            let path = if prefix.is_empty() {
                key.to_string()
            } else {
                format!("{prefix}.{key}")
            };
            let (path, child) = match child {
                ChildShape::Table(child) | ChildShape::ArrayOf(child) => (path, *child),
                ChildShape::MapOf(child) => (format!("{path}.*"), *child),
            };
            tables.push((path.clone(), (child.keys)()));
            walk(child, &path, tables);
        }
    }
    let mut tables = Vec::new();
    walk(&ROOT_SHAPE, "", &mut tables);
    tables
}

/// N215: a warning per key, at any depth, that the table holding it does not
/// read — the forward-compatible half of a manifest (an older toolchain keeps
/// reading a newer file) made audible, so a typo is not a silent no-op. Each
/// names its table and the key, and the nearest known key when one is clearly
/// close ([`crate::closest_name::closest_name`]).
fn unknown_key_warnings(document: &toml::Table) -> Vec<String> {
    let mut warnings = Vec::new();
    let sections = known_sections();
    for key in document.keys() {
        if sections.contains(&key.as_str()) {
            continue;
        }
        let suggestable = sections
            .iter()
            .copied()
            .filter(|section| !RETIRED_SECTIONS.contains(section));
        warnings.push(format!(
            "unknown `vilan.toml` key `{key}` (ignored){}",
            did_you_mean(key, suggestable)
        ));
    }
    check_children(&ROOT_SHAPE, document, "", &mut warnings);
    warnings
}

/// `; did you mean `x`?`, or nothing when no known key is clearly close.
fn did_you_mean<'a>(key: &str, known: impl IntoIterator<Item = &'a str>) -> String {
    crate::closest_name::closest_name(key, known)
        .map(|nearest| format!("; did you mean `{nearest}`?"))
        .unwrap_or_default()
}

/// The unknown keys of one table (`label` names it in the message: `` `[package]` ``),
/// then of the tables below it. `path` is its dotted header (`package`).
fn check_table(
    shape: &TableShape,
    table: &toml::Table,
    label: &str,
    path: &str,
    warnings: &mut Vec<String>,
) {
    let known = (shape.keys)();
    for key in table.keys() {
        if !known.contains(&key.as_str()) {
            warnings.push(format!(
                "{label} has no key `{key}` (ignored){}",
                did_you_mean(key, known.iter().copied())
            ));
        }
    }
    check_children(shape, table, path, warnings);
}

fn check_children(shape: &TableShape, table: &toml::Table, path: &str, warnings: &mut Vec<String>) {
    for (key, child) in shape.children {
        let Some(value) = table.get(*key) else {
            continue;
        };
        let path = if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        };
        match child {
            ChildShape::Table(child) => {
                if let Some(inner) = value.as_table() {
                    check_table(child, inner, &format!("`[{path}]`"), &path, warnings);
                }
            }
            ChildShape::MapOf(child) => {
                let Some(map) = value.as_table() else {
                    continue;
                };
                for (name, entry) in map {
                    if let Some(inner) = entry.as_table() {
                        let path = format!("{path}.{name}");
                        check_table(child, inner, &format!("`[{path}]`"), &path, warnings);
                    }
                }
            }
            ChildShape::ArrayOf(child) => {
                let Some(array) = value.as_array() else {
                    continue;
                };
                for (index, element) in array.iter().enumerate() {
                    let Some(inner) = element.as_table() else {
                        continue;
                    };
                    // An array element has no name of its own; a hook's
                    // `name` is the one its author wrote, so it is the label.
                    let label = match inner.get("name").and_then(toml::Value::as_str) {
                        Some(name) => format!("`[[{path}]]` named `{name}`"),
                        None => format!("`[[{path}]]` number {}", index + 1),
                    };
                    check_table(child, inner, &label, &path, warnings);
                }
            }
        }
    }
}

/// The `[lints]` section as written (E221): the warnings a package asks for
/// that the compiler does not raise by default. Every key is optional and
/// means `"allow"` when absent.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintsSection {
    /// `internal_use` — warn at every use of an `[internal("reason")]` item
    /// outside the module that declares it. The label on its own is only for
    /// the editor (it hides, dims and explains); a package that wants the
    /// terminal to say so too asks here.
    pub internal_use: Option<LintLevel>,
}

/// What a lint does when it applies.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LintLevel {
    /// Nothing — the default for every lint.
    #[default]
    Allow,
    /// A non-fatal warning at each site.
    Warn,
}

/// The resolved `[lints]` of the ENTRY package (E221), every key defaulted —
/// what the analysis carries (`Workspace::lints`, then `Program::lints`) so
/// the pass that reads it needs no manifest.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Lints {
    pub internal_use: LintLevel,
}

impl Lints {
    /// The section as written, every absent key at its default.
    pub fn from_section(section: Option<&LintsSection>) -> Lints {
        Lints {
            internal_use: section
                .and_then(|section| section.internal_use)
                .unwrap_or_default(),
        }
    }
}

/// The `[check]` section as written (B570 S4, `auto-annotations.md` §8).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSection {
    /// `auto` — which inferred types `vilan check` asks to be written as
    /// `auto` annotations (a warning each, the annotation its fix).
    pub auto: Option<AutoOptIn>,
}

/// B570 S4: which items' inferred types a package asks to see written as
/// `auto` (Q6 RULED for "exported").
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoOptIn {
    /// Nothing — the default.
    #[default]
    Off,
    /// The returns and module bindings reachable from outside their module:
    /// `export`-marked, everything in an `export *;` (or unmarked) file, and
    /// the inherent methods of an exported type. Void returns are skipped.
    Exported,
    /// Every return and module binding.
    All,
}

/// The resolved `[check]` of the ENTRY package (B570 S4), every key
/// defaulted — carried on [`crate::analyzer::Workspace`] like `[lints]`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CheckOptions {
    pub auto: AutoOptIn,
}

impl CheckOptions {
    /// The section as written, every absent key at its default.
    pub fn from_section(section: Option<&CheckSection>) -> CheckOptions {
        CheckOptions {
            auto: section.and_then(|section| section.auto).unwrap_or_default(),
        }
    }
}

/// The `[fmt]` section: `vilan fmt`'s per-package knobs (E205, E215).
///
/// Still not a knob for CODE. The formatter has one canonical layout and a
/// code-width knob would fork the shape of every file in every project. What
/// belongs here is the pair that cannot be settled globally, and both are
/// about PROSE: whether the formatter may rewrite the author's comments at
/// all, and — once it may — how wide the author writes them.
#[derive(Debug, Default, Deserialize)]
pub struct Fmt {
    /// Re-fill a paragraph of `//` / `///` lines to the comment width, the way
    /// the printer already lays out code. Default OFF for one release (E205's
    /// R8): rewrapping somebody's comments is the one thing the formatter does
    /// that no token comparison can check, so it is asked for rather than
    /// arriving with an upgrade.
    #[serde(rename = "wrap_comments")]
    pub wrap_comments: Option<bool>,
    /// The column budget a comment paragraph is re-filled to (E215's R1).
    /// Default: the code width, which is what E205 shipped and what a package
    /// that says nothing keeps.
    ///
    /// It is a SEPARATE width from the code's because prose is not code: std's
    /// own comments are written to ~84 columns, so re-filling them to the code
    /// width moved 6,719 lines to a width nobody had chosen. A package that
    /// writes narrower prose than it writes code says so here, once.
    #[serde(rename = "comment_width")]
    pub comment_width: Option<usize>,
}

/// The `[macro]` section: per-package expansion budgets.
#[derive(Debug, Default, Deserialize)]
pub struct MacroSection {
    pub fuel: Option<u64>,
    pub depth: Option<u32>,
}

/// A package: a buildable, importable unit.
#[derive(Debug, Deserialize)]
pub struct Package {
    /// How other packages import this one (P2). Required; a valid identifier.
    pub name: Option<String>,
    pub description: Option<String>,
    /// The package's source root, relative to the manifest. Default `src`.
    pub root: Option<PathBuf>,
    /// Where this package's **generated** sources live, relative to the manifest
    /// (`build-hooks.md` §12). Absent by default, which is exactly today's
    /// behavior. Its one shipped consumer is the formatter: `vilan fmt` leaves
    /// everything under it byte-identical, which is what keeps a `[[build.hook]]`
    /// that generates a `.vl` module from re-staling on every format (§12.1).
    ///
    /// Declared here, beside `root`, because it is a fact about the package's
    /// source *layout* — the same kind of fact `root` is — and not about which
    /// hooks happen to exist. §12.2 weighs the alternative (hanging it on the
    /// hook that generates) and records why it loses.
    pub generated: Option<PathBuf>,
    /// The `build`/`run` entry, resolved against `root`. Default `main.vl`.
    pub entry: Option<PathBuf>,
    /// The default build platform (`node` / `deno` / `bun` / `browser` / `none`).
    /// Default `node`.
    pub target: Option<String>,
    /// Route-chunk emission for the single-entry shape — the same key
    /// `[entry.<name>] split` carries, since `[package] target = "browser"`
    /// declares a browser entry just as an entry section does
    /// (`bundle-splitting.md` §4).
    pub split: Option<bool>,
    /// Which `[entry.<name>]` `vilan run` executes when the package declares
    /// several node entries (A15's follow-up). `--entry` still overrides it.
    #[serde(rename = "default-entry")]
    pub default_entry: Option<String>,
    /// Which emitter `vilan build` / `vilan run` use for this package when no
    /// `--backend` flag says (F190): `"js"` (the default) or `"rust"`, the
    /// native backend. The flag, when given, overrides it either way. It is a
    /// fact about the PACKAGE, so a file of the package addressed by path
    /// takes it too; a workspace leg never does — the native backend builds
    /// one entry, and its refusal of a workspace names this key.
    pub backend: Option<String>,
    /// The package's ambient scope — the module whose exports are in scope in
    /// every one of this package's files with no `import` (`prelude.md` §6).
    /// Absent means [`DEFAULT_PRELUDE`]. See [`PreludeDecl`].
    pub prelude: Option<PreludeDecl>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
}

/// A declared `prelude` value: a module path, or the boolean `false`
/// (`prelude.md` §6.2 determination 2). Untagged, because toml offers no other
/// way to accept a string *or* a bool in one key — which is also why
/// `prelude = true` has to be refused in validation rather than by the type.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum PreludeDecl {
    Path(String),
    Off(bool),
}

/// The module path a package with no `prelude` key resolves under: std's base
/// prelude, the seven names of `prelude.md` §5.1.
pub const DEFAULT_PRELUDE: &str = "std::prelude";

/// std's web prelude (`prelude.md` §5.3) — named here only so the diagnostics
/// that steer toward it cannot drift from the module that implements it.
pub const WEB_PRELUDE: &str = "std::web::prelude";

/// A package's *resolved* ambient scope, after the key's default is applied.
/// The compiler sees this, never [`PreludeDecl`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreludeSpec {
    /// The module whose exports are this package's ambient names.
    Module(String),
    /// `prelude = false`: no ambient names beyond the §4.7 primitives.
    Off,
}

impl Default for PreludeSpec {
    /// The omitted-key answer: std's base prelude (§6.2 determination 3).
    fn default() -> Self {
        PreludeSpec::Module(DEFAULT_PRELUDE.to_string())
    }
}

impl PreludeSpec {
    /// The declared module path, or `None` for `prelude = false`.
    pub fn module_path(&self) -> Option<&str> {
        match self {
            PreludeSpec::Module(path) => Some(path),
            PreludeSpec::Off => None,
        }
    }
}

/// Applies the omitted-means-default rule of `prelude.md` §6.2 determination 3.
/// A `true` value cannot reach here cleanly — validation refuses it — so it is
/// read as the default rather than panicking a build that already has an error.
fn prelude_spec(declared: Option<&PreludeDecl>) -> PreludeSpec {
    match declared {
        None => PreludeSpec::Module(DEFAULT_PRELUDE.to_string()),
        Some(PreludeDecl::Path(path)) => PreludeSpec::Module(path.clone()),
        Some(PreludeDecl::Off(false)) => PreludeSpec::Off,
        Some(PreludeDecl::Off(true)) => PreludeSpec::Module(DEFAULT_PRELUDE.to_string()),
    }
}

/// A library: an importable unit with a public surface (`lib.vl`) and no app
/// baggage — no `entry`, no single host `target`. It serves every platform by
/// **layering** its source: a base `root` (shared) plus `[library.layer.<name>]`
/// overlays that each declare the platforms they serve (a module there shadows the
/// base for those platforms). See `proposal/platform-model.md`.
#[derive(Debug, Deserialize)]
pub struct Library {
    /// How dependents import this library. Required; a valid identifier.
    pub name: Option<String>,
    /// The library's own version, `"MAJOR.MINOR.PATCH"` (`local-registry.md`
    /// R2). Optional in general, required to enter the local registry, whose
    /// directories are named by it and whose requirements are prefixes of it.
    pub version: Option<String>,
    pub description: Option<String>,
    /// The base (shared) source root, relative to the manifest. Default `src`.
    pub root: Option<PathBuf>,
    /// Where this library's generated sources live — `[package] generated`'s
    /// twin, with the same meaning and the same rules (`build-hooks.md` §12).
    /// A library declares a `root` for the same reason a package does, and it
    /// meets the same fmt↔hook loop in its own checkout, so the key belongs on
    /// both sections and on neither `[project]` (which declares members, not
    /// sources).
    pub generated: Option<PathBuf>,
    /// The library's ambient scope — `[package] prelude`'s twin, with the same
    /// meaning and the same rules (`prelude.md` §6.2 determination 1). The key
    /// belongs on both sections because std, which must state
    /// `prelude = false`, is a `[library]` and not a `[package]`.
    pub prelude: Option<PreludeDecl>,
    /// Overlay layers, keyed by layer name (`process`, `browser`, …).
    #[serde(default)]
    pub layer: BTreeMap<String, LayerDecl>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
}

/// One `[library.layer.<name>]`: a source root plus the platform patterns it serves.
#[derive(Debug, Deserialize)]
pub struct LayerDecl {
    /// The layer's source root, relative to the manifest. Defaults to `src/<name>`.
    pub root: Option<PathBuf>,
    /// The platforms this layer serves: `node` / `node:24` / `node:*` / `deno` /
    /// `bun` / `browser`, or a family (`@process`). At least one.
    #[serde(default)]
    pub platform: Vec<String>,
}

impl Library {
    /// The base source root (default `src`).
    pub fn base_root(&self) -> &Path {
        self.root.as_deref().unwrap_or(Path::new("src"))
    }

    /// The resolved ambient scope (`prelude.md` §6.2).
    pub fn prelude(&self) -> PreludeSpec {
        prelude_spec(self.prelude.as_ref())
    }
}

/// A workspace root: a set of member packages plus dependencies they inherit.
#[derive(Debug, Default, Deserialize)]
pub struct Project {
    #[serde(default)]
    pub packages: Vec<PathBuf>,
    /// Which member `vilan run` executes when the workspace has several node
    /// packages (A15's follow-up) — the member's `[package] name`. `--entry`
    /// still overrides it.
    #[serde(rename = "default-entry")]
    pub default_entry: Option<String>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
}

/// One `[entry.<name>]`: a build entry of a multi-entry package. The name
/// labels its `dist/<name>.js` output.
#[derive(Debug, Default, Deserialize)]
pub struct EntryDecl {
    /// The entry file, resolved against the package `root` (like
    /// `[package] entry`). Default `<name>.vl`.
    pub path: Option<PathBuf>,
    /// The entry's build platform (`node` / `deno` / `bun` / `browser`).
    /// Default `node`.
    pub target: Option<String>,
    /// Emit this entry as an eager bundle plus one lazily-imported file per
    /// route chunk (`bundle-splitting.md` §4). Browser entries only; default
    /// `false`, and single-file emission stays the default mode forever.
    pub split: Option<bool>,
}

impl EntryDecl {
    /// The entry file relative to the package root (default `<name>.vl`).
    pub fn path(&self, name: &str) -> PathBuf {
        self.path
            .clone()
            .unwrap_or_else(|| PathBuf::from(format!("{name}.vl")))
    }

    /// The declared platform, if any (validated by [`Manifest::validate`]).
    pub fn resolved_target(&self) -> Option<Platform> {
        self.target.as_deref().and_then(|t| Platform::parse(t).ok())
    }

    /// Whether this entry asked for route-chunk emission (default `false`).
    pub fn splits(&self) -> bool {
        self.split.unwrap_or(false)
    }
}

/// A retired `[server]` / `[client]` section — kept parseable only so the
/// migration error in [`Manifest::validate`] can name the replacement.
#[derive(Debug, Deserialize)]
pub struct EntrySection {
    pub entry: Option<PathBuf>,
}

/// A dependency: either a bare version string (`dep = "1.2"`, a registry
/// dependency) or the table form (`{ version, registry, path, git, tag, rev }`).
/// A `path` makes it a local *path dependency*, a `git` a *git dependency*
/// (proposal `distribution.md` §5); `project = true` *inherits* the workspace
/// root's declaration (§5's rider); a `version` with none of them is a
/// *registry dependency*, resolved against the local registry
/// (`local-registry.md`, [`crate::registry`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Dependency {
    Version(String),
    Detailed(DependencyTable),
}

/// The table form of a dependency declaration (`{ path = "../common" }`, or a
/// `[package.dependencies.<name>]` table). A struct of its own, rather than
/// fields on [`Dependency::Detailed`], so its key set can be read off the
/// derive like every other table's ([`known_tables`], N215): an untagged
/// enum's variant hides its fields from that reading.
#[derive(Debug, Clone, Deserialize)]
pub struct DependencyTable {
    pub version: Option<String>,
    pub registry: Option<String>,
    pub path: Option<PathBuf>,
    /// The repository URL of a git dependency.
    pub git: Option<String>,
    /// The tag it pins (exactly one of `tag` / `rev`).
    pub tag: Option<String>,
    /// The commit SHA it pins (exactly one of `tag` / `rev`).
    pub rev: Option<String>,
    /// Parsed only to reject it: a branch moves, so it cannot pin anything
    /// (the error steers to `tag`/`rev`).
    pub branch: Option<String>,
    /// `project = true`: take this dependency's whole declaration from the
    /// enclosing workspace root's `[project.dependencies]`. Opt-in, per
    /// member, per dependency — never automatic (see [`enclosing_project`]).
    pub project: Option<bool>,
    /// `build-hooks = true` — **tier 2's opt-in** (`build-trust.md` §3,
    /// specified by `build-hooks.md` §8's S2 under the owner's Q6 ruling
    /// of 2026-08-28: tier 2's threshold is the git dependency, i.e. now).
    ///
    /// It grants this one dependency permission to run *its* `[build]`
    /// hooks with your privileges. It satisfies §3's three properties by
    /// construction: it is **per dependency** (there is no project-wide
    /// spelling), it is **recorded in the manifest** (a word on the line a
    /// reviewer already reads when a dependency changes, which a revert
    /// undoes), and **absent means no**.
    ///
    /// It lives on the dependency's own declaration rather than in a
    /// grant table of its own for two reasons that are properties, not
    /// taste: you cannot grant what you do not declare, so no grant can
    /// name a package that is not there; and removing the dependency
    /// removes the grant, so a grant can never outlive its subject.
    ///
    /// **Nothing honors it yet, deliberately.** Every dependency hook is
    /// refused in this slice, opted in or not; the point of shipping the
    /// key now is that the syntax is fixed and reviewable *before*
    /// anything can cross it, and a registry inherits a spelling that
    /// already exists rather than minting one under pressure
    /// (`build-hooks.md` §4.2). `false` is accepted and means exactly what
    /// absence means — a considered "no" is worth being able to write down.
    #[serde(rename = "build-hooks")]
    pub build_hooks: Option<bool>,
}

/// What a dependency resolves against — the four kinds [`Dependency::source`]
/// distinguishes once, for both validation and resolution.
pub enum DependencySource<'declaration> {
    /// A local directory, relative to the declaring manifest.
    ///
    /// **Deliberately not containment-checked, and this is the decision, not an
    /// oversight (E95).** `[entry.<name>] path` is refused when it is absolute
    /// or carries `..`; a dependency `path` is not, and the asymmetry is on
    /// purpose. An entry path names a file *inside the package being built* —
    /// it is resolved against `root` and its name becomes `dist/<name>.js`, so
    /// climbing out of the package is meaningless there and the guard is a
    /// well-formedness rule, not a security boundary. A dependency path names
    /// *another package*, and pointing outside the declaring directory is the
    /// whole point of the form: `common = { path = "../common" }` is what
    /// every workspace, every monorepo, and this repo's own
    /// `examples/fullstack` legs are spelled as. A `..` guard here would refuse
    /// the correct spelling of the common case.
    ///
    /// The security argument for adding one anyway does not survive the ruled
    /// trust model (`proposal/build-trust.md` §2, RULED 2026-08-26): the
    /// manifest is the developer's own file, and building a project already
    /// runs its `[build] run` hooks with the developer's full privileges, no
    /// sandbox and no prompt. Against a manifest that can execute arbitrary
    /// shell, a rule about which *directory* it may name reads a package it was
    /// free to run code from anyway — it buys nothing and, worse, advertises a
    /// containment property the trust model explicitly declines to offer.
    /// Tier 1 is trusted; the tier that is not is dependency-authored build
    /// code (§3), whose enforcement point is ~~the registry (D5)~~ **the
    /// `build-hooks` key on this declaration's own table** — the threshold
    /// moved to the git dependency, i.e. now, on the owner's Q6 ruling of
    /// 2026-08-28 (`build-hooks.md` §4.2). Still not this path: a grant is a
    /// word the declaring manifest writes, not a shape the directory has.
    Path(&'declaration Path),
    /// One immutable point of one repository, materialized into the git cache
    /// and then treated exactly like a path dependency.
    Git(GitSource),
    /// `project = true` — whatever the enclosing `[project.dependencies]` says
    /// this name is, resolved against the *project root* (the manifest that
    /// declares it), not the member's directory.
    Inherited,
    /// A version requirement against the local registry (`lucide = "0.1"`
    /// or `{ version = "0.1" }`): a prefix, the highest match winning, after
    /// which it is a path dependency like the other two (`local-registry.md`
    /// §3.3–§3.4). The text is kept for messages, which quote the declaration.
    Registry {
        text: &'declaration str,
        requirement: crate::registry::Requirement,
    },
}

impl Dependency {
    /// The local path, if this is a path dependency.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Dependency::Detailed(DependencyTable {
                path: Some(path), ..
            }) => Some(path),
            _ => None,
        }
    }

    /// Whether this declaration carries tier 2's opt-in (`build-hooks = true`).
    /// Absent — and a bare version string, which has nowhere to write it — is
    /// no (`build-trust.md` §3).
    pub fn grants_build_hooks(&self) -> bool {
        matches!(
            self,
            Dependency::Detailed(DependencyTable {
                build_hooks: Some(true),
                ..
            })
        )
    }

    /// What this dependency resolves against, or the reason its declaration is
    /// not a dependency at all. One place decides, so `validate` and
    /// `resolve_dependency_edges` can never disagree about a manifest.
    ///
    /// The messages name the mistake and the fix; the caller prefixes them with
    /// the dependency's name (the manifest keys are per-dependency).
    pub fn source(&self) -> Result<DependencySource<'_>, String> {
        let DependencyTable {
            version,
            registry,
            path,
            git,
            tag,
            rev,
            branch,
            project,
            build_hooks,
        } = match self {
            // A bare version string: `lucide = "0.1"`.
            Dependency::Version(text) => return registry_source(text),
            Dependency::Detailed(table) => table,
        };
        // Inheritance is decided FIRST: `{ project = true, path = "…" }` is a
        // contradiction about where the dependency comes from, and saying so
        // beats diagnosing the leftover key as if it stood alone.
        if let Some(project) = project {
            if !project {
                return Err(
                    "sets `project = false`: a dependency either inherits the workspace \
                     root's declaration (`project = true`) or declares its own source; \
                     drop the key to declare your own"
                        .to_string(),
                );
            }
            for (key, present) in [
                ("version", version.is_some()),
                ("registry", registry.is_some()),
                ("path", path.is_some()),
                ("git", git.is_some()),
                ("tag", tag.is_some()),
                ("rev", rev.is_some()),
                ("branch", branch.is_some()),
                // Trust travels with the declaration, like everything else an
                // inherited dependency takes wholesale: the grant belongs in
                // the `[project.dependencies]` line that says where the
                // dependency comes from, so one review sees both facts about
                // it at once (`build-trust.md` §3's "recorded in the
                // manifest").
                ("build-hooks", build_hooks.is_some()),
            ] {
                if present {
                    return Err(format!(
                        "sets `project = true` alongside `{key}`: an inherited dependency \
                         takes its WHOLE declaration from `[project.dependencies]`, so drop \
                         `{key}` (or drop `project = true` and declare it here)"
                    ));
                }
            }
            return Ok(DependencySource::Inherited);
        }
        let Some(url) = git else {
            // A git key without `git` is a declaration that does nothing — the
            // one thing a manifest error is for.
            for (key, value) in [("tag", tag), ("rev", rev), ("branch", branch)] {
                if value.is_some() {
                    return Err(format!(
                        "declares `{key}` without `git`: `{key}` only means something on a \
                         git dependency, so add `git = \"<repository url>\"` or drop `{key}`"
                    ));
                }
            }
            if let Some(path) = path {
                return Ok(DependencySource::Path(path));
            }
            // Named and remote registries are not this design
            // (`local-registry.md` §3.3): the key stays parsed so the refusal
            // can say so, rather than an unknown-key shrug.
            if let Some(named) = registry {
                return Err(format!(
                    "names the registry `{named}`, and there is only the local one; drop \
                     `registry` to take it from the local registry by its `version`"
                ));
            }
            return match version {
                Some(text) => registry_source(text),
                None => Err(
                    "declares no source: give it a version (`= \"0.1\"`), a `path`, or a \
                     `git` repository"
                        .to_string(),
                ),
            };
        };
        if path.is_some() {
            return Err(
                "sets both `git` and `path`: a dependency is either a local directory \
                 or a repository checkout, not both"
                    .to_string(),
            );
        }
        if version.is_some() || registry.is_some() {
            return Err(
                "sets `version`/`registry` alongside `git`: a git dependency is pinned by \
                 its `tag`/`rev`; there is no version resolution to take part in"
                    .to_string(),
            );
        }
        if let Some(branch) = branch {
            return Err(format!(
                "pins the branch `{branch}`: a branch moves, so it cannot pin anything; \
                 use `tag = \"v1.2.0\"` for a release or `rev = \"<commit sha>\"` for an \
                 exact commit"
            ));
        }
        if !crate::git_dep::is_usable_url(url) {
            return Err(format!(
                "has `git = \"{url}\"`, which is not a repository URL (it cannot be empty \
                 or start with `-`)"
            ));
        }
        let reference = match (tag, rev) {
            (Some(tag), None) => {
                if !crate::git_dep::is_usable_tag(tag) {
                    return Err(format!(
                        "has `tag = \"{tag}\"`, which is not a usable git tag name (no \
                         leading `-`, no whitespace, none of `~^:?*[\\`)"
                    ));
                }
                GitRef::Tag(tag.clone())
            }
            (None, Some(rev)) => {
                if !crate::git_dep::is_commit_sha(rev) {
                    return Err(format!(
                        "has `rev = \"{rev}\"`, which is not a commit SHA (7 to 40 \
                         hexadecimal digits); a branch or tag name goes in `tag`"
                    ));
                }
                GitRef::Rev(rev.clone())
            }
            (Some(_), Some(_)) => {
                return Err(
                    "sets both `tag` and `rev`: a git dependency pins exactly one point, \
                     so pick the release (`tag`) or the commit (`rev`)"
                        .to_string(),
                );
            }
            (None, None) => {
                return Err(
                    "has a `git` URL but no point to pin; add `tag = \"v1.2.0\"` or \
                     `rev = \"<commit sha>\"` (there are no version ranges to fall back on)"
                        .to_string(),
                );
            }
        };
        Ok(DependencySource::Git(GitSource {
            url: url.clone(),
            reference,
        }))
    }
}

/// A registry dependency's source, or the reason its requirement is not one —
/// shared by the bare-string and the table spelling, which mean the same.
fn registry_source(text: &str) -> Result<DependencySource<'_>, String> {
    match crate::registry::Requirement::parse(text) {
        Some(requirement) => Ok(DependencySource::Registry { text, requirement }),
        None => Err(format!(
            "has the version requirement `{text}`, which is not a version prefix: write \
             `\"1\"`, `\"1.2\"`, `\"1.2.3\"` or `\"*\"` (the highest match wins; there are \
             no ranges)"
        )),
    }
}

/// One value or a list of them — the manifest's "write one bare, or several in
/// a list" shape. `[build] run` (A9) spells its commands this way, and
/// `[[build.hook]]`'s `run` / `inputs` / `outputs` reuse it so the three keys
/// share one vocabulary rather than each inventing its own
/// (`build-hooks.md` §2.3).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum StringList {
    One(String),
    Many(Vec<String>),
}

impl StringList {
    /// The declared values, in order.
    pub fn values(&self) -> &[String] {
        match self {
            StringList::One(value) => std::slice::from_ref(value),
            StringList::Many(values) => values,
        }
    }
}

/// A named `[[build.hook]]` — the table form of a build hook
/// (`build-hooks.md` §2.3), which exists so a hook has somewhere to hang the
/// facts the staleness predicate needs. `run = [...]` keeps working exactly as
/// it did and stays the "every build" default; a hook here that declares
/// `inputs` and/or `outputs` is *skipped* while none of them has moved (§3.1).
///
/// `name` is required, because it is what every message and every stamp entry
/// keys on: a hook the build reports on has to be nameable by the reader.
#[derive(Debug, Clone, Deserialize)]
pub struct HookDeclaration {
    /// The hook's name — required, unique within the manifest.
    pub name: Option<String>,
    /// The command(s) this hook runs, in order.
    pub run: Option<StringList>,
    /// The files (or directories) the hook READS. A declared input that is
    /// missing is recorded as missing, so its *appearance* invalidates (§3.1).
    pub inputs: Option<StringList>,
    /// The files (or directories) the hook WRITES. A missing or hand-edited
    /// output re-runs the hook.
    pub outputs: Option<StringList>,
}

impl HookDeclaration {
    /// The hook's command(s), in declaration order. Empty when `run` is absent
    /// (which [`Manifest::validate`] refuses).
    pub fn commands(&self) -> &[String] {
        self.run
            .as_ref()
            .map(StringList::values)
            .unwrap_or_default()
    }

    /// The declared inputs, in declaration order.
    pub fn inputs(&self) -> &[String] {
        self.inputs
            .as_ref()
            .map(StringList::values)
            .unwrap_or_default()
    }

    /// The declared outputs, in declaration order.
    pub fn outputs(&self) -> &[String] {
        self.outputs
            .as_ref()
            .map(StringList::values)
            .unwrap_or_default()
    }
}

/// The `[build]` section: the code-generation knobs, deserialized before
/// resolving against a preset (see [`Manifest::build_options`]), plus the `run`
/// hooks and the named `[[build.hook]]` tables beside them.
#[derive(Debug, Default, Deserialize)]
pub struct Build {
    /// Commands to run before each build (A9). See [`Manifest::build_hooks`].
    pub run: Option<StringList>,
    /// `[[build.hook]]` — named hooks with declared inputs and outputs, which
    /// is what makes them skippable (`build-hooks.md` §3). They run *after*
    /// every `run = [...]` command, in declaration order.
    #[serde(rename = "hook", default)]
    pub hooks: Vec<HookDeclaration>,
    pub preset: Option<String>,
    pub indent: Option<bool>,
    pub spaces: Option<bool>,
    #[serde(rename = "readable-names")]
    pub readable_names: Option<bool>,
    #[serde(rename = "debug-names")]
    pub debug_names: Option<bool>,
    /// The `const` inference sweep (const-eval.md §9.4) — on under `release`,
    /// off under `debug`, overridable here like every other knob.
    #[serde(rename = "infer-const")]
    pub infer_const: Option<bool>,
    /// What `dbg(..)` does in this build (debugging.md Q4): `"keep"` prints,
    /// `"strip"` drops the printing. Unset, the preset decides: `debug`
    /// prints, `release` refuses the build.
    pub dbg: Option<String>,
    /// Write a source map beside the emitted JavaScript (debugging.md Q9,
    /// E257 S5): on under `debug`, off under `release`.
    #[serde(rename = "source-maps")]
    pub source_maps: Option<bool>,
}

impl Package {
    /// The source root (default `src`).
    pub fn root(&self) -> &Path {
        self.root.as_deref().unwrap_or(Path::new("src"))
    }

    /// The entry file name, relative to the root (default `main.vl`).
    pub fn entry(&self) -> &Path {
        self.entry.as_deref().unwrap_or(Path::new("main.vl"))
    }

    /// The declared platform, if any (validated by [`Manifest::validate`]).
    pub fn resolved_target(&self) -> Option<Platform> {
        self.target.as_deref().and_then(|t| Platform::parse(t).ok())
    }

    /// Whether this package's single entry asked for route-chunk emission
    /// (default `false`).
    pub fn splits(&self) -> bool {
        self.split.unwrap_or(false)
    }

    /// The resolved ambient scope (`prelude.md` §6.2).
    pub fn prelude(&self) -> PreludeSpec {
        prelude_spec(self.prelude.as_ref())
    }

    /// The declared backend, if any (validated by [`Manifest::validate`]).
    /// `None` is "the package does not say", which the CLI reads as `js`.
    pub fn resolved_backend(&self) -> Option<Backend> {
        self.backend
            .as_deref()
            .and_then(|name| Backend::parse(name).ok())
    }
}

/// A154: the path that replaced a `prelude` value naming a std module that
/// moved under a namespace — `"std::web"` (the web prelude's old path) becomes
/// `"std::web::prelude"`, `"std::style::prelude"` becomes
/// `"std::web::style::prelude"` — as `(old segment, new path below std, the
/// whole rewritten value)`. `None` for any path that did not move. `std::web`
/// is a namespace now, so only the bare two-segment `"std::web"` is the old
/// path; `"std::web::prelude"` is the new one. Read off the ONE table, by the
/// manifest's refusal and by `vilan check --fix`'s rewrite
/// ([`rewrite_moved_prelude`]).
pub fn moved_prelude_path(path: &str) -> Option<(&'static str, &'static str, String)> {
    let segments: Vec<&str> = path.split("::").collect();
    if segments.len() < 2 || segments[0] != "std" {
        return None;
    }
    let (old, new) = crate::parsing::MOVED_STD_MODULES
        .iter()
        .find(|(module, _)| *module == segments[1])?;
    if *old == "web" && segments.len() > 2 {
        return None;
    }
    // A reclaimed path is a live module again (`std::ui`): a prelude naming it
    // means the module it names now.
    if crate::parsing::RECLAIMED_STD_MODULES.contains(old) {
        return None;
    }
    let rewritten = std::iter::once("std")
        .chain(std::iter::once(*new))
        .chain(segments[2..].iter().copied())
        .collect::<Vec<_>>()
        .join("::");
    Some((old, new, rewritten))
}

/// One `prelude` value [`rewrite_moved_prelude`] rewrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreludeRewrite {
    /// The section it sits in: `[package]` or `[library]`.
    pub section: &'static str,
    /// The value as it was written (`std::web`).
    pub old: String,
    /// The value written in its place (`std::web::prelude`).
    pub new: String,
}

/// `vilan check --fix`'s half of A154's manifest refusal: the manifest text
/// `text` with every `[package]`/`[library]` `prelude` value that names a moved
/// std module ([`moved_prelude_path`]) rewritten to its new path, and what was
/// rewritten. `None` when nothing moved — or the text is not TOML at all, which
/// the manifest's own read reports.
///
/// The edit replaces the value's own span (its quotes included) and nothing
/// else, so the file's comments, layout and every other key stay byte for byte.
pub fn rewrite_moved_prelude(text: &str) -> Option<(String, Vec<PreludeRewrite>)> {
    #[derive(Deserialize)]
    struct Sections {
        package: Option<PreludeOnly>,
        library: Option<PreludeOnly>,
    }
    #[derive(Deserialize)]
    struct PreludeOnly {
        prelude: Option<toml::Spanned<toml::Value>>,
    }
    let sections: Sections = toml::from_str(text).ok()?;
    let mut edits = Vec::new();
    for (section, declared) in [
        ("[package]", sections.package),
        ("[library]", sections.library),
    ] {
        let Some(value) = declared.and_then(|declared| declared.prelude) else {
            continue;
        };
        let span = value.span();
        let toml::Value::String(path) = value.into_inner() else {
            continue;
        };
        if let Some((_, _, rewritten)) = moved_prelude_path(&path) {
            edits.push((span, section, path, rewritten));
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(span, ..)| std::cmp::Reverse(span.start));
    let mut rewritten_text = text.to_string();
    let mut rewrites = Vec::new();
    for (span, section, old, new) in edits {
        rewritten_text.replace_range(span, &format!("\"{new}\""));
        rewrites.push(PreludeRewrite { section, old, new });
    }
    rewrites.reverse();
    Some((rewritten_text, rewrites))
}

/// What is wrong with a declared `prelude` value, or `None` when it is
/// well-formed (`prelude.md` §6.2 determinations 4, 6 and 7). `section` is the
/// manifest spelling to name in the message (`[package]` / `[library]`);
/// `dependencies` is that section's own table, since a prelude may live in a
/// dependency.
///
/// Every refusal here is **lexical** — decided from the declared string alone,
/// with no module lookup, exactly as `generated_root_problem` decides from two
/// strings with no filesystem look. Whether the named module exists and exports
/// anything is a build-time question, diagnosed where modules resolve; whether
/// the string could *ever* name a module is decidable now, and a typo caught at
/// manifest load is a typo the user never has to bisect a resolution failure
/// for. Manifest diagnostics carry no span in this compiler, so each message
/// names its own key.
fn prelude_problem(
    section: &str,
    declared: &PreludeDecl,
    dependencies: &BTreeMap<String, Dependency>,
) -> Option<String> {
    let path = match declared {
        // The affirmative is spelled by omitting the key or naming a module.
        // An untagged string-or-bool accepts `true` syntactically, so the
        // refusal has to be explicit — `[project] project = false` sets the
        // precedent for a bool whose one useful value is the negative.
        PreludeDecl::Off(true) => {
            return Some(format!(
                "`{section} prelude = true` is not a value: omit the key for the \
                 default set (`{DEFAULT_PRELUDE}`), name a module, or write \
                 `prelude = false` for no prelude at all"
            ));
        }
        PreludeDecl::Off(false) => return None,
        PreludeDecl::Path(path) => path.as_str(),
    };
    let segments: Vec<&str> = path.split("::").collect();
    if segments.iter().any(|segment| !is_identifier(segment)) {
        return Some(format!(
            "`{section} prelude` must be a module path — identifiers joined by \
             `::` (got `{path}`)"
        ));
    }
    // A single segment names a package ROOT, never a module. `std` is the one
    // worth catching by name: it is the most obvious guess in the language,
    // and after the alias sweep (prelude.md §10.2) std's root exports nothing,
    // so accepting it would mean a silently EMPTY prelude — the failure mode
    // this key can least afford.
    if segments.len() < 2 {
        return Some(if path == "std" {
            format!(
                "invalid `{section} prelude`: `std` is the package root, not a \
                 prelude module; use `\"{DEFAULT_PRELUDE}\"` (the default set) \
                 or `\"{WEB_PRELUDE}\"` (the web set)"
            )
        } else {
            format!(
                "invalid `{section} prelude`: `{path}` names a package root, not \
                 a module; a prelude is a module whose exports are the ambient \
                 names (e.g. `\"pkg::{path}\"`)"
            )
        });
    }
    let root = segments[0];
    // A154: a std module that moved under a namespace — above all the web
    // prelude's old `"std::web"`, which every web package's manifest wrote.
    // `std::web` is a namespace now, so only the bare two-segment spelling is
    // the old path; `std::web::prelude` is the new one.
    if let Some((old, new, rewritten)) = moved_prelude_path(path) {
        return Some(format!(
            "`{section} prelude = \"{path}\"` names the old path of a std module: `std::{old}` \
             moved to `std::{new}` — write `prelude = \"{rewritten}\"`"
        ));
    }
    if root == "pkg" || root == "std" || dependencies.contains_key(root) {
        return None;
    }
    let mut known: Vec<String> = vec!["pkg".to_string(), "std".to_string()];
    known.extend(dependencies.keys().cloned());
    Some(format!(
        "invalid `{section} prelude`: `{root}` is not an import root here — \
         a prelude path starts at `pkg`, `std`, or a declared dependency \
         (known: {})",
        known.join(", ")
    ))
}

/// What is wrong with a declared `generated` root, or `None` when it is
/// well-formed (`build-hooks.md` §12.3). `section` is the manifest spelling to
/// name in the message (`[package]` / `[library]`).
///
/// Three refusals, all **lexical** — decided from the two declared strings, with
/// no filesystem look. That is deliberate twice over: the refusal is then
/// deterministic (`asset::read`'s `ProjectReader` refuses escapes the same way
/// and says why), and a generated root that does not exist yet stays legal,
/// which is the normal state of a clean checkout. Nothing here checks that the
/// directory is there.
///
/// A fourth rule needs no code: the key is a `PathBuf`, so `generated = ["a",
/// "b"]` fails to deserialize and never reaches validation. One package, one
/// home for its products.
fn generated_root_problem(section: &str, generated: &Path, root: &Path) -> Option<String> {
    // Inside the package, refused before any filesystem look. A path that
    // leaves the package names files this manifest has no standing to speak
    // for — and, since the one consumer is "do not format this", an escaping
    // root would silently turn the formatter off over someone else's tree.
    let escapes = generated.is_absolute()
        || generated
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir));
    if escapes {
        return Some(format!(
            "`{section} generated` must be a relative path inside the package, \
             free of `..` (got `{}`)",
            generated.display()
        ));
    }
    let segments = |path: &Path| -> Vec<std::ffi::OsString> {
        path.components()
            .filter(|component| matches!(component, Component::Normal(_)))
            .map(|component| component.as_os_str().to_os_string())
            .collect()
    };
    let declared = segments(generated);
    if declared.is_empty() {
        return Some(format!(
            "`{section} generated` names the package directory itself (`{}`), which \
             holds the manifest and every hand-written module; name a directory \
             inside the package",
            generated.display()
        ));
    }
    if declared == segments(root) {
        return Some(format!(
            "`{section} generated` and `{section} root` are both `{}`: `generated` \
             declares a SECOND root for the package's products, so pointing it at \
             the source root would leave every hand-written module unformatted; \
             change one of them",
            generated.display()
        ));
    }
    None
}

/// The declared generated root of `directory`'s `vilan.toml`, resolved against
/// `directory` — the on-disk half of [`Manifest::generated_root`].
///
/// Every failure answers `None`: no manifest, a manifest that does not parse, a
/// manifest declaring no generated root. That is the safe direction and the only
/// one available to a formatter — a tree it cannot read is a tree it formats,
/// never a tree it silently skips.
pub fn generated_root_in(directory: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(directory.join("vilan.toml")).ok()?;
    let (manifest, _warnings) = Manifest::parse(&text).ok()?;
    Some(directory.join(manifest.generated_root()?))
}

/// The declared generated root covering `path` (a file or a directory), or
/// `None` — the ONE predicate behind `build-hooks.md` §12.4's exclusion.
///
/// It lives here, over a path, rather than in either front end, because the two
/// front ends reach a file differently and must still answer identically: the
/// CLI walks directories, while the language server is handed one buffer by its
/// exact path. A rule expressed as a directory-walk filter could not have been
/// honored by format-on-save, which is §12.1's worst case.
///
/// The search climbs from `path` to the filesystem root and takes the nearest
/// manifest whose generated root **contains** `path`. Climbing past a manifest
/// that declares none is the point: a file inside a declared generated root is a
/// product whichever manifest above it said so.
///
/// **Symlinks (G17, and `const.md` §9.2's doctrine).** A link is a supported
/// spelling of project layout, not an escape, so the rule resolves honestly and
/// compares resolved: the declared root is canonicalized before the containment
/// test, exactly as the freshness stamp resolves a declared path. What it must
/// *not* do is climb the resolved path only. `generated = "src/icons"` over a
/// link to a tree outside the package puts the product's canonical path outside
/// the package's canonical tree, so that climb never reaches the manifest, the
/// exclusion silently stops, and §12.1's fmt↔hook loop returns with the honesty
/// note never printing — the fail-OPEN this function had. So both ancestries are
/// searched, spelled first (that is the one the caller reached the file through,
/// and it is what makes "nearest manifest" mean what a reader expects), resolved
/// second (which covers the editor opening the product by its real path). One
/// resolution rule, both consumers: `vilan fmt` and format-on-save.
///
/// **A product that is not on disk yet (B198, RULED).** The subject and the
/// declared root are both resolved with
/// [`canonical_path_of_unwritten`](crate::util::canonical_path_of_unwritten)
/// rather than `canonical_path`, because a containment test is only sound when
/// its two sides are spelled alike. `outputs = "gen/lib.vl"` names a file the
/// generator has not written, so `canonicalize` fails on it and the caller's
/// spelling survives — while the declared root, which IS on disk, comes back as
/// the filesystem spells it. Comparing those two is a folded root against a
/// lexical child, and it answers NO for a product plainly inside its own root:
/// on Windows for `GEN` against `gen`, and on unix for a root reached through a
/// link. Resolving the deepest ancestor that does exist puts both sides in the
/// same spelling; where nothing exists at all, both degrade lexically together,
/// which is the spelled ladder and not a mixed comparison.
/// What a package's manifests say about `vilan fmt`'s prose knobs — each key
/// `None` when nothing above the file declared it, so a caller can tell "not
/// asked for" from "asked for, and false".
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FmtOpinions {
    /// `[fmt] wrap_comments` (E205).
    pub wrap_comments: Option<bool>,
    /// `[fmt] comment_width` (E215).
    pub comment_width: Option<usize>,
}

impl FmtOpinions {
    /// Whether every key already has an answer, so the climb can stop.
    fn settled(&self) -> bool {
        self.wrap_comments.is_some() && self.comment_width.is_some()
    }

    /// Fills in the keys still unanswered from a manifest lower in the climb's
    /// path — which is what makes the NEAREST declaration of each key win
    /// INDEPENDENTLY: a workspace may set the width while a member turns the
    /// wrapping off.
    fn take_from(&mut self, declared: &Fmt) {
        self.wrap_comments = self.wrap_comments.or(declared.wrap_comments);
        self.comment_width = self.comment_width.or(declared.comment_width);
    }
}

/// The `[fmt]` opinions covering `path` (a file or a directory) — E205's
/// opt-in and E215's width, resolved in ONE climb.
///
/// It lives here, over a path, for exactly [`generated_root_covering`]'s
/// reason: the CLI walks directories while an editor is handed one buffer by
/// its exact path, and the two must answer identically or a file would be
/// wrapped by `vilan fmt` and unwrapped by format-on-save. The search climbs
/// to the filesystem root and takes, PER KEY, the NEAREST manifest that
/// declares it, so a workspace can set one once and a member override it; a
/// manifest that declares nothing is climbed past rather than read as a
/// default.
///
/// Every failure answers `None`: no manifest, a manifest that does not parse,
/// a manifest declaring nothing. That is the safe direction and the only one
/// available here — an unreadable tree gets today's formatter, never a
/// silently different one.
pub fn fmt_opinions_covering(path: &Path) -> FmtOpinions {
    let mut opinions = FmtOpinions::default();
    let mut current = Some(crate::util::spelled_path(path));
    while let Some(directory) = current {
        if let Some(declared) = fmt_section_in(&directory) {
            opinions.take_from(&declared);
            if opinions.settled() {
                break;
            }
        }
        current = directory.parent().map(Path::to_path_buf);
    }
    opinions
}

/// Whether `[fmt] wrap_comments` is on for the package covering `path` — the
/// ONE predicate behind E205's opt-in, and [`fmt_opinions_covering`]'s
/// `wrap_comments` half with the default (off) applied.
pub fn wrap_comments_covering(path: &Path) -> bool {
    fmt_opinions_covering(path).wrap_comments.unwrap_or(false)
}

/// The `[fmt]` section `directory`'s own `vilan.toml` declares, or `None` when
/// there is no manifest, it does not parse, or it has no `[fmt]` at all —
/// which is what makes the climb in [`fmt_opinions_covering`] pass through a
/// manifest that has no opinion.
fn fmt_section_in(directory: &Path) -> Option<Fmt> {
    let text = std::fs::read_to_string(directory.join("vilan.toml")).ok()?;
    let (manifest, _warnings) = Manifest::parse(&text).ok()?;
    manifest.fmt
}

pub fn generated_root_covering(path: &Path) -> Option<PathBuf> {
    let resolved = crate::util::canonical_path_of_unwritten(path);
    let spelled = crate::util::spelled_path(path);
    covering_from(&spelled, &resolved).or_else(|| covering_from(&resolved, &resolved))
}

/// One ladder of [`generated_root_covering`]'s search: climb from `start`, and
/// answer with the first declared generated root that contains `resolved`. The
/// two paths are separate because the climb and the containment test ask
/// different questions — where the file was reached from, and what it is.
fn covering_from(start: &Path, resolved: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(directory) = current {
        if let Some(root) = generated_root_in(directory) {
            // The root gets the same resolution as the subject, and for the
            // same reason: a generator that has not run yet has not made its
            // root either, and a lexical root against a resolved child is the
            // B198 mismatch with the sides swapped.
            let root = crate::util::canonical_path_of_unwritten(&root);
            if resolved.starts_with(&root) {
                return Some(root);
            }
        }
        current = directory.parent();
    }
    None
}

impl Manifest {
    /// Parses `vilan.toml` text into the typed schema. Returns the manifest plus
    /// non-fatal warnings (e.g. unknown top-level keys, which a forward-compatible
    /// reader ignores rather than rejects). Structural / type errors are `Err`.
    pub fn parse(text: &str) -> Result<(Manifest, Vec<String>), String> {
        // A leading BOM is an encoding marker, not TOML (`windows-support.md`
        // §2) — a Windows editor's default "UTF-8 with BOM". This is the choke
        // point every manifest read goes through, so stripping here covers all
        // of them, and it matches `util::read_source`: no reader in the
        // toolchain hands a BOM to a parser. MEASURED: `toml` 0.8 already
        // tolerates a leading BOM, so this is the guarantee rather than a fix
        // for an observed failure — the pins below are guards.
        let text = crate::util::strip_bom(text);
        let manifest: Manifest = toml::from_str(text).map_err(|error| error.to_string())?;
        // Unknown keys are ignored (forward-compat), but worth flagging so a
        // typo doesn't silently do nothing — at the top level and inside every
        // closed table (N215). A second, untyped parse keeps the typed
        // deserialize free of a catch-all field.
        let table: toml::Table = toml::from_str(text).map_err(|error| error.to_string())?;
        Ok((manifest, unknown_key_warnings(&table)))
    }

    /// The declared generated root (`build-hooks.md` §12), relative to this
    /// manifest's own directory — `[package] generated` or its `[library]`
    /// twin, whichever section this manifest declares.
    ///
    /// A declaration [`validate`](Self::validate) would refuse answers `None`.
    /// The one consumer is an exclusion, so a malformed key must fail towards
    /// *formatting too much* rather than towards silently formatting nothing:
    /// the build still reports the manifest error, and until it is fixed the
    /// formatter behaves exactly as it did before the key existed.
    pub fn generated_root(&self) -> Option<&Path> {
        let (section, generated, root) = match (&self.package, &self.library) {
            (Some(package), _) => ("[package]", package.generated.as_deref()?, package.root()),
            (_, Some(library)) => (
                "[library]",
                library.generated.as_deref()?,
                library.base_root(),
            ),
            _ => return None,
        };
        generated_root_problem(section, generated, root)
            .is_none()
            .then_some(generated)
    }

    /// Validates the schema, returning a (possibly empty) list of error messages.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();

        // The old `[server]`/`[client]` full-stack pair is retired; its
        // replacement is per-entry targets in one `[package]`
        // (proposal/platform-coloring.md §4.2).
        if self.server.is_some() || self.client.is_some() {
            errors.push(
                "the `[server]`/`[client]` form was removed; declare a `[package]` \
                 with `[entry.server]` / `[entry.client]` sections instead (each \
                 takes an optional `path` and `target`)"
                    .to_string(),
            );
        }

        // Exactly one of `[package]` (app) / `[library]` / `[project]` (workspace).
        let kinds = self.package.is_some() as u8
            + self.library.is_some() as u8
            + self.project.is_some() as u8;
        if kinds > 1 {
            errors.push(
                "set exactly one of `[package]`, `[library]`, or `[project]`: an app, a \
                 library, and a workspace root are different manifests"
                    .to_string(),
            );
        } else if kinds == 0 && self.server.is_none() && self.client.is_none() {
            errors.push(
                "`vilan.toml` must declare a `[package]`, `[library]`, or `[project]`".to_string(),
            );
        }

        if let Some(package) = &self.package {
            self.validate_package(package, &mut errors);
        }
        self.validate_entries(&mut errors);
        if let Some(library) = &self.library {
            self.validate_library(library, &mut errors);
        }
        // A workspace's default entry names a MEMBER package, whose name is
        // validated in that member's own manifest — all this one can check is
        // the shape (a name that isn't an identifier could never match).
        if let Some(project) = &self.project
            && let Some(name) = &project.default_entry
            && !is_identifier(name)
        {
            errors.push(format!(
                "`[project] default-entry` must name a member package \
                         (got `{name}`)"
            ));
        }
        // The `[project.dependencies]` table is the one members inherit FROM,
        // so it is the one table that cannot itself inherit.
        for (table, inheritable, dependencies) in [
            (
                "[package.dependencies]",
                true,
                self.package.as_ref().map(|p| &p.dependencies),
            ),
            (
                "[library.dependencies]",
                true,
                self.library.as_ref().map(|l| &l.dependencies),
            ),
            (
                "[project.dependencies]",
                false,
                self.project.as_ref().map(|p| &p.dependencies),
            ),
        ] {
            let Some(dependencies) = dependencies else {
                continue;
            };
            validate_dependencies(table, inheritable, dependencies, &mut errors);
        }
        if let Some(build) = &self.build {
            if let Some(preset) = &build.preset
                && Preset::parse(preset).is_none()
            {
                errors.push(format!(
                    "unknown build preset `{preset}` (expected `debug` or `release`)"
                ));
            }
            // A blank hook would spawn a shell to do nothing, and fail
            // confusingly; a declaration that does nothing is what a manifest
            // error is for.
            if self
                .build_hooks()
                .iter()
                .any(|command| command.trim().is_empty())
            {
                errors.push(
                    "`[build] run` has an empty command: each entry is a command line \
                     for the platform shell (`npx tailwindcss -i src/app.css -o dist/app.css`)"
                        .to_string(),
                );
            }
            validate_declared_hooks(&build.hooks, &mut errors);
        }
        errors
    }

    fn validate_package(&self, package: &Package, errors: &mut Vec<String>) {
        match &package.name {
            None => errors.push("`[package]` is missing a `name`".to_string()),
            Some(name) if !is_identifier(name) => errors.push(format!(
                "`[package] name` must be a valid identifier (got `{name}`)"
            )),
            Some(name) => {
                if let Some(reason) = reserved_package_name(name) {
                    errors.push(reserved_name_refusal(name, reason, "package"));
                }
            }
        }
        if let Some(target) = &package.target
            && let Err(error) = Platform::parse(target)
        {
            errors.push(format!("invalid `[package] target`: {error}"));
        }
        if let Some(backend) = &package.backend
            && let Err(error) = Backend::parse(backend)
        {
            errors.push(format!("invalid `[package] backend`: {error}"));
        }
        if let Some(generated) = &package.generated {
            errors.extend(generated_root_problem(
                "[package]",
                generated,
                package.root(),
            ));
        }
        if let Some(prelude) = &package.prelude {
            errors.extend(prelude_problem("[package]", prelude, &package.dependencies));
        }
        if package.splits() && self.entries.is_empty() {
            let declared = package.target.as_deref().unwrap_or("node");
            if !matches!(Platform::parse(declared), Ok(Platform::Browser)) {
                errors.push(split_needs_a_browser_leg("[package] split", declared));
            }
        }
        // The designated default entry names one of this package's
        // `[entry.<name>]` sections — checkable right here, so a typo is a
        // manifest error rather than a `run` that picks the wrong leg.
        if let Some(name) = &package.default_entry {
            if self.entries.is_empty() {
                errors.push(format!(
                    "`[package] default-entry = \"{name}\"` has nothing to choose \
                     between: it names one of several `[entry.<name>]` sections, \
                     and this package declares none (its single `entry` is already \
                     what `vilan run` runs)"
                ));
            } else if !self.entries.contains_key(name) {
                errors.push(format!(
                    "`[package] default-entry = \"{name}\"` names no `[entry.{name}]` \
                     section; declared entries: {}",
                    self.entries.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }

    /// Validates `[entry.<name>]` sections: they belong to a `[package]`, they
    /// replace (not combine with) the single-entry `entry`/`target` keys, each
    /// name labels a `dist/<name>.js` output, and each path stays inside the
    /// package root.
    fn validate_entries(&self, errors: &mut Vec<String>) {
        if self.entries.is_empty() {
            return;
        }
        if self.package.is_none() {
            errors.push(
                "`[entry.<name>]` sections require a `[package]` (a library has \
                 no entries; a workspace's entries live in its member packages)"
                    .to_string(),
            );
        }
        if let Some(package) = &self.package
            && (package.entry.is_some() || package.target.is_some() || package.split.is_some())
        {
            errors.push(
                "`[package] entry`/`target`/`split` can't be combined with \
                     `[entry.<name>]` sections: with multiple entries, each \
                     declares its own `path`, `target` and `split`"
                    .to_string(),
            );
        }
        for (name, entry) in &self.entries {
            if !is_identifier(name) {
                errors.push(format!(
                    "`[entry.{name}]`: an entry name must be a valid identifier \
                     (it names the `dist/{name}.js` output)"
                ));
            }
            if let Some(target) = &entry.target {
                match Platform::parse(target) {
                    Err(error) => errors.push(format!("invalid `[entry.{name}] target`: {error}")),
                    // An entry is something to build and run; `none` is the
                    // pure-library platform and would build nothing.
                    Ok(Platform::None) => errors.push(format!(
                        "`[entry.{name}] target` must be a host platform \
                         (`node`/`deno`/`bun`/`browser`), not `none`"
                    )),
                    Ok(_) => {}
                }
            }
            if entry.splits() {
                let declared = entry.target.as_deref().unwrap_or("node");
                if !matches!(Platform::parse(declared), Ok(Platform::Browser)) {
                    errors.push(split_needs_a_browser_leg(
                        &format!("[entry.{name}] split"),
                        declared,
                    ));
                }
            }
            if let Some(path) = &entry.path {
                // Well-formedness, NOT containment: an entry is a file inside
                // the package being built, and its name becomes `dist/<name>.js`,
                // so a path that climbs out names nothing this build can emit.
                // A dependency `path` gets no such rule ON PURPOSE — see
                // `DependencySource::Path` for why the asymmetry is the
                // decision (E95).
                let escapes = path.is_absolute()
                    || path
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir));
                if escapes {
                    errors.push(format!(
                        "`[entry.{name}] path` must be relative to the package \
                         root and free of `..` (got `{}`)",
                        path.display()
                    ));
                }
            }
        }
    }

    fn validate_library(&self, library: &Library, errors: &mut Vec<String>) {
        match &library.name {
            None => errors.push("`[library]` is missing a `name`".to_string()),
            Some(name) if !is_identifier(name) => errors.push(format!(
                "`[library] name` must be a valid identifier (got `{name}`)"
            )),
            Some(_) => {}
        }
        if let Some(version) = &library.version
            && crate::registry::Version::parse(version).is_none()
        {
            errors.push(format!(
                "`[library] version` must be three numbers, `MAJOR.MINOR.PATCH` with no \
                 leading zeros (got `{version}`)"
            ));
        }
        if let Some(generated) = &library.generated {
            errors.extend(generated_root_problem(
                "[library]",
                generated,
                library.base_root(),
            ));
        }
        if let Some(prelude) = &library.prelude {
            errors.extend(prelude_problem("[library]", prelude, &library.dependencies));
        }
        for (name, layer) in &library.layer {
            if layer.platform.is_empty() {
                errors.push(format!(
                    "`[library.layer.{name}]` must declare the platforms it serves \
                     (e.g. `platform = [\"@process\"]`)"
                ));
            }
            for token in &layer.platform {
                if PlatformPattern::parse(token).is_none() {
                    errors.push(format!(
                        "`[library.layer.{name}]` has an unknown platform `{token}` \
                         (expected `node`/`node:24`/`deno`/`bun`/`browser`, or `@process`)"
                    ));
                }
            }
        }
    }

    /// The build unit `vilan run` executes when this manifest offers a choice
    /// (A15's follow-up): the `[entry.<name>]` a `[package]` designates, or the
    /// member package a `[project]` does. One accessor, because the two shapes
    /// lower onto the same workspace orchestration — both name a build unit.
    /// `--entry` overrides it; `None` means no designation.
    pub fn default_entry(&self) -> Option<&str> {
        self.package
            .as_ref()
            .and_then(|package| package.default_entry.as_deref())
            .or_else(|| {
                self.project
                    .as_ref()
                    .and_then(|project| project.default_entry.as_deref())
            })
    }

    /// The `[build] run` hooks (A9), in declaration order — the commands to run
    /// before *every* build. Empty when none are declared.
    ///
    /// These are the undeclared hooks: they name no inputs and no outputs, so
    /// they can never be fresh and the staleness predicate never skips them
    /// (`build-hooks.md` §3.1). That is what keeps the change backward
    /// compatible to the byte — a manifest that only writes `run = [...]`
    /// behaves exactly as it did before `[[build.hook]]` existed.
    pub fn build_hooks(&self) -> &[String] {
        self.build
            .as_ref()
            .and_then(|build| build.run.as_ref())
            .map(StringList::values)
            .unwrap_or_default()
    }

    /// The named `[[build.hook]]` declarations, in declaration order — the
    /// hooks the staleness predicate may skip (`build-hooks.md` §3). They run
    /// after every [`Manifest::build_hooks`] command, as §2.3 spells it.
    pub fn declared_hooks(&self) -> &[HookDeclaration] {
        self.build
            .as_ref()
            .map(|build| build.hooks.as_slice())
            .unwrap_or_default()
    }

    /// Whether this manifest asks for **any** build-time command execution —
    /// the question tier 2 asks of a *dependency's* manifest
    /// (`build-trust.md` §3, `build-hooks.md` §4.3). Nothing here decides
    /// whether it runs; it only decides whether there is something to say.
    pub fn declares_build_hooks(&self) -> bool {
        !self.build_hooks().is_empty() || !self.declared_hooks().is_empty()
    }

    /// Resolves the `[build]` options: a `preset` (default `debug`) initializes
    /// every option, then individual keys override it.
    pub fn build_options(&self) -> Result<BuildOptions, String> {
        let Some(build) = &self.build else {
            return Ok(BuildOptions::default());
        };
        let mut options = match &build.preset {
            Some(name) => BuildOptions::from_preset(Preset::parse(name).ok_or_else(|| {
                format!("unknown build preset `{name}` (expected `debug` or `release`)")
            })?),
            None => BuildOptions::default(),
        };
        options.indent = build.indent.unwrap_or(options.indent);
        options.spaces = build.spaces.unwrap_or(options.spaces);
        options.readable_names = build.readable_names.unwrap_or(options.readable_names);
        options.debug_names = build.debug_names.unwrap_or(options.debug_names);
        options.infer_const = build.infer_const.unwrap_or(options.infer_const);
        options.source_maps = build.source_maps.unwrap_or(options.source_maps);
        if let Some(name) = &build.dbg {
            options.dbg = crate::options::DbgPolicy::parse(name).ok_or_else(|| {
                format!("unknown `[build] dbg` value `{name}` (expected `keep` or `strip`)")
            })?;
        }
        Ok(options)
    }
}

/// Checks every dependency declaration in the `table` named (`[package.
/// dependencies]`, …): a malformed git dependency names its mistake, a registry
/// dependency's key must be a library name, and only a *member's* table may inherit —
/// the workspace root's own declarations are what inheritance reads. Reported as
/// errors so a declared dependency is never silently ignored.
fn validate_dependencies(
    table: &str,
    inheritable: bool,
    dependencies: &BTreeMap<String, Dependency>,
    errors: &mut Vec<String>,
) {
    for (name, dependency) in dependencies {
        // A dependency's key IS the import root it binds, so a reserved name
        // here is a claim on the namespace itself — refused whatever the
        // declaration's source looks like (a second, independent problem with
        // the source still reports beside this: different root causes).
        if let Some(reason) = reserved_package_name(name) {
            errors.push(reserved_name_refusal(name, reason, "dependency"));
        }
        match dependency.source() {
            Ok(DependencySource::Path(_)) | Ok(DependencySource::Git(_)) => {}
            Ok(DependencySource::Inherited) if !inheritable => errors.push(format!(
                "`{table} {name}` sets `project = true`, but this IS the project's table: \
                 `project = true` is how a member package opts in to a dependency declared \
                 here, so give `{name}` a `path` or a `git` source"
            )),
            Ok(DependencySource::Inherited) => {}
            // The key IS the registry's package directory, so it must be a
            // library name — which also keeps it from naming a path.
            Ok(DependencySource::Registry { .. }) if !is_identifier(name) => errors.push(format!(
                "registry dependency `{name}` is not a library name (an identifier), so \
                     the registry cannot hold it; give `{name}` a `path` or a `git` source"
            )),
            Ok(DependencySource::Registry { .. }) => {}
            Err(problem) => errors.push(format!("dependency `{name}` {problem}")),
        }
    }
}

/// The characters a declared `inputs` / `outputs` entry may not contain, and
/// the reason: they are the shell-glob metacharacters, and this design
/// deliberately does **not** match globs (`build-hooks.md` §3.1 digests
/// *declared* paths). Left unchecked, `inputs = ["src/**/*.css"]` would be
/// digested as one path that is simply never there — recorded as missing,
/// matching "missing" forever, and so silently freezing the hook after its
/// first run. Refusing it is the difference between a loud manifest error and
/// a hook that quietly stops running.
const GLOB_METACHARACTERS: [char; 3] = ['*', '?', '['];

/// Checks the `[[build.hook]]` tables (`build-hooks.md` §2.3): every hook is
/// named, uniquely, and carries at least one command, and every declared path
/// is a plain path. Reported as errors rather than ignored, because each of
/// these mistakes produces a hook that looks declared and does nothing.
fn validate_declared_hooks(hooks: &[HookDeclaration], errors: &mut Vec<String>) {
    let mut seen: HashSet<&str> = HashSet::new();
    for (position, hook) in hooks.iter().enumerate() {
        // Positional, because a hook with no usable name has nothing else to
        // be addressed by — and the ordinal is exactly how the reader finds
        // the table in the file.
        let ordinal = position + 1;
        let name = match hook.name.as_deref() {
            Some(name) if !name.trim().is_empty() => name,
            Some(_) => {
                errors.push(format!(
                    "`[[build.hook]]` #{ordinal} has a blank `name`: the name is what the \
                     build reports on and what its freshness stamp keys on, so give it one \
                     (`name = \"lucide\"`)"
                ));
                continue;
            }
            None => {
                errors.push(format!(
                    "`[[build.hook]]` #{ordinal} is missing a `name`: the name is what the \
                     build reports on and what its freshness stamp keys on, so give it one \
                     (`name = \"lucide\"`)"
                ));
                continue;
            }
        };
        if !seen.insert(name) {
            errors.push(format!(
                "two `[[build.hook]]` tables are both named `{name}`: the name keys the \
                 freshness stamp, so it has to pick out one hook"
            ));
        }
        let commands = hook.commands();
        if commands.is_empty() {
            errors.push(format!(
                "`[[build.hook]]` `{name}` declares no `run`: a hook is a command line for \
                 the platform shell (`run = \"sh scripts/lucide.sh\"`)"
            ));
        }
        if commands.iter().any(|command| command.trim().is_empty()) {
            errors.push(format!(
                "`[[build.hook]]` `{name}` has an empty command: each entry is a command \
                 line for the platform shell (`run = \"sh scripts/lucide.sh\"`)"
            ));
        }
        for (key, paths) in [("inputs", hook.inputs()), ("outputs", hook.outputs())] {
            for path in paths {
                if path.trim().is_empty() {
                    errors.push(format!(
                        "`[[build.hook]]` `{name}` declares an empty `{key}` entry: each one \
                         is a file or directory path relative to the manifest"
                    ));
                    continue;
                }
                if let Some(metacharacter) = path.chars().find(|c| GLOB_METACHARACTERS.contains(c))
                {
                    errors.push(format!(
                        "`[[build.hook]]` `{name}` declares `{key}` entry `{path}`, which \
                         contains `{metacharacter}`: freshness digests the paths you declare, \
                         and there is no glob matching — name the directory (`src/static`) or \
                         the files themselves"
                    ));
                }
            }
        }
    }
}

/// Why a [`resolve_workspace`] failure is the user's problem — or isn't. The
/// two kinds are carried structurally rather than sniffed out of a message
/// because their **severity differs where they are reported**: something broken
/// is an error wherever it appears, while an unfetched git dependency means
/// every manifest is correct and a single `vilan build` fixes it — a warning in
/// the editor, which never fetches (proposal `distribution.md` §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceErrorKind {
    /// A manifest is invalid, a dependency does not resolve, the graph has a
    /// cycle, a fetch failed — something the user must fix.
    Broken,
    /// A declared git dependency is not in the cache and this caller's policy
    /// is cache-only, so nothing fetched it. Nothing is *wrong*.
    Unfetched,
}

/// Why [`resolve_workspace`] failed: the kind (above), the message, and — when
/// it is not simply the manifest resolution started from — **the manifest that
/// wrote the offending declaration**.
///
/// That last part exists for inheritance (`dep = { project = true }`): the
/// member opts in, but the declaration lives in the project root's
/// `[project.dependencies]`, so a broken one is only fixable there. Without the
/// path the editor squiggles the member's `vilan.toml`, which is correct, while
/// the file that needs the edit says nothing (proposal `distribution.md` §7's
/// S5 residual).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceError {
    kind: WorkspaceErrorKind,
    message: String,
    declared_in: Option<PathBuf>,
}

impl WorkspaceError {
    /// Something the user must fix.
    pub fn broken(message: impl Into<String>) -> WorkspaceError {
        WorkspaceError {
            kind: WorkspaceErrorKind::Broken,
            message: message.into(),
            declared_in: None,
        }
    }

    /// A git dependency this caller's policy would not fetch.
    pub fn unfetched(message: impl Into<String>) -> WorkspaceError {
        WorkspaceError {
            kind: WorkspaceErrorKind::Unfetched,
            message: message.into(),
            declared_in: None,
        }
    }

    /// The message, without the kind.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether the only thing standing in the way is an unfetched git
    /// dependency — the kind [`WorkspaceError::unfetched`] builds.
    pub fn is_unfetched(&self) -> bool {
        self.kind == WorkspaceErrorKind::Unfetched
    }

    /// The `vilan.toml` holding the declaration at fault, when that is not the
    /// manifest resolution started from — the address a diagnostic belongs on.
    pub fn declared_in(&self) -> Option<&Path> {
        self.declared_in.as_deref()
    }

    /// The same failure, attributed to the manifest that declared it. The
    /// **first** attribution wins: the innermost frame is the one that knows
    /// whose declaration it was resolving, so an outer frame must not restamp
    /// an error that already found its home.
    pub fn declared_in_manifest(mut self, manifest: &Path) -> WorkspaceError {
        if self.declared_in.is_none() {
            self.declared_in = Some(manifest.to_path_buf());
        }
        self
    }

    /// The same kind and address with the message rewritten — a caller adding
    /// context (`git dependency `x`: …`) must not flatten either away, which is
    /// the whole reason they are carried.
    pub fn map_message(self, rewrite: impl FnOnce(String) -> String) -> WorkspaceError {
        WorkspaceError {
            kind: self.kind,
            message: rewrite(self.message),
            declared_in: self.declared_in,
        }
    }
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl From<String> for WorkspaceError {
    fn from(message: String) -> Self {
        WorkspaceError::broken(message)
    }
}

/// Resolves the dependency [`Workspace`] for the package rooted at `package_dir`
/// (P2): every reachable `path` and `git` dependency, transitively, with cycle
/// detection. Each `PackageSpec` records its declared `target`, but the graph
/// itself is target-independent — the target-compatibility *diagnostic* is the
/// analyzer's, reported at the import (P3). Shared by the CLI and the language
/// server so both resolve imports identically.
///
/// The rooted manifest may be a `[package]` (an app) **or a `[library]`**: a
/// library's own `[library.dependencies]` are the edges of anything compiled
/// from inside it — its `*_test.vl` files, and the file an editor has open.
/// Everything else — a `[project]` root, which has no sources of its own, and a
/// bare file, which has no manifest — yields an empty workspace.
///
/// `git` decides what a git dependency may do here — fetch on a cache miss (a
/// build) or read a warm cache only (the editor; see [`GitDeps`]). It is an
/// explicit parameter precisely so every caller states its policy.
pub fn resolve_workspace(package_dir: &Path, git: &GitDeps) -> Result<Workspace, WorkspaceError> {
    resolve_workspace_with_hook_report(package_dir, git).map(|(workspace, _)| workspace)
}

/// One dependency in the resolved graph whose **own** manifest asks for
/// build-time command execution — tier 2's subject (`build-trust.md` §3,
/// `build-hooks.md` §4.3).
///
/// It exists because "absent means no" and "the toolchain never looked" are
/// indistinguishable from the terminal, and today they are literally the same
/// thing: `Project::hooks` reads the addressed manifest and nothing else, so a
/// dependency's `[build] run` produces no output, no warning and no note (the
/// paper's probe P5). Reporting it is the whole of the difference.
///
/// Recorded during resolution because resolution is the one pass that already
/// reads every dependency manifest; deciding it anywhere else would mean a
/// second walk of the graph and a second answer to "what is a dependency".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyHooks {
    /// The import name the declaration bound it to — what a message calls it.
    pub name: String,
    /// The dependency's own package directory.
    pub directory: PathBuf,
    /// Whether the manifest that declared this dependency wrote tier 2's
    /// opt-in (`build-hooks = true`). Nothing honors it yet: every dependency
    /// hook is refused in either case (`build-hooks.md` §8's S2).
    pub opted_in: bool,
}

/// [`resolve_workspace`], plus the tier-2 report: every dependency in the
/// resolved graph whose manifest declares build hooks, sorted by directory so
/// the report is a function of the graph and not of the walk.
///
/// Two entry points rather than one so the CLI can ask the question and the
/// language server — which resolves the same graph on every keystroke and has
/// no terminal to say anything on — is not made to carry the answer.
pub fn resolve_workspace_with_hook_report(
    package_dir: &Path,
    git: &GitDeps,
) -> Result<(Workspace, Vec<DependencyHooks>), WorkspaceError> {
    let manifest = load_manifest(package_dir)?;
    let lints = Lints::from_section(manifest.lints.as_ref());
    let check = CheckOptions::from_section(manifest.check.as_ref());
    let defaults = crate::macros::MacroLimits::default();
    let macro_limits = manifest
        .macro_
        .as_ref()
        .map(|section| crate::macros::MacroLimits {
            fuel: section.fuel.unwrap_or(defaults.fuel),
            depth: section.depth.unwrap_or(defaults.depth),
        })
        .unwrap_or(defaults);
    // The ENTRY package's ambient scope (prelude.md §6.2), from whichever
    // section this manifest carries — the key lives on both, because std,
    // which must state `prelude = false`, is a `[library]`.
    let entry_prelude = match (&manifest.package, &manifest.library) {
        (Some(package), _) => package.prelude(),
        (None, Some(library)) => library.prelude(),
        (None, None) => PreludeSpec::default(),
    };
    let declared = match (&manifest.package, &manifest.library) {
        (Some(package), _) => &package.dependencies,
        (None, Some(library)) => &library.dependencies,
        (None, None) => {
            return Ok((
                Workspace {
                    macro_limits,
                    entry_prelude,
                    lints,
                    check,
                    ..Workspace::default()
                },
                Vec::new(),
            ));
        }
    };
    let mut packages = Vec::new();
    let mut index_by_path = HashMap::new();
    let mut visiting = HashSet::new();
    // Keyed on the same canonical directory the dedup keys on, so one package
    // reached through two edges is reported once however many times it is
    // depended on — §9's "once per build, not once per member".
    let mut hook_report: BTreeMap<PathBuf, DependencyHooks> = BTreeMap::new();
    // E90 (diagnostics-standard.md C3a): the enclosing workspace root's
    // declared members, resolved once against the ENTRY's directory — the
    // packages the demotion carve-out treats as the user's own code, wherever
    // in the graph their edge appears. Read only when there are dependencies
    // to classify, so a dependency-free package still reads no file outside
    // its own directory.
    let members = if declared.is_empty() {
        HashSet::new()
    } else {
        workspace_member_dirs(package_dir)?
    };
    let entry_dependencies = resolve_dependency_edges(
        declared,
        package_dir,
        &mut packages,
        &mut index_by_path,
        &mut visiting,
        &members,
        git,
        &mut hook_report,
    )?;
    Ok((
        Workspace {
            packages,
            entry_dependencies,
            macro_limits,
            entry_prelude,
            lints,
            check,
            // The front end fills the rest in: resolving the dependency graph
            // says nothing about which entry coloured the file (E119), nor
            // about which control can change the ambient scope (E120) — and
            // this one resolved a manifest, so the default already names it.
            ..Workspace::default()
        },
        hook_report.into_values().collect(),
    ))
}

/// Resolves a `[library]`'s layered [`PackageSpec`] from its package directory `dir`
/// (with its `vilan.toml`). A directory with no manifest is a base-only library (its
/// own `dir` is the base layer). Dependency edges are left empty — this resolves the
/// library's *own* layer structure (for `std`, and for the platform contract check),
/// not a full dependency build.
pub fn resolve_library(dir: &Path) -> PackageSpec {
    // Through the one reader, so a manifest that exists only in the overlay
    // resolves — which is the whole toolchain's situation under wasm. This does
    // not change the editor: the language server deliberately never REGISTERS a
    // `vilan.toml` overlay (a manifest edit is meant to take effect on save),
    // so the lookup misses and this falls through to disk exactly as before.
    if let Ok(contents) = crate::util::read_source(dir.join("vilan.toml"))
        && let Ok((manifest, _)) = Manifest::parse(&contents)
        && let Some(library) = manifest.library
    {
        // A library's OWN spec (std's, a contract check's) is never a
        // workspace member — membership is a property of the entry's
        // workspace, decided during `resolve_workspace` (E90).
        return library_spec(dir, &library, Vec::new(), false);
    }
    PackageSpec {
        base_root: dir.to_path_buf(),
        layers: Vec::new(),
        dependencies: Vec::new(),
        surface: true,
        member: false,
        prelude: PreludeSpec::default(),
    }
}

/// Resolves the `std` library's spec — `std` is just a library, so this is
/// [`resolve_library`] at the std package directory.
///
/// Forgives the common mis-configuration of pointing `VILAN_STD` /
/// `vilan.stdPath` at the SOURCE root (`.../std/src`) instead of the package
/// directory: when the given directory has no manifest but its parent is a
/// `[library]`, the parent is resolved. Without this, the bare-source
/// fallback has no platform layers, so every layered module (`std::web::ui`,
/// `std::rpc::server`, ...) silently fails to resolve — a wall of import
/// errors instead of one fixable mistake.
pub fn resolve_std(std_dir: &Path) -> PackageSpec {
    if !std_dir.join("vilan.toml").exists()
        && let Some(parent) = std_dir.parent()
    {
        let is_library = std::fs::read_to_string(parent.join("vilan.toml"))
            .ok()
            .and_then(|contents| Manifest::parse(&contents).ok())
            .is_some_and(|(manifest, _)| manifest.library.is_some());
        if is_library {
            return resolve_library(parent);
        }
    }
    resolve_library(std_dir)
}

/// The toolchain root a resolved `std` belongs to — the directory that holds
/// the `std` package, and so the one place `macro_std` is looked for.
///
/// # One root answers for both packages (tracker B346)
///
/// A toolchain is TWO packages, `std` and `macro_std`, and only the first has a
/// discovery path a user can point at: `$VILAN_STD`, `vilan.stdPath`, the
/// ancestor walk for a checkout's `vilan/std`, the embedded std's
/// materialization. `macro_std` has never had one — it is found by walking up
/// from the resolved `std` and looking for a sibling, which reads the
/// filesystem rather than the configuration.
///
/// That is fine as long as it is the SAME root, and the rule here is that it
/// must be: whatever named `std`, `macro_std` comes from the directory holding
/// it and from nowhere else. Falling back to a second root — the binary's
/// embedded toolchain, an ancestor checkout — is the one outcome worse than
/// refusing, because it mixes two std worlds in one compile and the mixture is
/// invisible: B346's repro was a `cp -a` of `vilan/std` whose `diff -r` was
/// empty and which mis-analyzed std anyway.
///
/// So the root is named once, here. [`split_toolchain`] is what a caller asks
/// when the answer is that the root carries only half a toolchain.
pub fn toolchain_root(std: &PackageSpec) -> Option<&Path> {
    std_package_dir(std)?.parent()
}

/// The directory holding the resolved `std`'s own `vilan.toml`.
///
/// Read from where the MANIFEST is, not by counting levels off the source root
/// (tracker N105). `base_root` is `<package>/<the [library] root>`, and that
/// root DEFAULTS to `src` but is declared: a std whose `[library]` says
/// `root = "."` has its package directory as its own source root, and counting
/// one level up from it lands above the package — so `toolchain_root` answered
/// one directory too high, and `macro_std` was looked for beside the toolchain
/// instead of inside it. Nothing in the estate declares it, so the bug was
/// latent; what it would have produced is B346's refusal naming a `macro_std`
/// path that was never the right one to look at, which is worse than no answer
/// at all.
///
/// TWO candidates and no walk: the source root itself (`root = "."`) and its
/// parent (`src`, and every other single-segment root). Bounded deliberately —
/// an unbounded climb would find an enclosing PROJECT's `vilan.toml` for a std
/// that has no manifest of its own and answer with a root holding no toolchain,
/// which is exactly the second-root outcome B346 ruled out. A candidate whose
/// `file_name` is `None` is skipped, which is how `dir.join(".")`'s trailing
/// component is stepped over without normalizing the borrowed path.
///
/// When neither candidate carries a manifest the answer is the old formula, so
/// a std resolved outside a package — [`resolve_std`]'s orphan case — is
/// unchanged.
fn std_package_dir(std: &PackageSpec) -> Option<&Path> {
    std.base_root
        .ancestors()
        .filter(|candidate| candidate.file_name().is_some())
        .take(2)
        .find(|candidate| manifest_is_present(&candidate.join("vilan.toml")))
        .or_else(|| std.base_root.parent())
}

/// Whether a `vilan.toml` is there to be read — on disk, or in the open-document
/// overlay, which under wasm is the only place the toolchain exists at all
/// (the same test [`split_toolchain`] makes of `macro_std`'s manifest).
fn manifest_is_present(manifest: &Path) -> bool {
    manifest.is_file() || crate::analyzer::document_overlay_contains(manifest)
}

/// This toolchain's `macro_std` package directory: `<root>/macro_std`, with
/// `<root>` from [`toolchain_root`]. `None` only when the resolved `std` sits
/// so close to the filesystem root that it has no grandparent.
pub fn macro_std_dir(std: &PackageSpec) -> Option<PathBuf> {
    Some(toolchain_root(std)?.join("macro_std"))
}

/// `Some((std package directory, the `macro_std` path))` when the root that
/// answers for this `std` carries no `macro_std` — a SPLIT toolchain, which is
/// what a `std` copied, packaged or cached away from its own tree leaves
/// behind. `None` when the toolchain is whole, which is the only state that
/// compiles macros.
///
/// The two paths come back because they are what a refusal has to say: "no
/// `macro_std`" names nothing a reader can act on, while "this `std`, that
/// missing `macro_std`" names the mistake and the fix at once.
pub fn split_toolchain(std: &PackageSpec) -> Option<(PathBuf, PathBuf)> {
    let package = std_package_dir(std)?.to_path_buf();
    let macro_std = macro_std_dir(std)?;
    // Buffered counts as present, exactly as it does for a source file: with no
    // filesystem behind the compiler (the wasm build) the toolchain lives
    // entirely in the document overlay, and an `is_file()` gate alone would
    // report every wasm compile as a split toolchain.
    let present = manifest_is_present(&macro_std.join("vilan.toml"));
    (!present).then_some((package, macro_std))
}

/// Builds a [`PackageSpec`] for the `[library]` rooted at `dir`: its base root
/// (default `src`) plus each declared layer (root default `src/<name>`, with the
/// platform patterns it serves), the already-resolved dependency edges, and
/// whether the package is a declared workspace member (E90).
fn library_spec(
    dir: &Path,
    library: &Library,
    dependencies: Vec<(String, usize)>,
    member: bool,
) -> PackageSpec {
    let layers = library
        .layer
        .iter()
        .map(|(name, decl)| {
            let root = decl
                .root
                .clone()
                .unwrap_or_else(|| PathBuf::from("src").join(name));
            let patterns = decl
                .platform
                .iter()
                .filter_map(|token| PlatformPattern::parse(token))
                .flatten()
                .collect();
            Layer {
                name: name.clone(),
                patterns,
                root: dir.join(root),
            }
        })
        .collect();
    PackageSpec {
        base_root: dir.join(library.base_root()),
        layers,
        dependencies,
        surface: true,
        member,
        prelude: library.prelude(),
    }
}

/// Reads, parses, and validates the `vilan.toml` in `directory` (for dependency
/// resolution — warnings are the front-end's concern and are dropped here).
fn load_manifest(directory: &Path) -> Result<Manifest, String> {
    let manifest_path = directory.join("vilan.toml");
    let contents = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    let (manifest, _warnings) = Manifest::parse(&contents)
        .map_err(|error| format!("invalid {}: {error}", manifest_path.display()))?;
    let errors = manifest.validate();
    if !errors.is_empty() {
        return Err(format!(
            "invalid {}:\n  - {}",
            manifest_path.display(),
            errors.join("\n  - ")
        ));
    }
    Ok(manifest)
}

/// The nearest enclosing workspace root of `package_dir` — the closest ancestor
/// (starting at `package_dir` itself) whose `vilan.toml` declares a `[project]`
/// — together with that whole `[project]` declaration: its `packages` (the
/// declared members, E90's carve-out reads them) and its
/// `[project.dependencies]` (the table a member inherits from).
///
/// Two properties are deliberate. **The walk is lazy**: it runs only when a
/// manifest actually writes `project = true` or the resolution has dependency
/// packages to classify as members (E90), so a dependency-free package that
/// inherits nothing reads no file outside its own directory and behaves
/// exactly as it did before inheritance existed. And **membership is not
/// required for inheritance**: as in P2's Q5, `[project] packages` is the
/// *build set*, not a visibility list, so what makes a package a member for
/// inheritance is simply living under the project root. (Demotion is the
/// opposite, by the owner's E90 ruling: there, membership IS the `packages`
/// declaration — see [`workspace_member_dirs`].)
///
/// A `vilan.toml` on the way up that is not a `[project]` (the member's own,
/// a nested package) is skipped; one that cannot be read or parsed stops the
/// walk with that error, since staying quiet would report "no workspace" for a
/// workspace that is merely broken.
fn enclosing_project(package_dir: &Path) -> Result<Option<(PathBuf, Project)>, WorkspaceError> {
    let start = crate::util::canonical_path(package_dir);
    for directory in start.ancestors() {
        let manifest_path = directory.join("vilan.toml");
        if !manifest_path.is_file() {
            continue;
        }
        // Every failure here is a failure of the manifest being read, which is
        // never the one resolution started from — so each is addressed to it.
        let contents = std::fs::read_to_string(&manifest_path).map_err(|error| {
            WorkspaceError::broken(format!("cannot read {}: {error}", manifest_path.display()))
                .declared_in_manifest(&manifest_path)
        })?;
        let (manifest, _warnings) = Manifest::parse(&contents).map_err(|error| {
            WorkspaceError::broken(format!("invalid {}: {error}", manifest_path.display()))
                .declared_in_manifest(&manifest_path)
        })?;
        if manifest.project.is_none() {
            continue;
        }
        // The project root is about to be read for its declarations, so it is
        // held to the same standard as any manifest resolution reads.
        let errors = manifest.validate();
        if !errors.is_empty() {
            return Err(WorkspaceError::broken(format!(
                "invalid {}:\n  - {}",
                manifest_path.display(),
                errors.join("\n  - ")
            ))
            .declared_in_manifest(&manifest_path));
        }
        let project = manifest.project.expect("checked just above");
        return Ok(Some((directory.to_path_buf(), project)));
    }
    Ok(None)
}

/// The canonical directories the workspace enclosing `package_dir` DECLARES as
/// members (`[project] packages`) — the membership test behind E90's demotion
/// carve-out (diagnostics-standard.md C3a): a dependency package resolving to
/// one of these is the user's own code, so the analyzer never demotes it.
/// Empty when no ancestor declares a `[project]`.
///
/// Membership is the declaration and nothing else (the owner's rule): a path
/// dependency living under the project directory but absent from `packages` is
/// external, and a declared member is a member however its edge was written —
/// never a path-containment heuristic. A git dependency can never match: its
/// checkout lives in the cache, which no root would declare.
fn workspace_member_dirs(package_dir: &Path) -> Result<HashSet<PathBuf>, WorkspaceError> {
    Ok(match enclosing_project(package_dir)? {
        Some((project_dir, project)) => project
            .packages
            .iter()
            .map(|member| crate::util::canonical_path(project_dir.join(member)))
            .collect(),
        None => HashSet::new(),
    })
}

/// What a dependency table declares, for an error that has to say what IS
/// available: ``it declares `a`, `b` `` — or that it declares nothing.
fn declared_names(dependencies: &BTreeMap<String, Dependency>) -> String {
    if dependencies.is_empty() {
        return "its `[project.dependencies]` is empty".to_string();
    }
    let names: Vec<String> = dependencies
        .keys()
        .map(|name| format!("`{name}`"))
        .collect();
    format!("its `[project.dependencies]` declares {}", names.join(", "))
}

/// Resolves one package's dependency edges to `(import name, index)` pairs,
/// loading each referenced package (transitively) into `packages`. `index_by_path`
/// dedups a shared dependency; `visiting` is the in-progress stack for cycle
/// detection. Paths are relative to `base_dir` (the depending package's directory)
/// — or, for an inherited declaration, to the workspace root that declared it.
///
/// A **git** dependency is materialized into the cache *here* and then continues
/// down the same path as a local directory — which is why a git dependency
/// needs no machinery of its own: it dedups, cycle-detects, layers and recurses
/// (into its own `path` **and** `git` dependencies) exactly like a path
/// dependency, through this one loop.
fn resolve_dependency_edges(
    dependencies: &BTreeMap<String, Dependency>,
    base_dir: &Path,
    packages: &mut Vec<PackageSpec>,
    index_by_path: &mut HashMap<PathBuf, usize>,
    visiting: &mut HashSet<PathBuf>,
    members: &HashSet<PathBuf>,
    git: &GitDeps,
    // Tier 2's report, accumulated as the walk reads each dependency manifest
    // ([`DependencyHooks`]). Keyed on the canonical directory so a package
    // reached through several edges is one row.
    hook_report: &mut BTreeMap<PathBuf, DependencyHooks>,
) -> Result<Vec<(String, usize)>, WorkspaceError> {
    let mut edges = Vec::new();
    // The enclosing workspace root, read at most once per manifest and only if
    // some declaration actually asks to inherit.
    let mut project: Option<(PathBuf, Project)> = None;
    let mut project_searched = false;
    for (import_name, dependency) in dependencies {
        // `project = true` substitutes the workspace root's declaration — and
        // with it the directory the declaration's `path` is relative to. A path
        // written in `[project.dependencies]` is written from the project root,
        // which is the whole point of declaring it in one place.
        let (declaration, declaration_dir, inherited_from) = match dependency.source() {
            Ok(DependencySource::Inherited) => {
                if !project_searched {
                    project = enclosing_project(base_dir)?;
                    project_searched = true;
                }
                // The two failures below are the MEMBER's: it wrote `project =
                // true` where there is no project, or for a name the project
                // does not declare. They stay addressed to the member manifest,
                // which is where the opt-in that has to change lives.
                let Some((project_dir, root_project)) = &project else {
                    return Err(WorkspaceError::broken(format!(
                        "dependency `{import_name}` sets `project = true`, but `{}` is not \
                         inside a workspace: inheritance reads the `[project.dependencies]` \
                         of the nearest ancestor `vilan.toml` that declares a `[project]`",
                        base_dir.display()
                    )));
                };
                let Some(inherited) = root_project.dependencies.get(import_name) else {
                    return Err(WorkspaceError::broken(format!(
                        "dependency `{import_name}` sets `project = true`, but {} declares \
                         no `{import_name}`; {}",
                        project_dir.join("vilan.toml").display(),
                        declared_names(&root_project.dependencies)
                    )));
                };
                (
                    inherited.clone(),
                    project_dir.clone(),
                    Some(project_dir.join("vilan.toml")),
                )
            }
            _ => (dependency.clone(), base_dir.to_path_buf(), None),
        };
        // Everything from here on resolves *the declaration*, so a failure
        // belongs to the manifest that wrote it — the project root for an
        // inherited dependency, and (already, by omission) this package's own
        // manifest otherwise. Both halves in one place so the diagnostic's
        // address and its wording can never drift apart.
        let attribute = |error: WorkspaceError| match &inherited_from {
            None => error,
            Some(manifest) => error
                .map_message(|message| {
                    format!(
                        "{message}; `{import_name}` is inherited from {}",
                        manifest.display()
                    )
                })
                .declared_in_manifest(manifest),
        };
        // `validate` has already rejected malformed declarations and an
        // inheriting `[project.dependencies]` entry, so only resolvable
        // declarations reach here.
        let dependency_dir = match declaration.source() {
            Ok(DependencySource::Path(relative)) => declaration_dir.join(relative),
            // The registry answers a directory, and from here on it is a path
            // dependency (`local-registry.md` §3.4) — read-only and offline
            // under every policy, the editor's included.
            Ok(DependencySource::Registry { text, requirement }) => {
                let Some(root) = &git.registry_root else {
                    return Err(attribute(WorkspaceError::broken(format!(
                        "dependency `{import_name} = \"{text}\"` is a registry dependency, \
                         and this resolution was given no registry to read"
                    ))));
                };
                crate::registry::resolve(root, import_name, text, &requirement, git.report)
                    .map_err(attribute)?
            }
            Ok(DependencySource::Git(source)) => {
                crate::git_dep::materialize(&source, git, import_name).map_err(|error| {
                    attribute(error.map_message(|message| {
                        format!("git dependency `{import_name}`: {message}")
                    }))
                })?
            }
            Ok(DependencySource::Inherited) | Err(_) => continue,
        };
        // The dedup map's key AND the cycle set's member. Both must be one
        // canonical form (`windows-support.md` §5): a raw-string fallback lets
        // `../lib` and `../lib/.` key two entries for one package, and Windows'
        // `\\?\` prefix would do the same for a mix of on-disk and not-yet-on-disk
        // directories — duplicating a package, or hiding a cycle.
        let canonical = crate::util::canonical_path(&dependency_dir);
        // A grant is a property of the DECLARATION, and one package can be
        // depended on from several manifests — so a second edge that grants
        // has to reach the row the first edge wrote, or a real opt-in would be
        // reported as absent.
        let grants = declaration.grants_build_hooks();
        if let Some(&index) = index_by_path.get(&canonical) {
            if let Some(recorded) = hook_report.get_mut(&canonical) {
                recorded.opted_in |= grants;
            }
            edges.push((import_name.clone(), index));
            continue;
        }
        if !visiting.insert(canonical.clone()) {
            return Err(attribute(WorkspaceError::broken(format!(
                "dependency cycle through `{}`",
                dependency_dir.display()
            ))));
        }
        let manifest = load_manifest(&dependency_dir).map_err(|error| {
            attribute(WorkspaceError::broken(format!(
                "dependency `{import_name}`: {error}"
            )))
        })?;
        // Read here, where the dependency's manifest is already in hand and
        // before it is taken apart below. Whether it is a `[library]` or a
        // `[package]` makes no difference: the question is only whether this
        // dependency asks to run commands on the machine building it.
        if manifest.declares_build_hooks() {
            hook_report.insert(
                canonical.clone(),
                DependencyHooks {
                    name: import_name.clone(),
                    directory: dependency_dir.clone(),
                    opted_in: grants,
                },
            );
        }
        // A dependency is a `[library]` (layered, contract-checked, with a
        // `lib.vl` surface) — or, since platform coloring, a `[package]` (an
        // app): its `src/` modules import by path, its items color
        // inferentially, and reaching an off-platform function is the
        // analyzer's chain diagnostic. This is the blessed client→server
        // service shape (proposal/platform-coloring.md §7.3).
        // Per-package, never inherited (prelude.md §7): a `[package]`
        // dependency resolves under the prelude ITS manifest declares. Read
        // here, before the manifest is taken apart below.
        let package_prelude = manifest
            .package
            .as_ref()
            .map(|package| package.prelude())
            .unwrap_or_default();
        let (library, package_dependencies) = match (&manifest.library, &manifest.package) {
            (Some(_), _) => (Some(manifest.library.unwrap()), None),
            (None, Some(package)) => (None, Some(package.dependencies.clone())),
            (None, None) => {
                return Err(attribute(WorkspaceError::broken(format!(
                    "dependency `{import_name}` at `{}` is not a `[library]` or `[package]`",
                    dependency_dir.display()
                ))));
            }
        };
        // Resolve the library's own dependencies first, so they take lower indices
        // (a valid load order), then record the library itself. Its layered roots (a
        // base plus each declared per-target overlay) come from `library_spec`; a
        // target-specific module being unavailable for the build target is the
        // analyzer's per-module diagnostic at the import (L1), not a resolution error.
        let own_dependencies = library
            .as_ref()
            .map(|library| library.dependencies.clone())
            .or(package_dependencies)
            .unwrap_or_default();
        let dependency_edges = resolve_dependency_edges(
            &own_dependencies,
            &dependency_dir,
            packages,
            index_by_path,
            visiting,
            members,
            git,
            hook_report,
        )?;
        visiting.remove(&canonical);
        let index = packages.len();
        // E90 (diagnostics-standard.md C3a): a dependency that IS a declared
        // workspace member is the user's own code — the analyzer reads this
        // flag to keep the package out of its demotion set. Decided on the
        // same canonical key the dedup uses, by the root manifest's
        // `packages` declaration alone.
        let member = members.contains(&canonical);
        let spec = match &library {
            Some(library) => library_spec(&dependency_dir, library, dependency_edges, member),
            // A `[package]` dependency: base-only over its `src/`, no layers,
            // no `lib.vl` surface.
            None => PackageSpec {
                base_root: dependency_dir.join("src"),
                layers: Vec::new(),
                dependencies: dependency_edges,
                surface: false,
                member,
                prelude: package_prelude,
            },
        };
        packages.push(spec);
        index_by_path.insert(canonical, index);
        edges.push((import_name.clone(), index));
    }
    Ok(edges)
}

/// The refusal for `split = true` outside a browser leg. Route chunks are
/// fetched with `import()` when a navigation advances the route signal
/// (`bundle-splitting.md` §2), so the key means nothing on a process leg —
/// silently ignoring it would leave the author believing a bundle was split.
fn split_needs_a_browser_leg(key: &str, declared: &str) -> String {
    format!(
        "`{key}` applies to a `browser` leg only: route chunks are fetched \
         with `import()` when a navigation advances the route signal, and \
         this leg targets `{declared}`"
    )
}

/// Why `name` is reserved as a package name, if it is. Three of the reserved
/// names are the import roots the toolchain itself owns (spec §4.2's three
/// namespaces). A dependency key under one of them would silently shadow the
/// root (`std`, `macro_std` — the analyzer binds dependency edges before the
/// global roots) or be silently unreachable behind it (`pkg` — the hardcoded
/// self-package root wins); a `[package]` claiming one as its own name stakes
/// the same claim for the day it is depended on or published (std-shape.md
/// §4, L12). `vilan` is the fourth: not an import root today, but the
/// language's own name, held ahead of the official-package namespace decision
/// (kolt.local 026's recorded first step, 2026-08-26) — reserved before any
/// user package can claim it, whichever way that re-ruling lands. `[library]
/// name` deliberately carries NO check: the reserved names are reserved *for*
/// the toolchain's own `[library]` manifests (std is `[library] name =
/// "std"`, likewise macro_std), a context-free validation cannot tell the
/// owner from an impostor, and a library's own name — unlike a dependency key
/// — never binds an import root.
pub(crate) fn reserved_package_name(name: &str) -> Option<&'static str> {
    RESERVED_PACKAGE_NAMES
        .iter()
        .find(|(reserved, _)| *reserved == name)
        .map(|(_, reason)| *reason)
}

/// The reserved set and why each name is reserved — the one enumerable copy,
/// which is what lets the sentence below be checked rather than believed.
const RESERVED_PACKAGE_NAMES: [(&str, &str); 4] = [
    ("std", "the standard library owns it"),
    ("pkg", "it always means the importing package's own modules"),
    ("macro_std", "the macro standard library owns it"),
    ("vilan", "the language owns its own name"),
];

/// The clause every reserved-name refusal carries: the whole set, so a reader
/// who hit one name learns the rule rather than the instance.
///
/// It is a CONSTANT because it forked once (N38). `vilan` joined the set at
/// Order 11, and only the manifest's refusal learned it: the analyzer's
/// sibling refusal — the one for a staged dependency EDGE — went on naming
/// three of the four for two releases, so the same rule reached a reader as two
/// different rules depending on which layer refused. One string, read by both,
/// and [`the_reserved_clause_names_the_whole_set`] holds it against
/// [`RESERVED_PACKAGE_NAMES`] so the set cannot grow past its own sentence
/// again.
pub(crate) const RESERVED_PACKAGE_NAMES_CLAUSE: &str =
    "`std`, `pkg`, `macro_std`, and `vilan` are all reserved";

/// The refusal for a reserved package name: the rule, the whole reserved set,
/// and the one fix (`renamed` names the thing to rename — the package or the
/// dependency).
fn reserved_name_refusal(name: &str, reason: &str, renamed: &str) -> String {
    format!(
        "`{name}` is a reserved package name: {reason} \
         ({RESERVED_PACKAGE_NAMES_CLAUSE}); rename the {renamed}"
    )
}

/// Whether `name` is a valid Vilan identifier: a leading letter or `_`, then
/// letters, digits, or `_`.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Manifest {
        Manifest::parse(text).expect("parses").0
    }

    /// A `{ path = "…" }` declaration, built directly (no TOML round-trip).
    fn path_dependency(path: &str) -> Dependency {
        Dependency::Detailed(DependencyTable {
            version: None,
            registry: None,
            path: Some(PathBuf::from(path)),
            git: None,
            tag: None,
            rev: None,
            branch: None,
            project: None,
            build_hooks: None,
        })
    }

    /// The single dependency of a `[package]` manifest whose `[package.dependencies]`
    /// section is `shapes = <declaration>`.
    fn dependency_declaration(declaration: &str) -> (Manifest, Vec<String>) {
        let manifest = parse(&format!(
            "[package]\nname = \"app\"\n[package.dependencies]\nshapes = {declaration}\n"
        ));
        let errors = manifest.validate();
        (manifest, errors)
    }

    /// The declared dependency's resolved source (panicking if it is malformed).
    fn source_of(manifest: &Manifest) -> DependencySource<'_> {
        manifest.package.as_ref().unwrap().dependencies["shapes"]
            .source()
            .expect("a well-formed declaration")
    }

    #[test]
    fn a_byte_order_marked_manifest_parses_like_its_clean_twin() {
        // "UTF-8 with BOM" is a Windows editor default. A GUARD, not a
        // discriminator: `toml` 0.8 happens to tolerate a leading BOM today
        // (measured), so this pins the guarantee against a parser that does
        // not — and against the strip being dropped.
        let clean = "[package]\nname = \"web\"\ntarget = \"browser\"\n";
        let marked = format!("\u{feff}{clean}");
        let (clean_manifest, clean_warnings) = Manifest::parse(clean).expect("the clean twin");
        let (marked_manifest, marked_warnings) =
            Manifest::parse(&marked).expect("a BOM'd manifest parses");
        assert_eq!(
            marked_manifest.package.as_ref().map(|p| p.name.clone()),
            clean_manifest.package.as_ref().map(|p| p.name.clone())
        );
        assert_eq!(
            marked_manifest
                .package
                .as_ref()
                .and_then(|p| p.resolved_target()),
            Some(Platform::Browser)
        );
        assert_eq!(marked_warnings, clean_warnings);
        assert!(marked_manifest.validate().is_empty());
    }

    #[test]
    fn an_interior_feff_is_still_a_syntax_error() {
        // Only offset 0 is an encoding marker; the strip must not swallow one
        // that appears as content.
        assert!(Manifest::parse("[package]\n\u{feff}name = \"web\"\n").is_err());
    }

    #[test]
    fn one_dependency_reached_by_two_spellings_is_one_package() {
        // The dedup map's key and the cycle set's member go through
        // `util::canonical_path` (windows-support.md §5). Before that, `../lib`
        // and `../lib/.` keyed two entries for one package — and on Windows a
        // `\\?\` mix would do the same.
        let root = std::env::temp_dir().join(format!("vilan-dep-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let library = root.join("lib");
        std::fs::create_dir_all(library.join("src")).expect("create the library");
        std::fs::write(library.join("vilan.toml"), "[library]\nname = \"lib\"\n")
            .expect("manifest");
        std::fs::write(library.join("src").join("lib.vl"), "").expect("lib.vl");
        let application = root.join("app");
        std::fs::create_dir_all(application.join("src")).expect("create the app");

        let mut packages = Vec::new();
        let mut index_by_path = HashMap::new();
        let mut visiting = HashSet::new();
        let mut dependencies = BTreeMap::new();
        dependencies.insert("plain".to_string(), path_dependency("../lib"));
        dependencies.insert("roundabout".to_string(), path_dependency("../lib/./../lib"));
        let edges = resolve_dependency_edges(
            &dependencies,
            &application,
            &mut packages,
            &mut index_by_path,
            &mut visiting,
            &HashSet::new(),
            &GitDeps::cache_only(root.join("unused-git-cache")),
            &mut BTreeMap::new(),
        )
        .expect("both spellings resolve");
        assert_eq!(packages.len(), 1, "one package, not one per spelling");
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].1, edges[1].1, "both edges point at the same index");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn package_defaults() {
        let manifest = parse("[package]\nname = \"math\"\n");
        let package = manifest.package.as_ref().unwrap();
        assert_eq!(package.root(), Path::new("src"));
        assert_eq!(package.entry(), Path::new("main.vl"));
        assert_eq!(package.resolved_target(), None);
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn package_explicit_fields() {
        let manifest = parse(
            "[package]\nname = \"web\"\nroot = \"source\"\nentry = \"app.vl\"\ntarget = \"browser\"\n",
        );
        let package = manifest.package.as_ref().unwrap();
        assert_eq!(package.root(), Path::new("source"));
        assert_eq!(package.entry(), Path::new("app.vl"));
        assert_eq!(package.resolved_target(), Some(Platform::Browser));
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn missing_name_is_an_error() {
        let manifest = parse("[package]\ntarget = \"node\"\n");
        assert!(manifest.validate().iter().any(|e| e.contains("name")));
    }

    #[test]
    fn non_identifier_name_is_an_error() {
        let manifest = parse("[package]\nname = \"my-pkg\"\n");
        assert!(manifest.validate().iter().any(|e| e.contains("identifier")));
    }

    // The reserved package names (L12, std-shape.md §4): `std`, `pkg`, and
    // `macro_std` are the import roots the toolchain owns. Before the refusal,
    // a dependency named `std` silently shadowed the whole standard library
    // (`import std::io::print` stopped resolving), one named `pkg` was silently
    // unreachable behind the self-package root, and one named `macro_std`
    // shadowed the macro world's std — measured 2026-08-24, the plant these
    // pins were proven red against. `vilan` joined the set 2026-08-26
    // (kolt.local 026's recorded first step): not an import root, but the
    // language's own name, held ahead of the official-package namespace
    // re-ruling so no user package claims it first.

    /// The refusal's exact head for `name`, as [`reserved_name_refusal`]
    /// builds it — asserted verbatim so the ledger row's key stays honest.
    ///
    /// Deliberately a SECOND spelling of the sentence rather than a read of
    /// `RESERVED_PACKAGE_NAMES_CLAUSE`: an independent copy is what makes these
    /// pins say anything about the wording at all.
    fn reserved_head(name: &str, reason: &str, renamed: &str) -> String {
        format!(
            "`{name}` is a reserved package name: {reason} (`std`, `pkg`, \
             `macro_std`, and `vilan` are all reserved); rename the {renamed}"
        )
    }

    #[test]
    fn the_reserved_clause_names_the_whole_set() {
        // N38: the set grew and one of its two sentences did not, so the same
        // rule reached a reader as two different rules. The sentence is now
        // held against the set from both directions.
        for (name, _) in RESERVED_PACKAGE_NAMES {
            assert!(
                RESERVED_PACKAGE_NAMES_CLAUSE.contains(&format!("`{name}`")),
                "the reserved set contains `{name}`, but the clause every refusal \
                 carries does not name it: {RESERVED_PACKAGE_NAMES_CLAUSE}"
            );
        }
        let named = RESERVED_PACKAGE_NAMES_CLAUSE.matches('`').count() / 2;
        assert_eq!(
            named,
            RESERVED_PACKAGE_NAMES.len(),
            "the clause names {named} package name(s) and the set has {}: \
             {RESERVED_PACKAGE_NAMES_CLAUSE}",
            RESERVED_PACKAGE_NAMES.len()
        );
    }

    #[test]
    fn a_package_named_std_is_refused() {
        let manifest = parse("[package]\nname = \"std\"\n");
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "std",
                "the standard library owns it",
                "package"
            )]
        );
    }

    #[test]
    fn a_package_named_pkg_is_refused() {
        let manifest = parse("[package]\nname = \"pkg\"\n");
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "pkg",
                "it always means the importing package's own modules",
                "package"
            )]
        );
    }

    #[test]
    fn a_package_named_macro_std_is_refused() {
        let manifest = parse("[package]\nname = \"macro_std\"\n");
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "macro_std",
                "the macro standard library owns it",
                "package"
            )]
        );
    }

    #[test]
    fn a_package_named_vilan_is_refused() {
        let manifest = parse("[package]\nname = \"vilan\"\n");
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "vilan",
                "the language owns its own name",
                "package"
            )]
        );
    }

    #[test]
    fn a_dependency_named_std_is_refused() {
        let manifest = parse(
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             std = { path = \"../std\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "std",
                "the standard library owns it",
                "dependency"
            )]
        );
    }

    #[test]
    fn a_dependency_named_pkg_is_refused() {
        let manifest = parse(
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             pkg = { path = \"../helpers\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "pkg",
                "it always means the importing package's own modules",
                "dependency"
            )]
        );
    }

    #[test]
    fn a_dependency_named_macro_std_is_refused() {
        let manifest = parse(
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             macro_std = { path = \"../macro_std\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "macro_std",
                "the macro standard library owns it",
                "dependency"
            )]
        );
    }

    #[test]
    fn a_dependency_named_vilan_is_refused() {
        let manifest = parse(
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             vilan = { path = \"../vilan\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "vilan",
                "the language owns its own name",
                "dependency"
            )]
        );
    }

    #[test]
    fn a_library_dependency_named_std_is_refused() {
        let manifest = parse(
            "[library]\nname = \"helpers\"\n[library.dependencies]\n\
             std = { path = \"../std\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "std",
                "the standard library owns it",
                "dependency"
            )]
        );
    }

    #[test]
    fn a_project_dependency_named_std_is_refused() {
        // The workspace root's table is the one members inherit FROM, so a
        // reserved key there would hand every opted-in member the shadowing.
        let manifest = parse(
            "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
             std = { path = \"std\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(
            errors,
            vec![reserved_head(
                "std",
                "the standard library owns it",
                "dependency"
            )]
        );
    }

    #[test]
    fn a_reserved_dependency_with_a_broken_source_reports_both_problems() {
        // Different root causes, both actionable: the name is reserved AND the
        // declaration pins nothing.
        let manifest = parse(
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             std = { git = \"https://example.com/repo\" }\n",
        );
        let errors = manifest.validate();
        assert_eq!(errors.len(), 2, "both problems report: {errors:?}");
        assert!(errors[0].contains("reserved package name"));
        assert!(errors[1].contains("no point to pin"));
    }

    #[test]
    fn a_library_named_std_is_the_standard_librarys_own_shape() {
        // `[library] name` deliberately carries no reserved check: std itself
        // is `[library] name = "std"` (likewise macro_std), and a library's
        // own name — unlike a dependency key — never binds an import root.
        let std_manifest = parse("[library]\nname = \"std\"\n");
        assert!(std_manifest.validate().is_empty());
        let macro_std_manifest = parse("[library]\nname = \"macro_std\"\n");
        assert!(macro_std_manifest.validate().is_empty());
    }

    #[test]
    fn a_near_miss_of_a_reserved_name_is_not_refused() {
        // Exact match only: `stdx`, `std_helpers`, `pkg_tools`,
        // `macro_stdlib`, `vilan_ui` are ordinary names.
        let manifest = parse(
            "[package]\nname = \"stdx\"\n[package.dependencies]\n\
             std_helpers = { path = \"../std_helpers\" }\n\
             pkg_tools = { path = \"../pkg_tools\" }\n\
             macro_stdlib = { path = \"../macro_stdlib\" }\n\
             vilan_ui = { path = \"../vilan_ui\" }\n",
        );
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn a_legal_dependency_name_still_resolves_end_to_end() {
        // The refusal sits on `Manifest::validate`, which every
        // `resolve_workspace` rides — so the complement is pinned through the
        // real resolution path, not just `validate()`.
        let root = workspace_tree(
            "legal-name-loads",
            &[
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { path = \"../shapes\" }\n",
                ),
                ("app/src/main.vl", ""),
                ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
                ("shapes/src/lib.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("a legal name resolves");
        assert_eq!(workspace.packages.len(), 1);
        assert_eq!(workspace.entry_dependencies.len(), 1);
        assert_eq!(workspace.entry_dependencies[0].0, "shapes");
        assert!(
            !workspace.packages[0].member,
            "no enclosing `[project]`, so no member (E90)"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reserved_dependency_name_is_refused_through_resolution_too() {
        // The same channel, refusing: `resolve_workspace` never resolves a
        // manifest `validate` rejects, so the CLI and the editor both see the
        // refusal before any dependency work happens.
        let root = workspace_tree(
            "reserved-name-refuses",
            &[
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     std = { path = \"../shapes\" }\n",
                ),
                ("app/src/main.vl", ""),
                ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
                ("shapes/src/lib.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("a reserved name refuses");
        assert!(!error.is_unfetched());
        assert!(
            error.message().contains("`std` is a reserved package name"),
            "unexpected message: {}",
            error.message()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_target_is_an_error() {
        let manifest = parse("[package]\nname = \"x\"\ntarget = \"nodejs\"\n");
        assert!(manifest.validate().iter().any(|e| e.contains("target")));
    }

    #[test]
    fn target_none_is_valid() {
        let manifest = parse("[package]\nname = \"common\"\ntarget = \"none\"\n");
        assert_eq!(
            manifest.package.as_ref().unwrap().resolved_target(),
            Some(Platform::None)
        );
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn deno_target_is_valid() {
        let manifest = parse("[package]\nname = \"svc\"\ntarget = \"deno\"\n");
        assert_eq!(
            manifest.package.as_ref().unwrap().resolved_target(),
            Platform::parse("deno").ok()
        );
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn library_layer_serving_deno_is_valid() {
        let manifest =
            parse("[library]\nname = \"x\"\n[library.layer.deno]\nplatform = [\"deno\"]\n");
        assert!(manifest.validate().is_empty());
    }

    /// Whether any layer in `spec` serves a platform matching `pattern`.
    fn serves(spec: &PackageSpec, pattern: PlatformPattern) -> bool {
        spec.layers
            .iter()
            .any(|layer| layer.patterns.contains(&pattern))
    }

    #[test]
    fn resolve_std_reads_manifest_layers() {
        // The real `std` library declares `process`/`browser` layers in its manifest.
        let std = resolve_std(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std"));
        assert!(std.base_root.ends_with("std/src"));
        assert!(serves(&std, PlatformPattern::Node { version: None }));
        assert!(serves(&std, PlatformPattern::Browser));
    }

    #[test]
    fn resolve_std_without_manifest_is_base_only() {
        // Pointing at a bare source root whose parent is NOT a library (a
        // truly orphan directory) yields a base-only library: the directory
        // is the base layer and there are no platform overlays. (A source
        // root INSIDE a real library package is forgiven up to the package —
        // see `resolve_std_forgives_a_source_root_path`.)
        let orphan = std::env::temp_dir().join("vilan_manifest_orphan_std");
        let _ = std::fs::create_dir_all(&orphan);
        let std = resolve_std(&orphan);
        assert_eq!(std.base_root, orphan);
        assert!(std.layers.is_empty());
    }

    #[test]
    fn package_and_project_are_mutually_exclusive() {
        let manifest = parse("[package]\nname = \"x\"\n[project]\npackages = []\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("exactly one"))
        );
    }

    #[test]
    fn package_and_library_are_mutually_exclusive() {
        let manifest = parse("[package]\nname = \"x\"\n[library]\nname = \"y\"\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("exactly one"))
        );
    }

    #[test]
    fn library_with_layer_is_valid() {
        let manifest = parse(
            "[library]\nname = \"geometry\"\n[library.layer.process]\nplatform = [\"@process\"]\n",
        );
        let library = manifest.library.as_ref().unwrap();
        assert_eq!(library.base_root(), Path::new("src"));
        assert!(library.layer.contains_key("process"));
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn library_missing_name_is_an_error() {
        let manifest = parse("[library]\n");
        assert!(manifest.validate().iter().any(|e| e.contains("name")));
    }

    #[test]
    fn library_layer_without_platform_is_an_error() {
        // A layer must declare the platforms it serves — the layer *name* is free
        // (it doesn't imply a platform), so an empty `platform` is ambiguous.
        let manifest = parse("[library]\nname = \"x\"\n[library.layer.weird]\nroot = \"w\"\n");
        assert!(manifest.validate().iter().any(|e| e.contains("weird")));
    }

    #[test]
    fn unknown_library_layer_platform_is_an_error() {
        let manifest =
            parse("[library]\nname = \"x\"\n[library.layer.l]\nplatform = [\"nodejs\"]\n");
        assert!(manifest.validate().iter().any(|e| e.contains("nodejs")));
    }

    #[test]
    fn neither_section_is_an_error() {
        let manifest = parse("[build]\npreset = \"release\"\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("must declare"))
        );
    }

    // ── registry dependencies (proposal local-registry.md) ──
    //
    // The declaration half: both spellings validate and carry the parsed
    // prefix; each malformed one names its mistake. The resolution half is
    // below, beside the workspace tests, and the registry's own behavior (the
    // table of §3.3, links, misses) is `registry.rs`'s.

    #[test]
    fn a_bare_version_is_a_registry_dependency() {
        let (manifest, errors) = dependency_declaration("\"0.1\"");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            matches!(
                source_of(&manifest),
                DependencySource::Registry {
                    text: "0.1",
                    requirement: crate::registry::Requirement::Minor(0, 1)
                }
            ),
            "expected a registry source"
        );
    }

    #[test]
    fn the_table_form_of_a_version_means_the_same() {
        let (manifest, errors) = dependency_declaration("{ version = \"*\" }");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(matches!(
            source_of(&manifest),
            DependencySource::Registry {
                text: "*",
                requirement: crate::registry::Requirement::Any
            }
        ));
        // ...and it carries the build-hooks grant like any table.
        let (manifest, errors) =
            dependency_declaration("{ version = \"0.1.3\", build-hooks = true }");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(manifest.package.as_ref().unwrap().dependencies["shapes"].grants_build_hooks());
    }

    #[test]
    fn a_named_registry_stays_refused() {
        for declaration in [
            "{ version = \"1.2\", registry = \"crates\" }",
            "{ registry = \"crates\" }",
        ] {
            let (_, errors) = dependency_declaration(declaration);
            assert!(
                errors.iter().any(|error| error.contains(
                    "dependency `shapes` names the registry `crates`, and there is only the \
                     local one"
                )),
                "{declaration}: {errors:?}"
            );
        }
    }

    #[test]
    fn a_requirement_that_is_not_a_prefix_is_refused() {
        for requirement in ["^1.2", ">=1", "1.2.*", "", "v1", "1.2.3-beta"] {
            let (_, errors) = dependency_declaration(&format!("\"{requirement}\""));
            assert!(
                errors.iter().any(|error| error.contains(&format!(
                    "dependency `shapes` has the version requirement `{requirement}`, which \
                     is not a version prefix"
                ))),
                "{requirement}: {errors:?}"
            );
        }
    }

    #[test]
    fn a_declaration_with_no_source_is_refused() {
        for declaration in ["{}", "{ build-hooks = true }"] {
            let (_, errors) = dependency_declaration(declaration);
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("dependency `shapes` declares no source")),
                "{declaration}: {errors:?}"
            );
        }
    }

    #[test]
    fn a_registry_dependency_key_must_be_a_library_name() {
        let manifest =
            parse("[package]\nname = \"x\"\n[package.dependencies]\n\"../escape\" = \"1.2\"\n");
        assert!(
            manifest.validate().iter().any(|error| error
                .contains("registry dependency `../escape` is not a library name (an identifier)")),
            "{:?}",
            manifest.validate()
        );
    }

    #[test]
    fn a_library_version_is_three_numbers() {
        let accepted = parse("[library]\nname = \"shapes\"\nversion = \"0.1.0\"\n");
        assert!(accepted.validate().is_empty(), "{:?}", accepted.validate());
        assert_eq!(accepted.library.unwrap().version.as_deref(), Some("0.1.0"));
        for refused in ["0.1", "1", "0.1.0-beta", "01.2.3", "latest"] {
            let manifest = parse(&format!(
                "[library]\nname = \"shapes\"\nversion = \"{refused}\"\n"
            ));
            assert!(
                manifest
                    .validate()
                    .iter()
                    .any(|error| error.contains(&format!(
                        "`[library] version` must be three numbers, `MAJOR.MINOR.PATCH` with no \
                     leading zeros (got `{refused}`)"
                    ))),
                "{refused}: {:?}",
                manifest.validate()
            );
        }
    }

    // ── git dependencies (proposal/distribution.md §5) ──
    //
    // The declaration matrix, one case per test: what a git dependency may say,
    // and — for each way of saying it wrong — that the manifest says so cleanly
    // instead of resolving something surprising.

    #[test]
    fn a_git_dependency_pinned_to_a_tag_is_accepted() {
        let (manifest, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", tag = \"v1.2.0\" }",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let DependencySource::Git(source) = source_of(&manifest) else {
            panic!("expected a git source");
        };
        assert_eq!(source.url, "https://example.com/org/shapes");
        assert_eq!(source.reference, GitRef::Tag("v1.2.0".to_string()));
    }

    #[test]
    fn a_git_dependency_pinned_to_a_rev_is_accepted() {
        let (manifest, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", rev = \"0123456789abcdef0123456789abcdef01234567\" }",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let DependencySource::Git(source) = source_of(&manifest) else {
            panic!("expected a git source");
        };
        assert_eq!(
            source.reference,
            GitRef::Rev("0123456789abcdef0123456789abcdef01234567".to_string())
        );
    }

    #[test]
    fn a_git_dependency_setting_both_tag_and_rev_is_an_error() {
        let (_, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", tag = \"v1\", rev = \"0123456\" }",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("dependency `shapes`")
                    && error.contains("both `tag` and `rev`")
                    && error.contains("exactly one point")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_git_dependency_pinning_nothing_is_an_error() {
        let (_, errors) = dependency_declaration("{ git = \"https://example.com/org/shapes\" }");
        assert!(
            errors.iter().any(|error| error.contains("no point to pin")
                && error.contains("tag")
                && error.contains("rev")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_branch_is_an_error_that_steers_to_tag_or_rev() {
        // The one deliberate omission of v1: a branch moves, so it pins
        // nothing. The error has to say what to write instead.
        let (_, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", branch = \"main\" }",
        );
        assert!(
            errors.iter().any(|error| error.contains("branch `main`")
                && error.contains("tag = \"v1.2.0\"")
                && error.contains("rev = \"<commit sha>\"")),
            "{errors:?}"
        );
    }

    #[test]
    fn git_and_path_together_is_an_error() {
        let (_, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", tag = \"v1\", path = \"../shapes\" }",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("both `git` and `path`")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_version_alongside_git_is_an_error() {
        // There is no resolver, so a `version` next to a `git` would be a
        // silently ignored constraint — the exact thing a manifest error is for.
        let (_, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", tag = \"v1\", version = \"1.2\" }",
        );
        assert!(
            errors.iter().any(
                |error| error.contains("`version`/`registry`") && error.contains("`tag`/`rev`")
            ),
            "{errors:?}"
        );
    }

    #[test]
    fn a_rev_that_is_not_a_commit_sha_is_an_error() {
        let (_, errors) =
            dependency_declaration("{ git = \"https://example.com/org/shapes\", rev = \"main\" }");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("not a commit SHA") && error.contains("goes in `tag`")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_tag_that_would_read_as_a_git_option_is_an_error() {
        // `--upload-pack=…` as a "tag" must never reach the command line.
        let (_, errors) = dependency_declaration(
            "{ git = \"https://example.com/org/shapes\", tag = \"--upload-pack=touch owned\" }",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("not a usable git tag name")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_git_url_that_would_read_as_a_git_option_is_an_error() {
        let (_, errors) =
            dependency_declaration("{ git = \"--upload-pack=touch owned\", tag = \"v1\" }");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("not a repository URL")),
            "{errors:?}"
        );
        let (_, empty) = dependency_declaration("{ git = \"\", tag = \"v1\" }");
        assert!(
            empty
                .iter()
                .any(|error| error.contains("not a repository URL")),
            "{empty:?}"
        );
    }

    #[test]
    fn a_git_key_without_git_is_an_error() {
        for (key, declaration) in [
            ("tag", "{ path = \"../shapes\", tag = \"v1\" }"),
            ("rev", "{ path = \"../shapes\", rev = \"0123456\" }"),
            ("branch", "{ path = \"../shapes\", branch = \"main\" }"),
        ] {
            let (_, errors) = dependency_declaration(declaration);
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains(&format!("declares `{key}` without `git`"))),
                "{declaration}: {errors:?}"
            );
        }
    }

    /// Writes a cache entry by hand: a `[library]` checkout at exactly the key
    /// `source` hashes to. Everything the cache does at *read* time flows
    /// through this — no git, no network.
    fn seed_cache_entry(cache_root: &Path, source: &crate::git_dep::GitSource, name: &str) {
        let entry = crate::git_dep::entry_path(cache_root, source);
        std::fs::create_dir_all(entry.join("src")).expect("create the cache entry");
        std::fs::write(
            entry.join("vilan.toml"),
            format!("[library]\nname = \"{name}\"\n"),
        )
        .expect("the checkout's manifest");
        std::fs::write(entry.join("src").join("lib.vl"), "").expect("the checkout's lib.vl");
    }

    #[test]
    fn a_warm_cache_resolves_a_git_dependency_with_no_network_at_all() {
        // The offline guarantee, and the editor's policy in one: `CacheOnly`
        // never fetches, and the URL below is unreachable by construction — so
        // a resolved workspace can only have come from the cache.
        let root = std::env::temp_dir().join(format!("vilan-git-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache = root.join("cache");
        let source = crate::git_dep::GitSource {
            url: "https://example.invalid/org/shapes".to_string(),
            reference: GitRef::Tag("v1.2.0".to_string()),
        };
        seed_cache_entry(&cache, &source, "shapes");
        let application = root.join("app");
        std::fs::create_dir_all(application.join("src")).expect("create the app");
        std::fs::write(
            application.join("vilan.toml"),
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             shapes = { git = \"https://example.invalid/org/shapes\", tag = \"v1.2.0\" }\n",
        )
        .expect("the app manifest");

        let workspace = resolve_workspace(&application, &GitDeps::cache_only(&cache))
            .expect("a warm cache resolves offline");
        assert_eq!(workspace.packages.len(), 1);
        assert_eq!(workspace.entry_dependencies.len(), 1);
        assert_eq!(workspace.entry_dependencies[0].0, "shapes");
        assert!(
            workspace.packages[0]
                .base_root
                .starts_with(crate::git_dep::entry_path(&cache, &source)),
            "the dependency's source root is the cached checkout: {:?}",
            workspace.packages[0].base_root
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cold_cache_under_the_editors_policy_is_a_steer_not_a_fetch() {
        // What the language server does with an unfetched dependency: it says
        // so, and it touches nothing (no directory, no `git`, no network).
        let root = std::env::temp_dir().join(format!("vilan-git-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache = root.join("cache");
        let application = root.join("app");
        std::fs::create_dir_all(application.join("src")).expect("create the app");
        std::fs::write(
            application.join("vilan.toml"),
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             shapes = { git = \"https://example.invalid/org/shapes\", tag = \"v1.2.0\" }\n",
        )
        .expect("the app manifest");

        let error = resolve_workspace(&application, &GitDeps::cache_only(&cache))
            .expect_err("a cold cache-only resolution fails");
        assert!(error.is_unfetched(), "a cache miss is not a fault: {error}");
        assert!(
            error.message().contains("git dependency `shapes`"),
            "{error}"
        );
        assert!(
            error.message().contains("not in the local cache"),
            "{error}"
        );
        assert!(error.message().contains("vilan build"), "{error}");
        assert!(!cache.exists(), "cache-only must not create the cache root");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── `[project.dependencies]` inheritance (proposal/distribution.md §5's
    // riders; the P2 Q4 deferral) ──
    //
    // The shape: a workspace root declares a dependency once, and a member opts
    // IN per dependency with `project = true`. Nothing is inherited implicitly,
    // so there is no shadowing question to answer — a member either inherits or
    // declares, never both, and `validate` says so.

    /// Writes `files` (relative path → contents) under a fresh temp directory
    /// named after `label`, returning the root. Directories are created as
    /// needed, so a whole workspace is one literal.
    fn workspace_tree(label: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("vilan-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (relative, contents) in files {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("a parent directory"))
                .expect("create the directory");
            std::fs::write(&path, contents).expect("write the file");
        }
        root
    }

    /// A `[library]` package's two files at `directory`, for a tree literal.
    /// The library's name is the directory's last segment.
    fn library_files(directory: &str) -> [(String, String); 2] {
        let name = directory.rsplit('/').next().expect("a last segment");
        [
            (
                format!("{directory}/vilan.toml"),
                format!("[library]\nname = \"{name}\"\n"),
            ),
            (format!("{directory}/src/lib.vl"), String::new()),
        ]
    }

    #[test]
    fn a_member_inherits_the_projects_declaration_by_opting_in() {
        let root = workspace_tree(
            "inherit-optin",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = { path = \"shapes\" }\n",
                ),
                ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
                ("shapes/src/lib.vl", ""),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("the member inherits `shapes`");
        assert_eq!(workspace.entry_dependencies.len(), 1);
        assert_eq!(workspace.entry_dependencies[0].0, "shapes");
        assert_eq!(workspace.packages.len(), 1);
        assert!(
            workspace.packages[0]
                .base_root
                .ends_with(Path::new("shapes").join("src")),
            "{:?}",
            workspace.packages[0].base_root
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A registry at `<root>/registry` holding `shapes` at each of `versions`
    /// (each a `[library]` whose `version` matches its directory), plus the
    /// sources a resolution of `app` can configure against it.
    fn registry_with(root: &Path, versions: &[&str]) -> GitDeps {
        let registry = root.join("registry");
        for version in versions {
            let entry = registry.join("shapes").join(version);
            std::fs::create_dir_all(entry.join("src")).expect("create the entry");
            std::fs::write(
                entry.join("vilan.toml"),
                format!("[library]\nname = \"shapes\"\nversion = \"{version}\"\n"),
            )
            .expect("write the entry's manifest");
            std::fs::write(entry.join("src/lib.vl"), "").expect("write the entry's lib.vl");
        }
        GitDeps::cache_only(root.join("unused-git-cache")).with_registry(registry)
    }

    #[test]
    fn a_registry_dependency_resolves_to_the_highest_match_as_a_path_dependency() {
        let root = workspace_tree(
            "registry-resolve",
            &[
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\nshapes = \"0.1\"\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let sources = registry_with(&root, &["0.1.0", "0.1.2", "0.2.0"]);
        let workspace = resolve_workspace(&root.join("app"), &sources).expect("it resolves");
        assert_eq!(workspace.entry_dependencies.len(), 1);
        assert_eq!(workspace.entry_dependencies[0].0, "shapes");
        assert!(
            workspace.packages[0]
                .base_root
                .ends_with(Path::new("shapes").join("0.1.2").join("src")),
            "{:?}",
            workspace.packages[0].base_root
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_registry_miss_is_a_broken_resolution_naming_the_command() {
        let root = workspace_tree(
            "registry-miss",
            &[
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { version = \"0.3\" }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let sources = registry_with(&root, &["0.2.0"]);
        let error = resolve_workspace(&root.join("app"), &sources).expect_err("a miss");
        assert!(!error.is_unfetched(), "{error}");
        assert!(
            error
                .message()
                .starts_with("dependency `shapes = \"0.3\"`: no version 0.3.x of `shapes`")
                && error.message().contains("(it has 0.2.0)")
                && error.message().contains("vilan registry add"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_resolution_given_no_registry_reads_none() {
        // Every caller states its registry, as it states its git policy: a
        // resolution handed none must not go looking for the user's.
        let root = workspace_tree(
            "registry-none",
            &[
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\nshapes = \"0.1\"\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("no registry");
        assert!(
            error.message().contains("was given no registry to read"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_member_inherits_a_registry_dependency_from_the_project() {
        // R6: declared like a path dependency at the root, taken with
        // `project = true` — no new rule.
        let root = workspace_tree(
            "registry-inherit",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = \"0\"\n",
                ),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let sources = registry_with(&root, &["0.1.0", "0.4.1"]);
        let workspace = resolve_workspace(&root.join("app"), &sources).expect("it inherits");
        assert_eq!(workspace.entry_dependencies[0].0, "shapes");
        assert!(
            workspace.packages[0]
                .base_root
                .ends_with(Path::new("shapes").join("0.4.1").join("src")),
            "{:?}",
            workspace.packages[0].base_root
        );
        // ...and a miss through inheritance is addressed to the project root.
        std::fs::write(
            root.join("vilan.toml"),
            "[project]\npackages = [\"app\"]\n[project.dependencies]\nshapes = \"9\"\n",
        )
        .unwrap();
        let error = resolve_workspace(&root.join("app"), &sources).expect_err("a miss");
        // The canonical spelling, as the resolution reports it: a Windows
        // temp directory reads in its short form (`RUNNER~1`) until it is
        // canonicalized.
        assert_eq!(
            error.declared_in(),
            Some(
                crate::util::canonical_path(&root)
                    .join("vilan.toml")
                    .as_path()
            ),
            "{error}"
        );
        assert!(error.message().contains("is inherited from"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_inherited_path_is_relative_to_the_project_root_not_the_member() {
        // THE base-directory rule, pinned against a decoy: `path = "shapes"` in
        // `[project.dependencies]` is written from the project root, so a
        // same-named library sitting next to the member must NOT be the one
        // that resolves. (Without the rule the decoy wins, silently.)
        let mut files: Vec<(String, String)> = vec![
            (
                "vilan.toml".to_string(),
                "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                 shapes = { path = \"shapes\" }\n"
                    .to_string(),
            ),
            (
                "app/vilan.toml".to_string(),
                "[package]\nname = \"app\"\n[package.dependencies]\n\
                 shapes = { project = true }\n"
                    .to_string(),
            ),
            ("app/src/main.vl".to_string(), String::new()),
        ];
        files.extend(library_files("shapes"));
        files.extend(library_files("app/shapes"));
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
            .collect();
        let root = workspace_tree("inherit-basedir", &borrowed);

        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("the inherited path resolves");
        let resolved = &workspace.packages[0].base_root;
        assert!(
            resolved.starts_with(crate::util::canonical_path(&root).join("shapes"))
                || resolved.starts_with(root.join("shapes")),
            "expected the project root's `shapes`, got {resolved:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_git_dependency_inherits_identically() {
        // Inheritance substitutes the DECLARATION, whatever kind it is — a git
        // dependency needs nothing of its own (and the warm cache keeps this
        // offline).
        let root = workspace_tree(
            "inherit-git",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = { git = \"https://example.invalid/org/shapes\", tag = \"v1.2.0\" }\n",
                ),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let cache = root.join("cache");
        let source = crate::git_dep::GitSource {
            url: "https://example.invalid/org/shapes".to_string(),
            reference: GitRef::Tag("v1.2.0".to_string()),
        };
        seed_cache_entry(&cache, &source, "shapes");

        let workspace = resolve_workspace(&root.join("app"), &GitDeps::cache_only(&cache))
            .expect("the inherited git dependency resolves from the warm cache");
        assert_eq!(workspace.entry_dependencies.len(), 1);
        assert!(
            workspace.packages[0]
                .base_root
                .starts_with(crate::git_dep::entry_path(&cache, &source)),
            "{:?}",
            workspace.packages[0].base_root
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dependency_of_a_member_inherits_from_the_same_project() {
        // Inheritance lives in the general edge loop, not in a special case for
        // the entry package: a library inside the workspace opts in the same
        // way, and its own inherited path is relative to the project root too.
        let root = workspace_tree(
            "inherit-transitive",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = { path = \"shapes\" }\n",
                ),
                ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
                ("shapes/src/lib.vl", ""),
                (
                    "middle/vilan.toml",
                    "[library]\nname = \"middle\"\n[library.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("middle/src/lib.vl", ""),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     middle = { path = \"../middle\" }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("the library's own inherited dependency resolves");
        assert_eq!(workspace.packages.len(), 2, "shapes and middle");
        let middle = workspace
            .packages
            .iter()
            .find(|spec| spec.base_root.ends_with(Path::new("middle").join("src")))
            .expect("middle is in the workspace");
        assert_eq!(
            middle.dependencies.len(),
            1,
            "middle depends on the inherited shapes"
        );
        assert_eq!(middle.dependencies[0].0, "shapes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_member_that_does_not_opt_in_inherits_nothing() {
        // Inheritance is ADDITIVE and opt-in: declaring dependencies at the
        // workspace root changes nothing for a member that never asks — which
        // is also why there is no shadowing rule to learn.
        let root = workspace_tree(
            "inherit-optout",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = { path = \"shapes\" }\n",
                ),
                ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
                ("shapes/src/lib.vl", ""),
                ("app/vilan.toml", "[package]\nname = \"app\"\n"),
                ("app/src/main.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("resolves");
        assert!(workspace.entry_dependencies.is_empty());
        assert!(workspace.packages.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_members_own_declaration_of_the_same_name_is_the_one_that_resolves() {
        // The "override" question, answered by construction: a member that
        // declares its own `shapes` never consults the project's, because
        // inheritance only happens where `project = true` is written.
        let mut files: Vec<(String, String)> = vec![
            (
                "vilan.toml".to_string(),
                "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                 shapes = { path = \"shapes\" }\n"
                    .to_string(),
            ),
            (
                "app/vilan.toml".to_string(),
                "[package]\nname = \"app\"\n[package.dependencies]\n\
                 shapes = { path = \"own_shapes\" }\n"
                    .to_string(),
            ),
            ("app/src/main.vl".to_string(), String::new()),
        ];
        files.extend(library_files("shapes"));
        files.extend(library_files("app/own_shapes"));
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
            .collect();
        let root = workspace_tree("inherit-own", &borrowed);

        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("resolves");
        assert!(
            workspace.packages[0]
                .base_root
                .ends_with(Path::new("own_shapes").join("src")),
            "{:?}",
            workspace.packages[0].base_root
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // --- E90 (diagnostics-standard.md C3a): workspace membership ---
    // A dependency package that IS a declared member of the entry's enclosing
    // `[project]` resolves with `member: true` — the flag the analyzer's
    // demotion carve-out reads. Membership is the root manifest's `packages`
    // declaration, never a path test.

    #[test]
    fn a_declared_project_member_resolves_flagged_as_a_member() {
        let root = workspace_tree(
            "member-declared",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\", \"common\"]\n",
                ),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     common = { path = \"../common\" }\n",
                ),
                ("app/src/main.vl", ""),
                ("common/vilan.toml", "[library]\nname = \"common\"\n"),
                ("common/src/lib.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("a member workspace resolves");
        assert_eq!(workspace.packages.len(), 1);
        assert!(
            workspace.packages[0].member,
            "`common` is in `[project] packages`, so its spec is a member"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unlisted_path_dependency_under_the_project_root_is_not_a_member() {
        // The "never by path" half of the owner's rule: `common` LIVES inside
        // the project directory, but the root's `packages` does not declare
        // it — path containment must not make it a member.
        let root = workspace_tree(
            "member-unlisted",
            &[
                ("vilan.toml", "[project]\npackages = [\"app\"]\n"),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     common = { path = \"../common\" }\n",
                ),
                ("app/src/main.vl", ""),
                ("common/vilan.toml", "[library]\nname = \"common\"\n"),
                ("common/src/lib.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("resolves");
        assert_eq!(workspace.packages.len(), 1);
        assert!(
            !workspace.packages[0].member,
            "an undeclared directory is external, wherever it lives"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_git_dependency_is_never_a_member() {
        // A git dependency materializes into the cache, which no `[project]`
        // declares — so even inside a workspace it stays external and keeps
        // the E84 demotion.
        let root = std::env::temp_dir().join(format!("vilan-member-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache = root.join("cache");
        let source = crate::git_dep::GitSource {
            url: "https://example.invalid/org/shapes".to_string(),
            reference: GitRef::Tag("v1.0.0".to_string()),
        };
        seed_cache_entry(&cache, &source, "shapes");
        std::fs::create_dir_all(root.join("app").join("src")).expect("create the app");
        std::fs::write(root.join("vilan.toml"), "[project]\npackages = [\"app\"]\n")
            .expect("the project manifest");
        std::fs::write(
            root.join("app").join("vilan.toml"),
            "[package]\nname = \"app\"\n[package.dependencies]\n\
             shapes = { git = \"https://example.invalid/org/shapes\", tag = \"v1.0.0\" }\n",
        )
        .expect("the app manifest");
        let workspace = resolve_workspace(&root.join("app"), &GitDeps::cache_only(&cache))
            .expect("a warm cache resolves");
        assert_eq!(workspace.packages.len(), 1);
        assert!(
            !workspace.packages[0].member,
            "a cached checkout is nobody's member"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_member_inherited_from_the_project_root_is_still_a_member() {
        // Membership rides the resolved DIRECTORY, not the edge's spelling: a
        // member reached through `project = true` inheritance canonicalizes to
        // the same declared directory a direct path edge would.
        let root = workspace_tree(
            "member-inherited",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\", \"common\"]\n[project.dependencies]\n\
                     common = { path = \"common\" }\n",
                ),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     common = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
                ("common/vilan.toml", "[library]\nname = \"common\"\n"),
                ("common/src/lib.vl", ""),
            ],
        );
        let workspace = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("resolves");
        assert_eq!(workspace.packages.len(), 1);
        assert!(
            workspace.packages[0].member,
            "the inherited edge resolves to the declared member directory"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_nearest_enclosing_project_is_the_one_inherited_from() {
        // Nested workspaces: the walk stops at the FIRST ancestor that declares
        // a `[project]`, so an inner workspace's declarations win over an outer
        // one's — the ordering-sensitive case of the ancestor walk.
        let mut files: Vec<(String, String)> = vec![
            (
                "vilan.toml".to_string(),
                "[project]\npackages = []\n[project.dependencies]\n\
                 shapes = { path = \"outer_shapes\" }\n"
                    .to_string(),
            ),
            (
                "inner/vilan.toml".to_string(),
                "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                 shapes = { path = \"inner_shapes\" }\n"
                    .to_string(),
            ),
            (
                "inner/app/vilan.toml".to_string(),
                "[package]\nname = \"app\"\n[package.dependencies]\n\
                 shapes = { project = true }\n"
                    .to_string(),
            ),
            ("inner/app/src/main.vl".to_string(), String::new()),
        ];
        files.extend(library_files("outer_shapes"));
        files.extend(library_files("inner/inner_shapes"));
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
            .collect();
        let root = workspace_tree("inherit-nested", &borrowed);

        let workspace = resolve_workspace(
            &root.join("inner").join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect("resolves");
        assert!(
            workspace.packages[0]
                .base_root
                .ends_with(Path::new("inner_shapes").join("src")),
            "{:?}",
            workspace.packages[0].base_root
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opting_in_to_an_undeclared_name_names_the_projects_set() {
        let root = workspace_tree(
            "inherit-undeclared",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     geometry = { path = \"geometry\" }\n",
                ),
                ("geometry/vilan.toml", "[library]\nname = \"geometry\"\n"),
                ("geometry/src/lib.vl", ""),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("nothing to inherit");
        assert!(
            !error.is_unfetched(),
            "a manifest mistake, not a cold cache"
        );
        let message = error.message();
        assert!(message.contains("dependency `shapes`"), "{message}");
        assert!(message.contains("declares no `shapes`"), "{message}");
        assert!(
            message.contains("`[project.dependencies]` declares `geometry`"),
            "{message}"
        );
        // The member wrote the opt-in, so the member is where it is fixed.
        assert_eq!(error.declared_in(), None, "{message}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_inherited_declaration_is_addressed_to_the_project() {
        // distribution.md §7's S5 residual: the member's manifest is correct —
        // it opted in — so the failure has to carry the manifest that WROTE the
        // declaration, or every surface reports a file with nothing to fix.
        let root = workspace_tree(
            "inherit-broken",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = { path = \"nowhere\" }\n",
                ),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("the inherited path does not resolve");
        assert_eq!(
            error.declared_in(),
            Some(
                crate::util::canonical_path(&root)
                    .join("vilan.toml")
                    .as_path()
            ),
            "{}",
            error.message()
        );
        assert!(
            error.message().contains("is inherited from"),
            "{}",
            error.message()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_own_declaration_is_addressed_nowhere_but_here() {
        // The control for the rule above: a package that declares its own
        // dependency owns the mistake, so nothing is re-addressed and the
        // message gains no inheritance clause.
        let root = workspace_tree(
            "inherit-broken-own",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     shapes = { path = \"shapes\" }\n",
                ),
                ("shapes/vilan.toml", "[library]\nname = \"shapes\"\n"),
                ("shapes/src/lib.vl", ""),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { path = \"../nowhere\" }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("the member's own path does not resolve");
        assert_eq!(error.declared_in(), None, "{}", error.message());
        assert!(
            !error.message().contains("is inherited from"),
            "{}",
            error.message()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deeper_declaration_keeps_its_own_address_under_an_inherited_one() {
        // The ordering-sensitive case: `app` INHERITS `middle`, and `middle`
        // declares a broken dependency of its own. The inner frame is the one
        // that knows whose declaration failed, so the outer inherited frame
        // must not restamp it onto the project root.
        let root = workspace_tree(
            "inherit-deeper",
            &[
                (
                    "vilan.toml",
                    "[project]\npackages = [\"app\"]\n[project.dependencies]\n\
                     middle = { path = \"middle\" }\n",
                ),
                (
                    "middle/vilan.toml",
                    "[library]\nname = \"middle\"\n[library.dependencies]\n\
                     shapes = { path = \"../nowhere\" }\n",
                ),
                ("middle/src/lib.vl", ""),
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     middle = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("middle's own dependency does not resolve");
        assert_eq!(error.declared_in(), None, "{}", error.message());
        assert!(
            !error.message().contains("is inherited from"),
            "{}",
            error.message()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opting_in_outside_a_workspace_is_an_error_that_says_so() {
        let root = workspace_tree(
            "inherit-no-project",
            &[
                (
                    "app/vilan.toml",
                    "[package]\nname = \"app\"\n[package.dependencies]\n\
                     shapes = { project = true }\n",
                ),
                ("app/src/main.vl", ""),
            ],
        );
        let error = resolve_workspace(
            &root.join("app"),
            &GitDeps::cache_only(root.join("unused-git-cache")),
        )
        .expect_err("there is no project to inherit from");
        let message = error.message();
        assert!(message.contains("is not inside a workspace"), "{message}");
        assert!(message.contains("[project.dependencies]"), "{message}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_true_alongside_any_other_key_is_an_error() {
        // An inherited dependency takes its WHOLE declaration from the project,
        // so a leftover key is a contradiction about where it comes from — one
        // message per key, naming the key.
        for (key, declaration) in [
            ("path", "{ project = true, path = \"../shapes\" }"),
            (
                "git",
                "{ project = true, git = \"https://example.invalid/s\" }",
            ),
            ("tag", "{ project = true, tag = \"v1\" }"),
            ("rev", "{ project = true, rev = \"0123456\" }"),
            ("branch", "{ project = true, branch = \"main\" }"),
            ("version", "{ project = true, version = \"1.2\" }"),
            ("registry", "{ project = true, registry = \"r\" }"),
        ] {
            let (_, errors) = dependency_declaration(declaration);
            assert!(
                errors.iter().any(|error| error
                    .contains(&format!("sets `project = true` alongside `{key}`"))
                    && error.contains("WHOLE declaration")),
                "{declaration}: {errors:?}"
            );
        }
    }

    #[test]
    fn project_false_is_an_error_rather_than_a_no_op() {
        let (_, errors) = dependency_declaration("{ project = false }");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("sets `project = false`")
                    && error.contains("declares its own source")),
            "{errors:?}"
        );
    }

    #[test]
    fn the_projects_own_table_cannot_inherit_from_itself() {
        let manifest = parse(
            "[project]\npackages = []\n[project.dependencies]\nshapes = { project = true }\n",
        );
        assert!(
            manifest
                .validate()
                .iter()
                .any(|error| error.contains("`[project.dependencies] shapes`")
                    && error.contains("this IS the project's table")),
            "{:?}",
            manifest.validate()
        );
    }

    #[test]
    fn an_inheriting_declaration_is_not_a_registry_dependency() {
        // `project = true` must not fall through to the registry stub's "not
        // yet supported" — it is a supported declaration with a source.
        let (manifest, errors) = dependency_declaration("{ project = true }");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            matches!(source_of(&manifest), DependencySource::Inherited),
            "expected an inherited source"
        );
    }

    #[test]
    fn path_dependency_is_accepted() {
        let manifest = parse(
            "[package]\nname = \"x\"\n[package.dependencies]\nshapes = { path = \"../shapes\" }\n",
        );
        assert!(manifest.validate().is_empty());
        assert_eq!(
            manifest.package.as_ref().unwrap().dependencies["shapes"].path(),
            Some(Path::new("../shapes"))
        );
    }

    #[test]
    fn the_retired_server_client_form_gets_a_migration_error() {
        // Not an unknown-key shrug: the old form names its replacement.
        for source in [
            "[server]\nentry = \"server.vl\"\n[client]\nentry = \"client.vl\"\n",
            "[client]\nentry = \"app.vl\"\n",
        ] {
            let manifest = parse(source);
            assert!(
                manifest
                    .validate()
                    .iter()
                    .any(|e| e.contains("removed") && e.contains("[entry.server]")),
                "{source}"
            );
        }
    }

    #[test]
    fn entries_parse_with_root_relative_defaults() {
        let manifest = parse(
            "[package]\nname = \"app\"\n\n[entry.server]\n\n\
             [entry.client]\ntarget = \"browser\"\npath = \"web/main.vl\"\n",
        );
        assert!(manifest.validate().is_empty());
        let server = &manifest.entries["server"];
        assert_eq!(server.path("server"), Path::new("server.vl"));
        assert!(server.resolved_target().is_none(), "target defaults later");
        let client = &manifest.entries["client"];
        assert_eq!(client.path("client"), Path::new("web/main.vl"));
        assert_eq!(client.resolved_target(), Some(Platform::Browser));
        assert!(!server.splits(), "single-file emission is the default");
        assert!(
            !client.splits(),
            "a browser entry does not split by default"
        );
    }

    #[test]
    fn a_browser_entry_may_ask_to_split() {
        let manifest = parse(
            "[package]\nname = \"app\"\n\n[entry.server]\n\n\
             [entry.client]\ntarget = \"browser\"\nsplit = true\n",
        );
        assert_eq!(manifest.validate(), Vec::<String>::new());
        assert!(manifest.entries["client"].splits());
        assert!(!manifest.entries["server"].splits());
    }

    #[test]
    fn split_is_refused_outside_a_browser_leg() {
        // A process leg has no navigation to gate, so the key is meaningless
        // there — and an ignored key would read as a split that never happened.
        let node_entry = parse("[package]\nname = \"app\"\n\n[entry.server]\nsplit = true\n");
        assert!(
            node_entry
                .validate()
                .iter()
                .any(|e| e.contains("`[entry.server] split`")
                    && e.contains("`browser` leg only")
                    && e.contains("targets `node`")),
            "{:?}",
            node_entry.validate()
        );
        // Explicitly declared, not merely defaulted.
        let bun_entry =
            parse("[package]\nname = \"app\"\n\n[entry.probe]\ntarget = \"bun\"\nsplit = true\n");
        assert!(
            bun_entry
                .validate()
                .iter()
                .any(|e| e.contains("`[entry.probe] split`") && e.contains("targets `bun`"))
        );
        // The single-entry shape carries the same key and the same refusal.
        let package = parse("[package]\nname = \"app\"\nsplit = true\n");
        assert!(
            package
                .validate()
                .iter()
                .any(|e| e.contains("`[package] split`") && e.contains("targets `node`"))
        );
        let browser_package =
            parse("[package]\nname = \"app\"\ntarget = \"browser\"\nsplit = true\n");
        assert_eq!(browser_package.validate(), Vec::<String>::new());
        assert!(
            browser_package
                .package
                .as_ref()
                .expect("a package")
                .splits()
        );
    }

    #[test]
    fn package_split_cannot_be_combined_with_entry_sections() {
        // `[package] split` is the single-entry shape's key; with entry
        // sections each entry declares its own.
        let manifest = parse("[package]\nname = \"app\"\nsplit = true\n\n[entry.client]\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("can't be combined with") && e.contains("split"))
        );
    }

    #[test]
    fn entries_require_a_package() {
        let manifest = parse("[library]\nname = \"lib\"\n\n[entry.server]\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("require a `[package]`"))
        );
    }

    #[test]
    fn entries_replace_the_single_entry_keys() {
        let manifest = parse("[package]\nname = \"app\"\ntarget = \"browser\"\n\n[entry.server]\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("can't be combined with"))
        );
    }

    #[test]
    fn an_entry_name_must_be_an_identifier() {
        let manifest = parse("[package]\nname = \"app\"\n\n[entry.\"my app\"]\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("valid identifier"))
        );
    }

    #[test]
    fn an_entry_target_must_be_a_host_platform() {
        let none = parse("[package]\nname = \"app\"\n\n[entry.lib]\ntarget = \"none\"\n");
        assert!(
            none.validate()
                .iter()
                .any(|e| e.contains("host platform") && e.contains("`none`"))
        );
        let unknown = parse("[package]\nname = \"app\"\n\n[entry.app]\ntarget = \"wat\"\n");
        assert!(
            unknown
                .validate()
                .iter()
                .any(|e| e.contains("invalid `[entry.app] target`"))
        );
    }

    #[test]
    fn an_entry_path_stays_inside_the_package() {
        let manifest = parse("[package]\nname = \"app\"\n\n[entry.out]\npath = \"../out.vl\"\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("free of `..`"))
        );
    }

    // ── `[package] generated`: the generated root (`build-hooks.md` §12) ──

    /// A `[package]` declaring `generated = <value>`, with its validation errors.
    fn generated_package(value: &str) -> (Manifest, Vec<String>) {
        let manifest = parse(&format!(
            "[package]\nname = \"app\"\ngenerated = \"{value}\"\n"
        ));
        let errors = manifest.validate();
        (manifest, errors)
    }

    #[test]
    fn a_generated_root_parses_and_resolves_against_the_manifest() {
        let (manifest, errors) = generated_package("src/icons");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(manifest.generated_root(), Some(Path::new("src/icons")));
    }

    #[test]
    fn a_generated_root_parses_on_a_library_too() {
        // The key belongs on every section that declares a `root`, because the
        // fmt↔hook loop does not care which kind of package it is in.
        let manifest = parse("[library]\nname = \"icons\"\ngenerated = \"gen\"\n");
        assert!(manifest.validate().is_empty());
        assert_eq!(manifest.generated_root(), Some(Path::new("gen")));
    }

    // --- `prelude` (prelude.md §6.2) ---------------------------------------

    /// The refusals and acceptances of one `prelude` value, on `[package]`.
    fn prelude_errors(value: &str) -> Vec<String> {
        parse(&format!("[package]\nname = \"app\"\nprelude = {value}\n")).validate()
    }

    #[test]
    fn an_omitted_prelude_is_the_base_std_set() {
        // The feature's whole point is that the common case is silent: every
        // manifest in the estate gains the base prelude with no edit at all.
        let manifest = parse("[package]\nname = \"app\"\n");
        assert_eq!(
            manifest.package.as_ref().unwrap().prelude(),
            PreludeSpec::Module(DEFAULT_PRELUDE.to_string())
        );
        assert_eq!(manifest.validate(), Vec::<String>::new());
    }

    #[test]
    fn the_web_prelude_is_an_ordinary_module_path() {
        // §6.2 determination 2: selecting the web set is not a mode the
        // compiler knows about — `std::web::prelude` is a module like any other, which
        // is why there is no enumerated list of set names anywhere.
        let manifest = parse("[package]\nname = \"app\"\nprelude = \"std::web::prelude\"\n");
        assert_eq!(
            manifest.package.as_ref().unwrap().prelude(),
            PreludeSpec::Module(WEB_PRELUDE.to_string())
        );
        assert_eq!(manifest.validate(), Vec::<String>::new());
    }

    #[test]
    fn a154_the_old_web_prelude_path_is_refused_with_the_new_one() {
        // A154: `std::web` is a namespace now; the web prelude is
        // `std::web::prelude`, and the old spelling every web manifest wrote is
        // refused with the line to write instead — from the ONE moved-module
        // table, so a moved module named as a prelude is steered the same way.
        for (written, rewritten) in [
            ("std::web", "std::web::prelude"),
            ("std::style::prelude", "std::web::style::prelude"),
        ] {
            for section in ["package", "library"] {
                let errors = parse(&format!(
                    "[{section}]\nname = \"app\"\nprelude = \"{written}\"\n"
                ))
                .validate();
                assert_eq!(
                    errors,
                    vec![format!(
                        "`[{section}] prelude = \"{written}\"` names the old path of a std \
                         module: `std::{}` moved to `std::{}` — write `prelude = \"{rewritten}\"`",
                        written.split("::").nth(1).unwrap(),
                        crate::parsing::moved_std_module(written.split("::").nth(1).unwrap())
                            .unwrap()
                    )]
                );
            }
        }
        // The new paths, and a namespace's child that is not the prelude, pass;
        // so does `std::ui`, a reclaimed path (the native UI, native-ui.md P2).
        for path in [
            "std::web::prelude",
            "std::web::style::prelude",
            "std::prelude",
            "std::ui",
        ] {
            let errors = parse(&format!(
                "[package]\nname = \"app\"\nprelude = \"{path}\"\n"
            ))
            .validate();
            assert_eq!(errors, Vec::<String>::new(), "{path}");
        }
    }

    /// `vilan check --fix`'s manifest rewrite: the moved `prelude` value and
    /// nothing else — comments, layout, the other keys and a `prelude` in the
    /// other section stay byte for byte — and the result validates.
    #[test]
    fn a154_the_moved_prelude_value_is_rewritten_in_place() {
        let text = "# the app\n[package]\nname = \"app\"\n# the web set\nprelude   =   \"std::web\"  # ambient ui/style\n\n[entry.client]\ntarget = \"browser\"\n";
        let (rewritten, rewrites) = rewrite_moved_prelude(text).expect("a rewrite");
        assert_eq!(
            rewritten,
            text.replace("\"std::web\"", "\"std::web::prelude\"")
        );
        assert_eq!(
            rewrites,
            vec![PreludeRewrite {
                section: "[package]",
                old: "std::web".to_string(),
                new: "std::web::prelude".to_string(),
            }]
        );
        assert_eq!(parse(&rewritten).validate(), Vec::<String>::new());
        // A literal string and a moved module's own prelude, in `[library]`.
        let (rewritten, _) =
            rewrite_moved_prelude("[library]\nname = \"lib\"\nprelude = 'std::style::prelude'\n")
                .expect("a rewrite");
        assert_eq!(
            rewritten,
            "[library]\nname = \"lib\"\nprelude = \"std::web::style::prelude\"\n"
        );
        // Nothing to rewrite: the new paths, `false`, no key, and a text that
        // is not TOML (the manifest's own read reports that).
        for text in [
            "[package]\nname = \"app\"\nprelude = \"std::web::prelude\"\n",
            "[package]\nname = \"app\"\nprelude = \"std::prelude\"\n",
            "[package]\nname = \"app\"\nprelude = false\n",
            "[package]\nname = \"app\"\n",
            "[package\nprelude = \"std::web\"\n",
        ] {
            assert_eq!(rewrite_moved_prelude(text), None, "{text}");
        }
    }

    #[test]
    fn prelude_false_is_no_prelude_at_all() {
        let manifest = parse("[package]\nname = \"app\"\nprelude = false\n");
        assert_eq!(
            manifest.package.as_ref().unwrap().prelude(),
            PreludeSpec::Off
        );
        assert_eq!(
            manifest.package.as_ref().unwrap().prelude().module_path(),
            None
        );
        assert_eq!(manifest.validate(), Vec::<String>::new());
    }

    #[test]
    fn a_prelude_parses_on_a_library_too() {
        // The key exists on both sections precisely so std — a `[library]`,
        // not a `[package]` — can state its own posture (§6.2 determination 1).
        let manifest = parse("[library]\nname = \"std\"\nprelude = false\n");
        assert_eq!(
            manifest.library.as_ref().unwrap().prelude(),
            PreludeSpec::Off
        );
        assert_eq!(manifest.validate(), Vec::<String>::new());
        let errors = parse("[library]\nname = \"icons\"\nprelude = \"std\"\n").validate();
        assert!(
            errors.iter().any(|e| e.contains("`[library] prelude`")),
            "the library twin must refuse what the package twin refuses: {errors:?}"
        );
    }

    #[test]
    fn prelude_std_is_refused_and_names_the_two_std_sets() {
        // The most obvious wrong guess in the language. After the alias sweep
        // (§10.2) std's root exports nothing, so accepting `"std"` would mean a
        // silently EMPTY prelude — caught by name and redirected instead.
        let errors = prelude_errors("\"std\"");
        assert!(
            errors.iter().any(|e| {
                e.contains("`[package] prelude`")
                    && e.contains("package root")
                    && e.contains("std::prelude")
                    && e.contains("std::web::prelude")
            }),
            "{errors:?}"
        );
    }

    #[test]
    fn prelude_true_is_refused_rather_than_read_as_the_default() {
        // An untagged string-or-bool accepts `true` syntactically; the
        // affirmative is spelled by omitting the key or naming a module.
        let errors = prelude_errors("true");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`[package] prelude = true` is not a value")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_single_segment_prelude_is_refused_as_a_package_root() {
        let errors = prelude_errors("\"pkg\"");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("names a package root, not a module")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_prelude_rooted_at_an_undeclared_dependency_is_refused() {
        // Lexical, like every other manifest refusal: no module is looked up,
        // only whether this root could ever name one here.
        let errors = prelude_errors("\"nope::theirs\"");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`nope` is not an import root here")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_prelude_rooted_at_a_declared_dependency_is_accepted() {
        let manifest = parse(
            "[package]\nname = \"app\"\nprelude = \"shapes::theirs\"\n\n\
             [package.dependencies]\nshapes = { path = \"../shapes\" }\n",
        );
        assert_eq!(manifest.validate(), Vec::<String>::new());
    }

    #[test]
    fn a_prelude_path_with_a_non_identifier_segment_is_refused() {
        let errors = prelude_errors("\"1bad::theirs\"");
        assert!(
            errors.iter().any(|e| e.contains("must be a module path")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_prelude_is_not_inherited_from_a_project_root() {
        // §6.2 determination 5: a SEMANTIC key must not travel any edge, so
        // `[project]` has no `prelude` at all — an unknown key there is
        // ignored, and each member states its own.
        let manifest = parse("[project]\npackages = [\"a\"]\nprelude = \"std::web::prelude\"\n");
        assert_eq!(manifest.validate(), Vec::<String>::new());
        assert!(manifest.package.is_none());
    }

    #[test]
    fn no_generated_root_is_the_default() {
        // The absent key is today's behavior to the byte: nothing is excluded.
        let manifest = parse("[package]\nname = \"app\"\n");
        assert_eq!(manifest.generated_root(), None);
        assert!(manifest.validate().is_empty());
    }

    #[test]
    fn a_generated_root_that_escapes_the_package_is_refused() {
        let (_, errors) = generated_package("../shared/gen");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`[package] generated`") && e.contains("free of `..`")),
            "{errors:?}"
        );
    }

    #[test]
    fn an_absolute_generated_root_is_refused() {
        // Outside the package by construction, and it would make the manifest
        // machine-specific.
        let (_, errors) = generated_package("/var/tmp/gen");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`[package] generated`") && e.contains("relative")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_generated_root_naming_the_package_directory_is_refused() {
        // `.` would swallow the manifest and every hand-written module.
        let (_, errors) = generated_package(".");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`[package] generated`")
                    && e.contains("package directory itself")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_generated_root_equal_to_the_source_root_is_refused_naming_both_keys() {
        // The key declares a SECOND root; pointing it at the first would leave
        // every hand-written module unformatted. Both spellings are refused —
        // the default `src` and an explicit one — because the rule is about the
        // resolved value, not about which key was written.
        let (_, errors) = generated_package("src");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`[package] generated`") && e.contains("`[package] root`")),
            "{errors:?}"
        );
        let explicit = parse("[package]\nname = \"app\"\nroot = \"lib\"\ngenerated = \"./lib\"\n");
        assert!(
            explicit
                .validate()
                .iter()
                .any(|e| e.contains("`[package] root`")),
            "{:?}",
            explicit.validate()
        );
    }

    #[test]
    fn a_generated_root_that_does_not_exist_yet_is_accepted() {
        // A generated root before its first build is the NORMAL case — that is
        // the whole shape of "generated" — so validation never looks at the
        // disk, and this pin holds wherever the suite runs.
        let (manifest, errors) = generated_package("no/such/directory/anywhere");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(manifest.generated_root().is_some());
    }

    #[test]
    fn the_covering_predicate_answers_for_a_path_at_any_depth() {
        // The ONE predicate `vilan fmt` and the language server's formatting
        // handler both call (§12.4). It is pinned here, over paths, rather than
        // in either front end, because "same rule, one implementation" is the
        // property — the CLI walks directories and the editor is handed one
        // buffer by its exact path, and both have to answer identically.
        let root = std::env::temp_dir().join(format!("vilan-covering-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("gen/deep/deeper")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("vilan.toml"),
            "[package]\nname = \"app\"\ngenerated = \"gen\"\n",
        )
        .unwrap();
        for relative in ["gen/a.vl", "gen/deep/deeper/b.vl", "src/c.vl"] {
            std::fs::write(root.join(relative), "").unwrap();
        }
        let covering = |relative: &str| generated_root_covering(&root.join(relative));
        let expected = Some(crate::util::canonical_path(root.join("gen")));

        assert_eq!(covering("gen/a.vl"), expected, "a file in the root itself");
        assert_eq!(
            covering("gen/deep/deeper/b.vl"),
            expected,
            "and one nested arbitrarily deep inside it — the search climbs to \
             the manifest, so depth is not a limit"
        );
        assert_eq!(covering("gen"), expected, "the root covers itself");
        assert_eq!(
            covering("src/c.vl"),
            None,
            "a file outside the root is not a product"
        );
        assert_eq!(
            covering("gen_other/x.vl"),
            None,
            "and neither is a sibling directory whose name merely starts the \
             same way — the test is on path COMPONENTS, not on the string"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// G17, the fail-OPEN: a `generated` root that IS a symlink out of the
    /// package. The declared root resolves to a tree with no manifest above it,
    /// so climbing the file's CANONICAL path never reaches the package that
    /// declared it, the exclusion silently stopped, and `vilan fmt` rewrote the
    /// product — the loop §12.1 exists to kill, with the honesty note never
    /// printing because nothing was skipped.
    ///
    /// `cfg(unix)` like every other symlink pin in the tree: creating one needs
    /// a privilege Windows does not grant by default. The FIX is platform-neutral
    /// — the Windows half of symlink behavior is audit run 7's charter.
    #[cfg(unix)]
    #[test]
    fn a_generated_root_reached_through_a_symlink_still_covers_its_products() {
        let root = std::env::temp_dir().join(format!("vilan-covering-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let package = root.join("package");
        let outside = root.join("outside/icons");
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::write(
            package.join("vilan.toml"),
            "[package]\nname = \"app\"\ngenerated = \"src/icons\"\n",
        )
        .unwrap();
        // The declared root is a LINK to a tree outside the package — an
        // ordinary way a static tree gets its name (G15/G19), not an escape.
        std::os::unix::fs::symlink("../../outside/icons", package.join("src/icons")).unwrap();
        std::fs::write(outside.join("lib.vl"), "").unwrap();
        std::fs::write(outside.join("deep/more.vl"), "").unwrap();
        std::fs::write(package.join("src/hand_written.vl"), "").unwrap();
        let expected = Some(crate::util::canonical_path(&outside));

        // Through the link — the spelling `vilan fmt`'s walk and an explicit
        // path both produce.
        assert_eq!(
            generated_root_covering(&package.join("src/icons/lib.vl")),
            expected,
            "a product under a symlinked generated root is still a product"
        );
        assert_eq!(
            generated_root_covering(&package.join("src/icons/deep/more.vl")),
            expected,
            "at any depth behind the link"
        );
        assert_eq!(
            generated_root_covering(&package.join("src/hand_written.vl")),
            None,
            "a hand-written module beside the link is still authored source"
        );
        // The boundary, stated rather than wished away: reached by its REAL
        // path, that file has no manifest above it at all, so nothing declares
        // it a product and it formats. That is the documented safe direction —
        // a tree the predicate cannot read is a tree the formatter formats —
        // and it is why the exclusion is a statement the PACKAGE makes.
        assert_eq!(generated_root_covering(&outside.join("lib.vl")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other ancestry, and why the search has two ladders: a product inside
    /// an ordinary generated root, opened through a link from somewhere else.
    /// The SPELLED climb finds no manifest there; the resolved one does, and the
    /// file is a product however it was reached (§12.4's "however the file is
    /// reached", now true of links too).
    #[cfg(unix)]
    #[test]
    fn a_product_reached_through_a_link_from_outside_is_still_a_product() {
        let root = std::env::temp_dir().join(format!("vilan-covering-peek-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let package = root.join("package");
        std::fs::create_dir_all(package.join("gen")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::fs::write(
            package.join("vilan.toml"),
            "[package]\nname = \"app\"\ngenerated = \"gen\"\n",
        )
        .unwrap();
        std::fs::write(package.join("gen/lib.vl"), "").unwrap();
        std::os::unix::fs::symlink("../package/gen", root.join("elsewhere/peek")).unwrap();

        assert_eq!(
            generated_root_covering(&root.join("elsewhere/peek/lib.vl")),
            Some(crate::util::canonical_path(package.join("gen"))),
            "the resolved ancestry carries the verdict the spelled one cannot"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// B198's unix twin: the same fail-OPEN, expressed with a LINK instead of
    /// with case folding.
    ///
    /// The Windows pin below reaches this defect through NTFS's case fold, and
    /// so cannot run here. But case is only one of the ways a filesystem gives
    /// a path two spellings; a symlink is the other, and it is portable. A
    /// product the generator has not written yet has no on-disk path, so
    /// `canonicalize` fails on it and the caller's spelling survives — while
    /// the declared root, which IS on disk, comes back resolved. Reached
    /// through `elsewhere/peek`, the two share no prefix at all, so the
    /// containment test said the file was outside its own generated root and
    /// `vilan fmt` would have rewritten a product: §12.1's fmt↔hook loop,
    /// on unix, with no case folding anywhere near it.
    ///
    /// The pin above is its control — the same tree, the same link, the same
    /// root, differing only in whether the product has been written — and it
    /// was green before this, which is what makes "not yet on disk" the whole
    /// difference under test.
    #[cfg(unix)]
    #[test]
    fn a_product_the_generator_has_not_written_yet_is_covered_through_a_link() {
        let root = std::env::temp_dir().join(format!(
            "vilan-covering-peek-unwritten-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let package = root.join("package");
        std::fs::create_dir_all(package.join("gen")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::fs::write(
            package.join("vilan.toml"),
            "[package]\nname = \"app\"\ngenerated = \"gen\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../package/gen", root.join("elsewhere/peek")).unwrap();
        let expected = Some(crate::util::canonical_path(package.join("gen")));

        assert_eq!(
            generated_root_covering(&package.join("gen/not_written_yet.vl")),
            expected,
            "the control: a product is a product before its generator has run"
        );
        assert_eq!(
            generated_root_covering(&root.join("elsewhere/peek/not_written_yet.vl")),
            expected,
            "and reached through the link it is the same product — the link is on \
             disk even though the file under it is not, so the containment test has \
             a resolved ancestor to anchor both sides to"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The Windows hazard neither pin above can reach (audit run 7, Order 24):
    /// NTFS FOLDS CASE, so `gen` and `GEN` are two paths on unix and one
    /// directory here. Nothing in this predicate folds case itself — it compares
    /// `Path` components, which are bytes — so the answer rests entirely on
    /// `fs::canonicalize` handing back the spelling that is ON DISK whichever
    /// spelling it was asked about. It does, and this is the pin that says so:
    /// a product asked about in the wrong case is the same product.
    ///
    /// Green, and worth stating as the control for the `#[ignore]`d pin below —
    /// which is the same question one step past the edge of this one, where
    /// there is no on-disk path to canonicalize and the case survives.
    #[cfg(windows)]
    #[test]
    fn a_generated_root_covers_its_products_through_a_case_folded_spelling() {
        let base = std::env::temp_dir().join(format!("vilan-covering-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("gen")).unwrap();
        // `temp_dir` can answer with an 8.3 SHORT name, which canonicalizes to
        // its long form — a second difference that would leave this pin
        // measuring two things at once and passing or failing for the wrong
        // reason. Resolve the fixture root once, up front, so the only
        // difference below is the one under test.
        let root = crate::util::canonical_path(&base);
        std::fs::write(
            root.join("vilan.toml"),
            "[package]\nname = \"app\"\ngenerated = \"gen\"\n",
        )
        .unwrap();
        std::fs::write(root.join("gen/lib.vl"), "").unwrap();
        let expected = Some(crate::util::canonical_path(root.join("gen")));

        assert_eq!(
            generated_root_covering(&root.join("gen/lib.vl")),
            expected,
            "the on-disk spelling, as everywhere else"
        );
        assert_eq!(
            generated_root_covering(&root.join("GEN/lib.vl")),
            expected,
            "and the folded one: `GEN\\lib.vl` opens the same file NTFS holds at \
             `gen\\lib.vl`, so it is the same product — a formatter that decided \
             otherwise would rewrite a product because an editor spelled a drive \
             path the way the user typed it"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fail-OPEN corner of the same hazard, and the one RED measurement in
    /// audit run 7's Windows batch — LIVE since B198 ruled (Order 25).
    ///
    /// A product that its generator HAS NOT WRITTEN YET is not on disk, so
    /// `canonical_path` degraded to the lexical `normalize_components` and kept
    /// whatever case it was handed — while the declared root, which IS on disk,
    /// canonicalizes to the spelling NTFS holds. `covering_from`'s containment
    /// test (`resolved.starts_with(&root)`) compares components byte-for-byte,
    /// so the two disagreed, the file read as UNCOVERED, and the formatter
    /// rewrote a product: §12.1's fmt↔hook loop, reached by a spelling rather
    /// than by a link.
    ///
    /// The first half is the control and was always green — spelled as the
    /// directory is on disk, a not-yet-written product is covered, which is the
    /// property `outputs = "src/icons/lib.vl"` depends on before the first
    /// build. Only the folded spelling failed.
    ///
    /// **The ruling: both sides canonical-or-fail** (B198, 2026-09-01). Neither
    /// of the two directions the pin was filed against is what shipped.
    /// `covering_from` does not fold case — it is a predicate two front ends
    /// have to answer alike, and a platform-dependent comparison inside it is
    /// exactly what that rules out — and `canonical_path`'s promise to its
    /// every other caller is untouched. What changed is the resolution the
    /// CONTAINMENT TEST uses: `util::canonical_path_of_unwritten` anchors both
    /// sides at the deepest ancestor that is on disk, so a folded root is never
    /// compared against a lexical child, and a tree with nothing on disk at all
    /// degrades to G17's spelled ladder with both sides lexical together.
    /// `a_product_the_generator_has_not_written_yet_is_covered_through_a_link`
    /// is the same defect on unix, reached through a symlink instead of a case
    /// fold, and is the pin that was red-proved locally.
    #[cfg(windows)]
    #[test]
    fn a_product_the_generator_has_not_written_yet_is_still_covered() {
        let base =
            std::env::temp_dir().join(format!("vilan-covering-unwritten-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("gen")).unwrap();
        // The same 8.3 precaution as the pin above, for the same reason.
        let root = crate::util::canonical_path(&base);
        std::fs::write(
            root.join("vilan.toml"),
            "[package]\nname = \"app\"\ngenerated = \"gen\"\n",
        )
        .unwrap();
        let expected = Some(crate::util::canonical_path(root.join("gen")));

        let on_disk_spelling = generated_root_covering(&root.join("gen/not_written_yet.vl"));
        let folded_spelling = generated_root_covering(&root.join("GEN/not_written_yet.vl"));
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(
            on_disk_spelling, expected,
            "a product is a product before its generator has run — the lexical \
             fallback and the canonicalized root still agree"
        );
        assert_eq!(
            folded_spelling, expected,
            "and the same file spelled the way NTFS also accepts it is the same \
             product, on disk yet or not"
        );
    }

    #[test]
    fn nothing_is_covered_without_a_manifest_declaring_it() {
        // A tree the predicate cannot read is a tree the formatter formats. Both
        // failure modes answer `None`: no manifest at all, and a manifest that
        // declares no generated root.
        let root = std::env::temp_dir().join(format!("vilan-uncovered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("bare/src")).unwrap();
        std::fs::create_dir_all(root.join("plain/src")).unwrap();
        std::fs::write(root.join("plain/vilan.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::write(root.join("bare/src/a.vl"), "").unwrap();
        std::fs::write(root.join("plain/src/a.vl"), "").unwrap();

        assert_eq!(generated_root_covering(&root.join("bare/src/a.vl")), None);
        assert_eq!(generated_root_covering(&root.join("plain/src/a.vl")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_refused_generated_root_excludes_nothing() {
        // The safe direction. A malformed key must fail towards formatting too
        // much, never towards silently formatting nothing: the build still
        // reports the error, and until it is fixed the formatter behaves as it
        // did before the key existed.
        for value in ["../gen", ".", "src"] {
            let (manifest, errors) = generated_package(value);
            assert!(!errors.is_empty(), "`{value}` should be refused");
            assert_eq!(
                manifest.generated_root(),
                None,
                "`{value}` is refused, so it excludes nothing"
            );
        }
    }

    #[test]
    fn a_dependency_path_may_leave_the_declaring_directory() {
        // E95's decision, pinned so it cannot be "fixed" into the entry rule by
        // an auditor who sees only the asymmetry. A dependency `path` names
        // ANOTHER package, and `../` is how every workspace spells that — this
        // repo's own `examples/fullstack` legs are `common = { path =
        // "../common" }`. The trust model behind the choice is
        // `proposal/build-trust.md` §2: the manifest is the developer's own
        // file, and it may already run arbitrary shell through `[build] run`,
        // so a containment rule on the directory it names would buy nothing
        // and advertise a guarantee the ruling declines to make. The entry
        // pin above is the sibling that DOES refuse `..`, for a different
        // reason: an entry is a file inside the package being built.
        let manifest = parse(
            "[package]\nname = \"app\"\n\n[dependencies]\ncommon = { path = \"../common\" }\n",
        );
        assert!(
            manifest.validate().is_empty(),
            "a `..` dependency path is the normal spelling, not an error: {:?}",
            manifest.validate()
        );
    }

    // --- B570 S4: the `[check]` section ----------------------------------------

    #[test]
    fn a_check_section_parses_its_auto_opt_in_and_refuses_another_value() {
        for (written, expected) in [
            ("off", AutoOptIn::Off),
            ("exported", AutoOptIn::Exported),
            ("all", AutoOptIn::All),
        ] {
            let (manifest, warnings) = Manifest::parse(&format!(
                "[package]\nname = \"app\"\n\n[check]\nauto = \"{written}\"\n"
            ))
            .expect("parses");
            assert!(
                warnings.is_empty(),
                "`[check]` is a known section: {warnings:?}"
            );
            assert_eq!(
                CheckOptions::from_section(manifest.check.as_ref()).auto,
                expected
            );
        }
        let (manifest, _) = Manifest::parse("[package]\nname = \"app\"\n").expect("parses");
        assert_eq!(
            CheckOptions::from_section(manifest.check.as_ref()).auto,
            AutoOptIn::Off,
            "off by default"
        );
        assert!(
            Manifest::parse("[package]\nname = \"app\"\n\n[check]\nauto = \"sometimes\"\n")
                .is_err()
        );
        assert!(Manifest::parse("[package]\nname = \"app\"\n\n[check]\nstrict = true\n").is_err());
    }

    // --- E221: the `[lints]` section ----------------------------------------

    #[test]
    fn a_lints_section_parses_and_is_a_known_section() {
        let (manifest, warnings) =
            Manifest::parse("[package]\nname = \"app\"\n\n[lints]\ninternal_use = \"warn\"\n")
                .expect("parses");
        assert!(
            warnings.is_empty(),
            "`[lints]` is not an unknown key: {warnings:?}"
        );
        assert_eq!(
            Lints::from_section(manifest.lints.as_ref()).internal_use,
            LintLevel::Warn
        );
        let (manifest, _) =
            Manifest::parse("[package]\nname = \"app\"\n\n[lints]\ninternal_use = \"allow\"\n")
                .expect("parses");
        assert_eq!(
            Lints::from_section(manifest.lints.as_ref()).internal_use,
            LintLevel::Allow
        );
    }

    #[test]
    fn an_absent_lint_is_allowed() {
        // No section, and a section that names nothing, are both the default —
        // a lint is opt-in.
        let (manifest, _) = Manifest::parse("[package]\nname = \"app\"\n").expect("parses");
        assert_eq!(
            Lints::from_section(manifest.lints.as_ref()),
            Lints::default()
        );
        let (manifest, _) =
            Manifest::parse("[package]\nname = \"app\"\n\n[lints]\n").expect("parses");
        assert_eq!(
            Lints::from_section(manifest.lints.as_ref()),
            Lints::default()
        );
        assert_eq!(Lints::default().internal_use, LintLevel::Allow);
    }

    #[test]
    fn a_lint_level_or_a_lint_name_that_does_not_exist_is_refused() {
        // `deny` is not a level this section has (a warning is the most a label
        // asks for), and a misspelt lint must not silently do nothing.
        let deny = Manifest::parse("[lints]\ninternal_use = \"deny\"\n")
            .expect_err("`deny` is not a level");
        assert!(deny.contains("allow") && deny.contains("warn"), "{deny}");
        let typo = Manifest::parse("[lints]\ninternal_uses = \"warn\"\n")
            .expect_err("an unknown lint is refused");
        assert!(typo.contains("internal_uses"), "{typo}");
    }

    // --- A15's follow-up: a manifest-designated default `run` entry ---------

    #[test]
    fn a_package_designates_a_default_entry() {
        // The single-package multi-entry shape: `default-entry` names one of the
        // `[entry.<name>]` sections, and the accessor hands it to the CLI.
        let manifest = parse(
            "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n\
             [entry.client]\ntarget = \"browser\"\n\n[entry.server]\n",
        );
        assert!(manifest.validate().is_empty());
        assert_eq!(manifest.default_entry(), Some("server"));
    }

    #[test]
    fn a_project_designates_a_default_member() {
        // The workspace shape: the same key on `[project]`, naming a member
        // package. One accessor covers both shapes.
        let manifest =
            parse("[project]\npackages = [\"api\", \"jobs\"]\ndefault-entry = \"jobs\"\n");
        assert!(manifest.validate().is_empty());
        assert_eq!(manifest.default_entry(), Some("jobs"));
    }

    #[test]
    fn no_designation_is_no_designation() {
        // Absent in both shapes — the CLI falls back to a lone Node leg or the
        // ambiguity error.
        assert_eq!(
            parse("[package]\nname = \"app\"\n\n[entry.a]\n\n[entry.b]\n").default_entry(),
            None
        );
        assert_eq!(
            parse("[project]\npackages = [\"a\"]\n").default_entry(),
            None
        );
    }

    #[test]
    fn a_package_default_entry_must_name_a_declared_entry() {
        let manifest = parse(
            "[package]\nname = \"app\"\ndefault-entry = \"workr\"\n\n\
             [entry.client]\ntarget = \"browser\"\n\n[entry.worker]\n",
        );
        assert!(manifest.validate().iter().any(
            |e| e.contains("names no `[entry.workr]` section") && e.contains("client, worker")
        ));
    }

    #[test]
    fn a_package_default_entry_needs_entries_to_choose_between() {
        // A single-entry package already has exactly one thing to run, so the
        // key would designate nothing — say so rather than ignore it.
        let manifest = parse("[package]\nname = \"app\"\ndefault-entry = \"app\"\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("has nothing to choose between"))
        );
    }

    #[test]
    fn a_project_default_entry_must_look_like_a_package_name() {
        // A member's name is validated in the member's own manifest, so all this
        // one can catch is a name no package could ever have.
        let manifest = parse("[project]\npackages = [\"api\"]\ndefault-entry = \"not an id\"\n");
        assert!(
            manifest
                .validate()
                .iter()
                .any(|e| e.contains("`[project] default-entry` must name a member package"))
        );
    }

    #[test]
    fn build_options_from_preset_and_overrides() {
        let manifest = parse(
            "[package]\nname = \"x\"\n[build]\npreset = \"release\"\nreadable-names = true\n",
        );
        let options = manifest.build_options().unwrap();
        assert!(!options.indent); // release
        assert!(options.readable_names); // overridden on
    }

    /// debugging.md Q4: the `debug` preset prints a `dbg(..)`, the `release`
    /// preset refuses it, and `[build] dbg` overrides either with `keep` or
    /// `strip`; any other value is an error naming the two.
    #[test]
    fn the_dbg_policy_follows_the_preset_and_the_key_overrides_it() {
        use crate::options::DbgPolicy;
        let policy = |body: &str| {
            parse(&format!("[package]\nname = \"x\"\n[build]\n{body}"))
                .build_options()
                .map(|options| options.dbg)
        };
        assert_eq!(policy(""), Ok(DbgPolicy::Keep));
        assert_eq!(policy("preset = \"release\"\n"), Ok(DbgPolicy::Refuse));
        assert_eq!(
            policy("preset = \"release\"\ndbg = \"strip\"\n"),
            Ok(DbgPolicy::Strip)
        );
        assert_eq!(
            policy("preset = \"release\"\ndbg = \"keep\"\n"),
            Ok(DbgPolicy::Keep)
        );
        assert_eq!(policy("dbg = \"strip\"\n"), Ok(DbgPolicy::Strip));
        assert_eq!(
            policy("dbg = \"refuse\"\n"),
            Err("unknown `[build] dbg` value `refuse` (expected `keep` or `strip`)".to_string())
        );
    }

    // ── `[[build.hook]]`: the table form of a build hook
    // (`build-hooks.md` §2.3, §9's "Manifest parsing" list) ──

    /// A `[package]` whose `[build]` section is `body`, with its validation
    /// errors — the shape every hook-parsing pin below reads.
    fn build_section(body: &str) -> (Manifest, Vec<String>) {
        let manifest = parse(&format!("[package]\nname = \"app\"\n[build]\n{body}"));
        let errors = manifest.validate();
        (manifest, errors)
    }

    #[test]
    fn the_hook_table_stands_beside_the_string_and_list_forms_of_run() {
        // All three spellings in one manifest, because they compose: `run`
        // keeps meaning "every build" and the table adds the skippable kind.
        let (manifest, errors) = build_section(
            "run = [\"echo one\", \"echo two\"]\n\
             [[build.hook]]\nname = \"lucide\"\nrun = \"sh scripts/lucide.sh\"\n\
             inputs = [\"scripts/lucide.sh\", \"lucide.lock\"]\noutputs = \"src/icons.vl\"\n",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(manifest.build_hooks(), ["echo one", "echo two"]);
        let hooks = manifest.declared_hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].name.as_deref(), Some("lucide"));
        assert_eq!(hooks[0].commands(), ["sh scripts/lucide.sh"]);
        assert_eq!(hooks[0].inputs(), ["scripts/lucide.sh", "lucide.lock"]);
        // A bare string is one entry, exactly as `run` has always read one.
        assert_eq!(hooks[0].outputs(), ["src/icons.vl"]);

        let (manifest, errors) = build_section("run = \"echo one\"\n");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(manifest.build_hooks(), ["echo one"]);
        assert!(manifest.declared_hooks().is_empty());
    }

    #[test]
    fn a_hook_run_takes_a_bare_string_or_a_list() {
        let (manifest, errors) =
            build_section("[[build.hook]]\nname = \"two\"\nrun = [\"echo one\", \"echo two\"]\n");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            manifest.declared_hooks()[0].commands(),
            ["echo one", "echo two"]
        );
    }

    #[test]
    fn a_hook_with_no_name_is_refused_naming_the_key() {
        let (_, errors) = build_section("[[build.hook]]\nrun = \"echo hi\"\n");
        assert!(
            errors.iter().any(|error| error.contains("missing a `name`")
                && error.contains("[[build.hook]]")
                && error.contains("#1")),
            "{errors:?}"
        );
        // A name that is only whitespace is no name either.
        let (_, errors) = build_section("[[build.hook]]\nname = \"  \"\nrun = \"echo hi\"\n");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("blank `name`") && error.contains("#1")),
            "{errors:?}"
        );
    }

    #[test]
    fn two_hooks_with_one_name_are_refused() {
        // The name keys the freshness stamp, so two hooks under one name would
        // share — and overwrite — one entry.
        let (_, errors) = build_section(
            "[[build.hook]]\nname = \"gen\"\nrun = \"echo one\"\n\
             [[build.hook]]\nname = \"gen\"\nrun = \"echo two\"\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("both named `gen`")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_hook_with_no_command_or_an_empty_one_is_refused() {
        let (_, errors) = build_section("[[build.hook]]\nname = \"gen\"\n");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("`gen` declares no `run`")),
            "{errors:?}"
        );
        let (_, errors) =
            build_section("[[build.hook]]\nname = \"gen\"\nrun = [\"echo\", \"  \"]\n");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("`gen` has an empty command")),
            "{errors:?}"
        );
        // The pre-existing `[build] run` rule is untouched.
        let (_, errors) = build_section("run = [\"\"]\n");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("`[build] run` has an empty command")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_declared_path_carrying_a_glob_is_refused_on_both_keys() {
        // The loud failure exists because the quiet one is so bad: an
        // unmatched pattern would digest as a path that is never there, match
        // "missing" forever, and freeze the hook after its first run.
        for (key, body) in [
            ("inputs", "inputs = [\"src/**/*.css\"]"),
            ("outputs", "outputs = \"out/?.js\""),
            ("inputs", "inputs = \"src/[abc].vl\""),
        ] {
            let (_, errors) = build_section(&format!(
                "[[build.hook]]\nname = \"gen\"\nrun = \"x\"\n{body}\n"
            ));
            assert!(
                errors.iter().any(|error| error.contains(key)
                    && error.contains("no glob matching")
                    && error.contains("`gen`")),
                "{key}: {errors:?}"
            );
        }
        // A plain path — including a directory — is fine.
        let (_, errors) =
            build_section("[[build.hook]]\nname = \"gen\"\nrun = \"x\"\ninputs = \"src/static\"\n");
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn an_empty_declared_path_is_refused() {
        let (_, errors) =
            build_section("[[build.hook]]\nname = \"gen\"\nrun = \"x\"\noutputs = [\"\"]\n");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("empty `outputs` entry")),
            "{errors:?}"
        );
    }

    #[test]
    fn declares_build_hooks_sees_either_form_and_nothing_else() {
        // The question tier 2 asks of a DEPENDENCY's manifest: does it ask to
        // run commands at all?
        assert!(!parse("[package]\nname = \"app\"\n").declares_build_hooks());
        assert!(
            !parse("[package]\nname = \"app\"\n[build]\npreset = \"release\"\n")
                .declares_build_hooks()
        );
        assert!(
            build_section("run = \"echo hi\"\n")
                .0
                .declares_build_hooks()
        );
        assert!(
            build_section("[[build.hook]]\nname = \"g\"\nrun = \"echo hi\"\n")
                .0
                .declares_build_hooks()
        );
        // A `[library]` can write one too, and that is exactly the case the
        // note exists for — a dependency is usually a library.
        assert!(
            parse("[library]\nname = \"dep\"\n[build]\nrun = \"echo hi\"\n").declares_build_hooks()
        );
    }

    // ── tier 2's opt-in: `build-hooks = true` on a dependency
    // (`build-trust.md` §3, `build-hooks.md` §8's S2) ──

    #[test]
    fn a_dependency_records_the_build_hooks_grant() {
        let (manifest, errors) =
            dependency_declaration("{ path = \"../dep\", build-hooks = true }");
        assert!(errors.is_empty(), "{errors:?}");
        let declaration = &manifest.package.as_ref().unwrap().dependencies["shapes"];
        assert!(declaration.grants_build_hooks());
        // The grant does not disturb the source: it is a policy key, not a
        // second way of saying where the package comes from.
        assert!(matches!(source_of(&manifest), DependencySource::Path(_)));
    }

    #[test]
    fn absent_and_false_both_mean_no() {
        // "Absent means no" is the ruled property; `false` is the same answer
        // written down on purpose, and refusing it would punish the reader who
        // documented their decision.
        for declaration in [
            "{ path = \"../dep\" }",
            "{ path = \"../dep\", build-hooks = false }",
            "\"1.2\"",
        ] {
            let (manifest, _) = dependency_declaration(declaration);
            assert!(
                !manifest.package.as_ref().unwrap().dependencies["shapes"].grants_build_hooks(),
                "{declaration} must not grant"
            );
        }
    }

    #[test]
    fn an_inherited_dependency_cannot_grant_build_hooks_of_its_own() {
        // `project = true` takes the WHOLE declaration from the workspace
        // root, and trust is part of the declaration — so the grant belongs in
        // `[project.dependencies]`, where one review sees the source and the
        // permission together.
        let (_, errors) = dependency_declaration("{ project = true, build-hooks = true }");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("`build-hooks`") && error.contains("project = true")),
            "{errors:?}"
        );
    }

    #[test]
    fn build_hmr_key_is_ignored_not_a_user_knob() {
        // HMR instrumentation is never a `vilan.toml` setting (A13 S2a): it is set
        // only by an HMR-active `run --watch`. An `hmr` key under `[build]` is
        // ignored exactly like any unknown build key — it never turns on the
        // `BuildOptions.hmr` flag — and, like any unknown build key since N215,
        // it is warned about.
        let (manifest, warnings) =
            Manifest::parse("[package]\nname = \"x\"\n[build]\nhmr = true\n").unwrap();
        let options = manifest.build_options().unwrap();
        assert!(!options.hmr, "a `[build] hmr` key must not set the flag");
        assert_eq!(warnings, ["`[build]` has no key `hmr` (ignored)"]);
    }

    #[test]
    fn unknown_top_level_key_warns() {
        let (_, warnings) = Manifest::parse("[package]\nname = \"x\"\n[wat]\nk = 1\n").unwrap();
        // A far miss: the table is named, nothing is guessed at — and the
        // unknown section's own keys are not walked (it has no known keys).
        assert_eq!(warnings, ["unknown `vilan.toml` key `wat` (ignored)"]);
    }

    // ── N215: an unknown key inside a manifest table is reported ──

    /// The warnings `text` parses with (it must parse).
    fn warnings_of(text: &str) -> Vec<String> {
        let (_, warnings) = Manifest::parse(text).expect("the manifest parses");
        warnings
    }

    #[test]
    fn a_top_level_near_miss_suggests_the_section() {
        assert_eq!(
            warnings_of("[packge]\nname = \"x\"\n"),
            ["unknown `vilan.toml` key `packge` (ignored); did you mean `package`?"]
        );
    }

    #[test]
    fn a_top_level_near_miss_is_never_steered_to_a_retired_section() {
        // `clinet` is a transposition from the retired `client`, which
        // validation refuses outright: offering it would steer into an error.
        assert_eq!(
            warnings_of("[package]\nname = \"x\"\n[clinet]\nk = 1\n"),
            ["unknown `vilan.toml` key `clinet` (ignored)"]
        );
    }

    #[test]
    fn an_unknown_package_key_warns_with_the_near_miss() {
        assert_eq!(
            warnings_of("[package]\nname = \"x\"\ndefualt-entry = \"server\"\n"),
            ["`[package]` has no key `defualt-entry` (ignored); did you mean `default-entry`?"]
        );
    }

    #[test]
    fn a_far_miss_names_the_key_and_suggests_nothing() {
        assert_eq!(
            warnings_of("[package]\nname = \"x\"\nwindowing = true\n"),
            ["`[package]` has no key `windowing` (ignored)"]
        );
    }

    #[test]
    fn an_unknown_library_key_warns() {
        assert_eq!(
            warnings_of("[library]\nname = \"x\"\nrooot = \"src\"\n"),
            ["`[library]` has no key `rooot` (ignored); did you mean `root`?"]
        );
    }

    #[test]
    fn an_unknown_library_layer_key_warns_and_the_layer_name_is_the_users() {
        // `browser` is the user's layer NAME (never checked); `platforms` is a
        // key of the layer's table.
        assert_eq!(
            warnings_of(
                "[library]\nname = \"x\"\n\n[library.layer.browser]\nplatforms = [\"browser\"]\n"
            ),
            [
                "`[library.layer.browser]` has no key `platforms` (ignored); did you mean \
                 `platform`?"
            ]
        );
    }

    #[test]
    fn an_unknown_project_key_warns() {
        assert_eq!(
            warnings_of("[project]\npackages = []\nmembers = [\"a\"]\n"),
            ["`[project]` has no key `members` (ignored)"]
        );
    }

    #[test]
    fn an_unknown_entry_key_warns_naming_the_entry() {
        assert_eq!(
            warnings_of(
                "[package]\nname = \"x\"\n\n[entry.server]\ntarget = \"node\"\nsplitt = true\n"
            ),
            ["`[entry.server]` has no key `splitt` (ignored); did you mean `split`?"]
        );
    }

    #[test]
    fn an_unknown_build_key_warns() {
        assert_eq!(
            warnings_of("[package]\nname = \"x\"\n[build]\npreset = \"debug\"\nindnet = true\n"),
            ["`[build]` has no key `indnet` (ignored); did you mean `indent`?"]
        );
    }

    #[test]
    fn an_unknown_build_hook_key_warns_naming_the_hook() {
        assert_eq!(
            warnings_of(
                "[package]\nname = \"x\"\n\n[[build.hook]]\nname = \"icons\"\nrun = \"gen\"\n\
                 ouputs = [\"out\"]\n\n[[build.hook]]\nrun = \"other\"\ninput = [\"in\"]\n"
            ),
            [
                "`[[build.hook]]` named `icons` has no key `ouputs` (ignored); did you mean \
                 `outputs`?",
                "`[[build.hook]]` number 2 has no key `input` (ignored); did you mean `inputs`?",
            ]
        );
    }

    #[test]
    fn an_unknown_fmt_key_warns() {
        assert_eq!(
            warnings_of("[package]\nname = \"x\"\n[fmt]\nwrap_comment = true\n"),
            ["`[fmt]` has no key `wrap_comment` (ignored); did you mean `wrap_comments`?"]
        );
    }

    #[test]
    fn an_unknown_macro_key_warns() {
        assert_eq!(
            warnings_of("[package]\nname = \"x\"\n[macro]\nfuell = 10\n"),
            ["`[macro]` has no key `fuell` (ignored); did you mean `fuel`?"]
        );
    }

    #[test]
    fn an_unknown_dependency_key_warns_in_every_dependency_table_and_form() {
        // Inline, and as a table of its own; under each of the three sections
        // that declare dependencies.
        assert_eq!(
            warnings_of(
                "[package]\nname = \"x\"\n\n[package.dependencies]\n\
                 shapes = { pth = \"../shapes\" }\n\n\
                 [package.dependencies.lucide]\npath = \"../lucide\"\nbuild_hooks = true\n"
            ),
            [
                "`[package.dependencies.lucide]` has no key `build_hooks` (ignored); did you mean \
                 `build-hooks`?",
                "`[package.dependencies.shapes]` has no key `pth` (ignored); did you mean `path`?",
            ]
        );
        assert_eq!(
            warnings_of(
                "[library]\nname = \"x\"\n\n[library.dependencies]\n\
                 shapes = { path = \"../shapes\", tags = \"v1\" }\n"
            ),
            ["`[library.dependencies.shapes]` has no key `tags` (ignored); did you mean `tag`?"]
        );
        assert_eq!(
            warnings_of(
                "[project]\npackages = []\n\n[project.dependencies]\n\
                 shapes = { path = \"shapes\", revision = \"abc1234\" }\n"
            ),
            ["`[project.dependencies.shapes]` has no key `revision` (ignored)"]
        );
    }

    #[test]
    fn the_users_own_names_are_never_checked() {
        // Dependency names (bare version strings among them), entry names and
        // layer names are the user's to choose: none of them is a key.
        assert_eq!(
            warnings_of(
                "[package]\nname = \"x\"\n\n[package.dependencies]\n\
                 anything_at_all = { path = \"../a\" }\nversioned = \"1.2\"\n\n\
                 [entry.whatever_i_like]\ntarget = \"node\"\n\n\
                 [entry.another]\ntarget = \"browser\"\n"
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            warnings_of(
                "[library]\nname = \"x\"\n\n[library.layer.my_layer]\nplatform = [\"node\"]\n"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_closed_sections_still_refuse_an_unknown_key() {
        // `[lints]` and `[check]` were `deny_unknown_fields` before N215 and
        // stay errors: a lint that does not exist is a mistake to fix, not a
        // forward-compatible key.
        for text in [
            "[package]\nname = \"x\"\n[lints]\ninternal_uses = \"warn\"\n",
            "[package]\nname = \"x\"\n[check]\nautos = \"all\"\n",
        ] {
            assert!(Manifest::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn every_table_lists_the_keys_its_struct_reads() {
        // The field-name reader is the one source of the known keys; this is
        // its sanity check against a hand-written expectation for two tables
        // (renames applied, a nested-table key included).
        let tables = known_tables();
        let keys_of = |pattern: &str| {
            tables
                .iter()
                .find(|(path, _)| path == pattern)
                .unwrap_or_else(|| panic!("no table `{pattern}`"))
                .1
        };
        assert_eq!(
            keys_of("fmt"),
            ["wrap_comments", "comment_width"].as_slice()
        );
        assert!(keys_of("package").contains(&"default-entry"));
        assert!(keys_of("package").contains(&"dependencies"));
        assert!(keys_of("package").contains(&"backend"));
        assert!(keys_of("build").contains(&"hook"));
        assert!(keys_of("package.dependencies.*").contains(&"build-hooks"));
        assert_eq!(
            known_sections(),
            [
                "package", "library", "project", "build", "fmt", "macro", "lints", "check",
                "entry", "server", "client"
            ]
            .as_slice()
        );
    }

    /// The editor's JSON schema, parsed.
    fn editor_schema() -> serde_json::Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../editors/vscode/schemas/vilan-toml.schema.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        serde_json::from_str(&text).expect("the schema is valid JSON")
    }

    /// The schema node describing the table at `pattern` (`library.layer.*`,
    /// `build.hook`, `package.dependencies.*`): `*` steps into
    /// `additionalProperties`, a name into `properties`, and a `$ref`, an
    /// array's `items` and a `oneOf`'s table alternative are seen through.
    fn schema_table<'schema>(
        schema: &'schema serde_json::Value,
        pattern: &str,
    ) -> &'schema serde_json::Value {
        let resolve = |mut node: &'schema serde_json::Value| loop {
            if let Some(reference) = node.get("$ref").and_then(|r| r.as_str()) {
                let name = reference.trim_start_matches("#/definitions/");
                node = &schema["definitions"][name];
            } else if let Some(items) = node.get("items") {
                node = items;
            } else if let Some(alternatives) = node.get("oneOf").and_then(|o| o.as_array()) {
                node = alternatives
                    .iter()
                    .find(|alternative| {
                        alternative.get("type").and_then(|t| t.as_str()) != Some("string")
                    })
                    .expect("a table alternative");
            } else {
                return node;
            }
        };
        let mut node = schema;
        for segment in pattern.split('.') {
            node = resolve(if segment == "*" {
                &node["additionalProperties"]
            } else {
                &node["properties"][segment]
            });
        }
        node
    }

    /// N215's anti-drift pin, from the editor's side: every table the editor's
    /// JSON schema describes lists exactly the keys its struct reads, and every
    /// key the schema lists is accepted without a warning. (`vilan-lsp`'s
    /// `manifest_completion` tests hold the server's listing to the same
    /// [`known_tables`], so the struct, the listing and the schema are one set.)
    #[test]
    fn the_editor_schema_lists_exactly_the_keys_the_manifest_reads() {
        let schema = editor_schema();
        let mut sections: Vec<String> = schema["properties"]
            .as_object()
            .expect("top-level properties")
            .keys()
            .cloned()
            .collect();
        sections.sort();
        let mut known: Vec<String> = known_sections()
            .iter()
            .filter(|section| !RETIRED_SECTIONS.contains(section))
            .map(|section| section.to_string())
            .collect();
        known.sort();
        assert_eq!(sections, known, "the top-level sections differ");
        for (pattern, keys) in known_tables() {
            let node = schema_table(&schema, &pattern);
            let mut listed: Vec<String> = node["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("the schema describes no `[{pattern}]`"))
                .keys()
                .cloned()
                .collect();
            listed.sort();
            let mut read: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
            read.sort();
            assert_eq!(
                listed, read,
                "`[{pattern}]` differs between the schema and the struct"
            );
            // And each is accepted without a warning, through the walk itself:
            // a document holding the key at that table's place.
            for key in listed {
                assert_eq!(
                    unknown_key_warnings(&document_with_key_at(&pattern, &key)),
                    Vec::<String>::new(),
                    "`{key}` in `[{pattern}]`"
                );
            }
        }
    }

    /// A document whose only key is `key`, in the table at `pattern` (a `*`
    /// segment becomes a name of the user's; an array-of-tables segment, read
    /// off the shape tree, holds one table).
    fn document_with_key_at(pattern: &str, key: &str) -> toml::Table {
        let segments: Vec<&str> = pattern.split('.').collect();
        let mut is_array = Vec::new();
        let mut shape = &ROOT_SHAPE;
        while is_array.len() < segments.len() {
            let segment = segments[is_array.len()];
            let (_, child) = shape
                .children
                .iter()
                .find(|(name, _)| *name == segment)
                .unwrap_or_else(|| panic!("no table `{segment}` in `{pattern}`"));
            shape = match child {
                ChildShape::Table(child) => {
                    is_array.push(false);
                    child
                }
                ChildShape::ArrayOf(child) => {
                    is_array.push(true);
                    child
                }
                ChildShape::MapOf(child) => {
                    is_array.extend([false, false]);
                    child
                }
            };
        }
        let mut leaf = toml::Table::new();
        leaf.insert(key.to_string(), toml::Value::Boolean(true));
        let mut value = toml::Value::Table(leaf);
        for (segment, array) in segments.iter().zip(is_array).rev() {
            if array {
                value = toml::Value::Array(vec![value]);
            }
            let name = if *segment == "*" {
                "some_name"
            } else {
                segment
            };
            let mut outer = toml::Table::new();
            outer.insert(name.to_string(), value);
            value = toml::Value::Table(outer);
        }
        match value {
            toml::Value::Table(document) => document,
            _ => unreachable!("the outermost value is a table"),
        }
    }

    // ── F190: `[package] backend` ──

    #[test]
    fn package_backend_absent_is_undeclared() {
        let manifest = parse("[package]\nname = \"x\"\n");
        assert_eq!(manifest.package.unwrap().resolved_backend(), None);
    }

    #[test]
    fn package_backend_names_either_backend() {
        for (written, backend) in [("rust", Backend::Rust), ("js", Backend::Js)] {
            let manifest = parse(&format!(
                "[package]\nname = \"x\"\nbackend = \"{written}\"\n"
            ));
            assert!(manifest.validate().is_empty(), "{written}");
            assert_eq!(
                manifest.package.unwrap().resolved_backend(),
                Some(backend),
                "{written}"
            );
        }
    }

    #[test]
    fn unknown_backend_is_an_error_naming_the_two_that_exist() {
        let manifest = parse("[package]\nname = \"x\"\nbackend = \"native\"\n");
        assert_eq!(
            manifest.validate(),
            ["invalid `[package] backend`: unknown backend `native` (expected `js` or `rust`)"]
        );
    }

    #[test]
    fn resolve_std_forgives_a_source_root_path() {
        // The mis-configuration that produced a wall of editor errors:
        // `vilan.stdPath` pointed at `.../std/src` instead of the package
        // directory. Both forms must yield the SAME spec — layers included
        // (a bare-source fallback would drop every platform layer).
        let std_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std");
        let proper = super::resolve_std(&std_dir);
        let forgiven = super::resolve_std(&std_dir.join("src"));
        assert!(!proper.layers.is_empty(), "the real std declares layers");
        assert_eq!(proper.base_root, forgiven.base_root);
        assert_eq!(proper.layers.len(), forgiven.layers.len());
    }

    /// N105: the toolchain root is read from where the MANIFEST is, so a std
    /// whose `[library]` declares `root = "."` answers with the directory that
    /// holds it rather than with the one above that.
    ///
    /// No std in the estate declares it, which is why this was latent rather
    /// than broken: `toolchain_root` counted two levels up from the SOURCE
    /// root, which is right only while the source root is `<package>/src`. A
    /// source-root-less std put the answer one directory too high, and the one
    /// thing that reads the answer is B346's refusal — so the failure mode was
    /// a refusal naming a `macro_std` path that was never the right one to
    /// look at, which is worse than no answer.
    #[test]
    fn n105_a_source_root_less_std_resolves_its_own_toolchain_root() {
        let toolchain =
            std::env::temp_dir().join(format!("vilan_manifest_flat_std_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&toolchain);
        let package = toolchain.join("std");
        std::fs::create_dir_all(&package).expect("stage the flat std");
        std::fs::write(
            package.join("vilan.toml"),
            "[library]\nname = \"std\"\nroot = \".\"\n",
        )
        .expect("write the manifest");
        std::fs::create_dir_all(toolchain.join("macro_std")).expect("stage macro_std");
        std::fs::write(
            toolchain.join("macro_std/vilan.toml"),
            "[library]\nname = \"macro_std\"\n",
        )
        .expect("write macro_std's manifest");

        let std = super::resolve_std(&package);
        assert_eq!(
            std.base_root, package,
            "`root = \".\"` makes the package directory its own source root"
        );
        assert_eq!(
            super::toolchain_root(&std),
            Some(toolchain.as_path()),
            "the toolchain root is the directory HOLDING the std package, \
             whatever the `[library]` declares its source root to be"
        );
        assert_eq!(
            super::macro_std_dir(&std),
            Some(toolchain.join("macro_std")),
            "and `macro_std` is looked for beside the std, not beside the \
             toolchain"
        );
        assert!(
            super::split_toolchain(&std).is_none(),
            "this toolchain is whole — a split verdict here is the one-root \
             rule answering off the wrong root"
        );

        let _ = std::fs::remove_dir_all(&toolchain);
    }

    /// The other half, so the fix cannot be a special case for one shape: the
    /// ordinary `<package>/src` std still answers the same way it always did.
    #[test]
    fn n105_a_src_rooted_std_still_resolves_its_own_toolchain_root() {
        let std_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std");
        let std = super::resolve_std(&std_dir);
        let root = super::toolchain_root(&std).expect("the real std has a toolchain root");
        assert!(
            root.join("macro_std/vilan.toml").is_file(),
            "the tree's own std must resolve the root that carries its \
             `macro_std`, got {}",
            root.display()
        );
        assert!(
            super::split_toolchain(&std).is_none(),
            "the tree's own toolchain is whole"
        );
    }
}
