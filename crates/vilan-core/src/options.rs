//! Code-generation options — what the emitted JavaScript looks like. Resolved
//! from a `preset` (a named starting point that sets every option) plus
//! per-feature overrides, configured under `[build]` in a project's `vilan.toml`.
//!
//! The two modes are independent: a readable **debug** build (indented, with
//! source-name annotations, fewer optimizations) and an optimized **release**
//! build (minified, obfuscated). New optimization knobs are added here as fields
//! with a default in each preset.

/// A named starting point that initializes every option; individual options in
/// `[build]` then override it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    /// Readable output for debugging: indented, source-name annotations.
    Debug,
    /// Optimized output for deployment: minified, obfuscated.
    Release,
}

impl Preset {
    /// Parses a `preset = "..."` value, or `None` if unrecognized.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "debug" => Some(Preset::Debug),
            "release" => Some(Preset::Release),
            _ => None,
        }
    }

    /// Every preset — the closed set the manifest's `preset = "…"` accepts, for
    /// the surfaces that enumerate it (the language server's completion, and
    /// the editor schema pinned against it).
    pub fn all() -> [Preset; 2] {
        [Preset::Debug, Preset::Release]
    }

    /// The preset's name, as written in `vilan.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Preset::Debug => "debug",
            Preset::Release => "release",
        }
    }
}

/// The resolved set of code-generation options for a build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildOptions {
    /// Lay the output out across lines with indentation (vs one flat line). Off:
    /// no line breaks, no leading indent.
    pub indent: bool,
    /// Pad tokens with spaces — around operators, after commas, inside array
    /// brackets (`a + b`, `[ 1, 2 ]`). Off: tight (`a+b`, `[1,2]`).
    pub spaces: bool,
    /// Name generated identifiers after their source (a function `greet` becomes
    /// `greet`, disambiguated on collision) — the most debuggable output. Off: see
    /// `debug_names`. Takes precedence over `debug_names` when on.
    pub readable_names: bool,
    /// When `readable_names` is off, still annotate the obfuscated short names with
    /// their source (`a/*count*/`). Off: obfuscated short names only.
    pub debug_names: bool,
    /// Emit the hot-module-replacement instrumentation (`hmr.md` §5): each
    /// transferable module-level binding's initializer is wrapped in an
    /// `__hmr_adopt` thunk and a matching `__hmr_expose` getter is emitted at the
    /// module tail. Off by default and set ONLY by an HMR-active `run --watch`
    /// (never by `build`), so goldens and release output stay byte-identical. This
    /// is not a user-facing `[build]` knob — `vilan.toml` cannot set it (an
    /// `hmr` key under `[build]` is ignored like any unknown key).
    pub hmr: bool,
    /// Run the `const` INFERENCE sweep (const-eval.md §9): fold every `let`
    /// initializer the const evaluator can settle, and silently leave alone
    /// every one it cannot. On under `release`, OFF under `debug` — folded
    /// computation vanishes from stack traces, so the readable build keeps it
    /// (§9.4). Because debug is also `BuildOptions::default()`, and a bare
    /// `vilan build file.vl` with no manifest resolves the default, the corpus
    /// goldens are unaffected by construction.
    pub infer_const: bool,
    /// What a `dbg(..)` call does in this build (debugging.md §3.3, Q4): the
    /// `debug` preset prints, the `release` preset refuses the build, and
    /// `[build] dbg = "strip"` / `"keep"` overrides either.
    pub dbg: DbgPolicy,
    /// Write a source map beside the emitted JavaScript (debugging.md §5.1,
    /// Q9; E257 S5): `.vl` lines and names in a debugger and in a stack
    /// trace. On under `debug`, off under `release`, and `[build]
    /// source-maps` or `vilan build --source-maps` overrides either. Read only
    /// by the build's writers and `vilan run` — the JavaScript itself is the
    /// same bytes either way, so no golden depends on it.
    pub source_maps: bool,
    /// Whether this JavaScript build is for the dev host of GPU apps
    /// (gfx-dev-host.md 3.4, R3 and R4), and where its node addon is. Set
    /// only by `vilan run`, never by `vilan build` or a manifest: a bundle
    /// built this way names the addon by a path on this machine, so it is a
    /// dev tool and not something to ship. A program that reaches no
    /// `std::gfx` or `std::ui` is the same bytes whatever this says.
    pub dev_host: DevHost,
}

/// Where a JavaScript build sends `std::gfx`'s `__gfx_*` and `std::ui`'s
/// `__ui_*` externs (gfx-dev-host.md 3.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevHost {
    /// Not a dev host build: a program that reaches a GPU module is refused,
    /// saying that `vilan run` runs it on the dev host and `vilan build`
    /// builds it natively (R4).
    #[default]
    Off,
    /// The dev host: every GPU extern forwards to the node addon at this
    /// path, loaded once when the program starts.
    Addon(&'static str),
    /// The dev host was asked for and its addon is not there: a program that
    /// reaches a GPU module is refused with this message, which says what was
    /// looked for and what to do. A program that reaches none builds.
    Missing(&'static str),
}

/// The `[build] dbg` policy (debugging.md Q4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbgPolicy {
    /// Print: the debug preset, and `dbg = "keep"`.
    Keep,
    /// `dbg(x)` is `x`, printing nothing: `dbg = "strip"`.
    Strip,
    /// "`dbg` left in a release build": the release preset's default.
    Refuse,
}

impl DbgPolicy {
    /// Parses a `[build] dbg = "..."` value: `"keep"` or `"strip"`. The
    /// refusal is a preset's default, not a value a manifest asks for.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "keep" => Some(DbgPolicy::Keep),
            "strip" => Some(DbgPolicy::Strip),
            _ => None,
        }
    }
}

impl BuildOptions {
    /// The options a preset starts from, before any per-feature override.
    pub fn from_preset(preset: Preset) -> Self {
        match preset {
            Preset::Debug => Self {
                indent: true,
                spaces: true,
                readable_names: true,
                debug_names: false,
                hmr: false,
                infer_const: false,
                dbg: DbgPolicy::Keep,
                source_maps: true,
                dev_host: DevHost::Off,
            },
            Preset::Release => Self {
                indent: false,
                spaces: false,
                readable_names: false,
                debug_names: false,
                hmr: false,
                infer_const: true,
                dbg: DbgPolicy::Refuse,
                source_maps: false,
                dev_host: DevHost::Off,
            },
        }
    }
}

impl Default for BuildOptions {
    /// Debug — the readable default (matches a plain `vilan build`).
    fn default() -> Self {
        Self::from_preset(Preset::Debug)
    }
}
