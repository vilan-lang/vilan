//! The macro engine's execution core (proposal/macro-engine.md §5): a fueled
//! evaluator over `js::Node` — the transformer's output AST — run inside the
//! compiler. Executing the *emitted* tree rather than the analyzed vilan IR
//! keeps every lowering decision (generic dispatch, monomorphization,
//! value-semantics copies, match compilation) in the transformer, so the
//! interpreter cannot disagree with codegen about what a program means; the
//! residual claim — "this evaluator matches a JS engine on the emitted
//! subset" — is tested directly by the compiled-vs-interpreted equivalence
//! suite (`tests/interpreter.rs`).
//!
//! The emitted subset is tiny and closed: values are undefined / null / bool /
//! number / BigInt / string / array / `Set` / `Map` / closure, plus the one
//! `{ v }` cell `Shared` uses — no general objects (structs are positional
//! arrays), no classes, no prototypes, no `this`. Sandboxing is a *missing
//! capability*, not a check: the impure runtime helpers and `[extern]` host
//! imports simply have no implementation here, and fail as clean
//! "not available at expansion time" errors.
//!
//! Deliberate v1 bounds (each fails loudly, never silently):
//! - `BigInt` is backed by `i128`; overflow is an error (JS BigInt is
//!   arbitrary-precision).
//! - No async: `async`/`await` are rejected — macro bodies are synchronous.
//! - String ops use UTF-16 code-unit semantics like JS; lone surrogates from
//!   slicing are replaced (`from_utf16_lossy`) rather than preserved.

use crate::fx::{FxHashMap as HashMap, FxHashSet as HashSet};
use crate::node::BinaryOp;
use crate::transformer::{ConstSite, JsProgram, js};
use indexmap::IndexMap;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::{Rc, Weak};

/// Execution budgets. Fuel is decremented once per node evaluated; call depth
/// bounds closure/function recursion. Both exhaust into clean errors.
#[derive(Clone, Copy)]
pub struct Limits {
    pub fuel: u64,
    pub call_depth: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 1_000_000,
            call_depth: 512,
        }
    }
}

/// What one `asset::bundle` call costs: a stat plus a whole-file read, priced
/// as work rather than as bytes (the `__bundle_asset` arm says why).
const BUNDLE_FUEL: u64 = 4_096;

/// What one directory entry costs `asset::read_dir` / `read_dir_all`
/// (const-eval.md §3.1). A quarter of [`BUNDLE_FUEL`], and the ratio is the
/// argument: an entry costs the walk a listing row and the stat that
/// classifies it — no bytes read — where `bundle`'s charge prices a
/// whole-file read on top of both. A quarter keeps enumeration visible
/// in the budget (16M fuel buys ~15,600 entries) while leaving the dominant
/// per-entry cost to whatever the program then DOES with the entry, which for
/// the estate recipe is `bundle_as` at four times the price — so the fence
/// that binds first is still the one on the work that copies bytes.
///
/// Charged per entry rather than per byte, unlike `read`: a listing's cost is
/// the walk and not the names, and the loop body that follows runs once per
/// entry, so a per-entry price is the one that bounds it. The count is the
/// FILES returned plus one for the listed directory itself; the directories a
/// recursive walk descends into are not individually charged — a recorded
/// open question on the charging basis (backlog G12).
const DIR_ENTRY_FUEL: u64 = 1_024;

/// How many bytes of a file one fuel buys `asset::digest` (const-eval.md
/// §3.1) — an eighth of `read`'s per-byte rate. `read`'s rate prices two
/// things at once: the I/O, and the arbitrary-length `str` the const program
/// then computes over. `digest` prices only the first — its result is 64
/// characters whatever the file weighs — so the charge bounds how many bytes
/// a BUILD will hash rather than how large a value a program may hold. The
/// book's largest page (40,758 bytes) costs ~5,100 fuel here against ~40,800
/// through `read`; a 128 MB file still exhausts the explicit budget.
const DIGEST_BYTES_PER_FUEL: u64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The fuel budget ran out — the macro-loop backstop.
    Fuel,
    /// Call recursion exceeded the depth cap.
    Depth,
    /// The program needs a capability the expansion environment doesn't have
    /// (async, host imports, an impure helper, an unimplemented host method).
    Unsupported,
    /// The program threw (a vilan `panic`).
    Thrown,
    /// A semantic impossibility for emitted code — indicates a compiler or
    /// interpreter bug, not a user error.
    Internal,
}

#[derive(Debug)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
    /// The named frames the failure unwound through, INNERMOST FIRST — the
    /// only provenance available, since the tree being interpreted is the
    /// transformer's `js::Node` output and carries no spans (const-eval.md
    /// §8.2). Anonymous frames (closures) contribute nothing, so the trace is
    /// the named call chain, not the full stack. Empty on the success path:
    /// `call_value` appends only while returning an error.
    pub trace: Vec<String>,
}

impl Failure {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            trace: Vec::new(),
        }
    }

    fn unsupported(what: impl Into<String>) -> Self {
        Self::new(
            FailureKind::Unsupported,
            format!("{} is not available at expansion time", what.into()),
        )
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Internal, message)
    }
}

/// A compile-time evaluation result (proposal/const-eval.md): the plain-data
/// subset of [`Value`], owned so it can live in `Program` across phases. The
/// transformer serializes it in place of the `const` expression.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstValue {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    BigInt(i128),
    Str(String),
    Array(Vec<ConstValue>),
    Set(Vec<ConstValue>),
    Map(Vec<(ConstValue, ConstValue)>),
    /// G24's CLOSURE SNAPSHOT — the one result that is not plain data, and is
    /// admitted only under `const let` (`const-eval.md` §11: "plain data, or a
    /// closure over plain data"). In the owner's framing it IS plain data: a
    /// `Callable` record whose fields are the captured compile-time values,
    /// over a body the emitter already knows how to write.
    ///
    /// `body` is the ANALYZER's closure entity, not this world's lowering of
    /// it. A const site is lowered by a transformer of its own, whose
    /// generated names are that world's — emitting its arrow into the real
    /// output would reference declarations the output does not have — so what
    /// travels is the entity plus the captures, and the real emitter walks the
    /// closure itself with the captures substituted for its free bindings.
    ///
    /// `captures` is keyed by the const world's emitted name for each captured
    /// binding; `const_eval` hands the emitter the name → binding map it needs
    /// to finish the translation (`Program::const_snapshot_bindings`).
    Callable {
        body: crate::id::Id,
        captures: Vec<(String, ConstValue)>,
    },
}

/// Converts an interpreter value to plain data, or names what blocks it.
///
/// `snapshots` admits G24's closure result: a `const let` binding takes one,
/// every other const site keeps §1's "plain data" rule and the refusal that
/// steers to `const let`.
///
/// `method_tables` are the trait-object tables this run built (G25), by
/// address: an object among them is a `dyn` value's half, which is code the
/// program builds and no data a build can write down.
fn value_to_const(
    value: &Value,
    snapshots: bool,
    method_tables: &HashSet<usize>,
) -> Result<ConstValue, &'static str> {
    Ok(match value {
        Value::Undefined => ConstValue::Undefined,
        Value::Null => ConstValue::Null,
        Value::Bool(b) => ConstValue::Bool(*b),
        Value::Number(n) => ConstValue::Number(*n),
        Value::BigInt(n) => ConstValue::BigInt(*n),
        Value::Str(s) => ConstValue::Str(s.to_string()),
        Value::Array(items) => ConstValue::Array(
            items
                .borrow()
                .iter()
                .map(|item| value_to_const(item, snapshots, method_tables))
                .collect::<Result<_, _>>()?,
        ),
        Value::Set(items) => ConstValue::Set(
            items
                .borrow()
                .values()
                .map(|item| value_to_const(item, snapshots, method_tables))
                .collect::<Result<_, _>>()?,
        ),
        Value::Map(entries) => ConstValue::Map(
            entries
                .borrow()
                .values()
                .map(|(key, value)| {
                    Ok::<_, &'static str>((
                        value_to_const(key, snapshots, method_tables)?,
                        value_to_const(value, snapshots, method_tables)?,
                    ))
                })
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(object) if method_tables.contains(&(Rc::as_ptr(object) as usize)) => {
            return Err(
                "a trait object (a `dyn` value), whose method table is code the \
                        program builds rather than data a build can write down — keep the \
                        concrete type here and let the value meet the `dyn` type where it is \
                        used",
            );
        }
        Value::Object(_) => return Err("a `Shared` cell"),
        Value::Closure(closure) => {
            if !snapshots {
                return Err("a closure");
            }
            let Some(body) = closure.origin else {
                // An arrow the EMITTER synthesized (a getter, a thunk), or a
                // hoisted world declaration: neither is an expression the
                // program wrote, so neither can be snapshotted.
                return Err("a closure the compiler synthesized");
            };
            ConstValue::Callable {
                body,
                captures: closure_captures(closure, snapshots, method_tables)?,
            }
        }
    })
}

/// The compile-time environment a snapshot closes over: every binding the
/// closure's body NAMES that its scope chain holds, below the run's root.
///
/// The root scope is the const world and this site's prelude — the world's
/// functions and the module-level bindings, all of which the real emitter
/// declares for itself — so a name found there is not a capture and is
/// deliberately skipped. What remains is exactly the frames the evaluation
/// built: a `const fun`'s parameters, the `let`s of an enclosing block. Those
/// are the values that must be BAKED, and the ones §11's rule requires to be
/// plain data.
fn closure_captures(
    closure: &ClosureData<'_>,
    snapshots: bool,
    method_tables: &HashSet<usize>,
) -> Result<Vec<(String, ConstValue)>, &'static str> {
    let mut referenced: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    crate::transformer::collect_references(closure.body, &mut referenced);
    let mut captures = Vec::new();
    // Driven by the NAMES the body mentions, in their own sorted order, and
    // never by walking a scope: `Scope::vars` is `fx`-hashed, so an iteration
    // taken from it is a stable function of the hash rather than of the
    // program (`the_scope_map_is_never_iterated` holds exactly this). Looking
    // each name up instead makes the result's order the source's, which is
    // what two builds of one program have to agree on.
    for name in &referenced {
        let mut scope = Some(closure.env.clone());
        while let Some(current) = scope {
            let borrowed = current.borrow();
            // The root scope (the one with no parent) is the world; a name
            // bound there is a world declaration the real emitter writes for
            // itself, not a capture.
            let Some(parent) = borrowed.parent.clone() else {
                break;
            };
            let found = borrowed.vars.get(name.as_str()).cloned();
            drop(borrowed);
            if let Some(value) = found {
                captures.push((
                    name.clone(),
                    value_to_const(&value, snapshots, method_tables)?,
                ));
                break;
            }
            scope = Some(parent);
        }
    }
    Ok(captures)
}

impl ConstValue {
    /// The byte length of this value's emitted literal — the measure the
    /// inferred form's size cap is stated in (const-eval.md §9.3).
    ///
    /// Mirrors `transformer::const_value_to_js` printed TIGHT, which is the
    /// only combination that matters: inference is release-only, and the
    /// release preset emits without spaces. Kept beside `ConstValue` rather
    /// than beside the serializer because it is a property of the value, and
    /// because a caller must be able to ask *before* deciding to serialize.
    pub fn literal_size(&self) -> usize {
        /// `[a,b,c]` — brackets plus the separating commas.
        fn array_size(items: &[ConstValue]) -> usize {
            2 + items.iter().map(ConstValue::literal_size).sum::<usize>()
                + items.len().saturating_sub(1)
        }
        match self {
            // `void 0`, `null`, `true` / `false`.
            ConstValue::Undefined => 6,
            ConstValue::Null => 4,
            ConstValue::Bool(value) => {
                if *value {
                    4
                } else {
                    5
                }
            }
            // G24's snapshot serializes as the closure's own arrow, whose size
            // is the emitter's to know and not this value's. Answering the
            // INFERRED cap's ceiling keeps the one caller honest: inference
            // never admits a closure result (R2 — `const let` is required), so
            // a snapshot reaching the cap is a bug, and reporting "too large"
            // makes it a silent decline rather than a wrong fold.
            ConstValue::Callable { .. } => usize::MAX,
            // The serializer's own special cases, then its shared path.
            ConstValue::Number(number) if number.is_nan() => 3,
            ConstValue::Number(number) if number.is_infinite() => {
                if *number > 0.0 {
                    8
                } else {
                    9
                }
            }
            ConstValue::Number(number) if *number == 0.0 && number.is_sign_negative() => 2,
            ConstValue::Number(number) => js_number_to_string(*number).len(),
            ConstValue::BigInt(number) => format!("{number}n").len(),
            // The quotes plus the escape expansion the JS printer applies, so
            // a string of control bytes is not counted as if it were plain.
            ConstValue::Str(text) => {
                2 + text
                    .chars()
                    .map(|character| match character {
                        '"' | '\\' | '\n' => 2,
                        character if (character as u32) < 0x20 => 6,
                        character => character.len_utf8(),
                    })
                    .sum::<usize>()
            }
            ConstValue::Array(items) => array_size(items),
            // `new Set([…])` / `new Map([[k,v],…])`.
            ConstValue::Set(items) => 9 + array_size(items),
            ConstValue::Map(entries) => {
                let pairs: usize = entries
                    .iter()
                    .map(|(key, value)| 3 + key.literal_size() + value.literal_size())
                    .sum();
                9 + 2 + pairs + entries.len().saturating_sub(1)
            }
        }
    }
}

/// The compile-time file channel's project half: `asset::read`'s host
/// (docs-port.md §3.3) and `asset::bundle`'s (kolt.local 029). The interpreter
/// knows nothing about paths or filesystems — the caller (the const pass)
/// supplies resolution, the actual read, and the build-input recording behind
/// these methods; `Err` is the complete, user-facing reason it did not happen.
pub trait AssetReader {
    fn read(&self, path: &str) -> Result<String, String>;

    /// Registers `path` as a file the build must CARRY, and returns the url the
    /// bundled copy answers on. The bytes never enter the program — a font and
    /// a favicon ride this the same way a `.txt` does — so the reader reads
    /// them only to hash them as a build input.
    ///
    /// `target` is `asset::bundle_as`'s explicitly spelled url, or `None` for
    /// `asset::bundle`, whose target is the path itself (const-eval.md §3.1).
    /// ONE method for both spellings on purpose: the registration, the
    /// tracked-input record, the collision rule and the manifest row are the
    /// same for either, and a second method would be a second implementation
    /// of all four.
    fn bundle(&self, path: &str, target: Option<&str>) -> Result<String, String>;

    /// Lists a directory the build reads at compile time (const-eval.md §3.1):
    /// FILES only, byte-sorted, `/`-separated, and the directory recorded as a
    /// tracked build input. `recursive` is `read_dir_all`'s spelling — every
    /// file beneath `path` as a path relative to it — against `read_dir`'s
    /// immediate bare names. The reader owns the walk; the interpreter owns the
    /// budget, and charges the entries this hands back (const-eval.md §3.1).
    fn read_dir(&self, path: &str, recursive: bool) -> Result<Vec<String>, String>;

    /// The sha-256 of a file's bytes as lowercase hex, with the file recorded
    /// as a tracked build input. Returns the digest and the byte count it was
    /// taken over — the interpreter charges the second (const-eval.md §3.1).
    fn digest(&self, path: &str) -> Result<(String, u64), String>;

    /// `asset::stage` (B308) — a contribution held in the pass's REGISTRY
    /// under a liveness `token`, rather than written to the kind's file. The
    /// registry spans the whole const pass, which is what a per-site
    /// interpreter cannot do for itself: each site gets its own scopes, so a
    /// module has no global of its own to accumulate into and the host holds
    /// it instead.
    fn stage(&self, kind: &str, token: &str, line: &str);

    /// `asset::staged` (B308) — the staged lines of `kind` that SURVIVED, in
    /// `(token, line)` order and deduplicated on that pair, exactly as the
    /// flush orders a keyed kind. `Err` is the user-facing reason the question
    /// cannot be answered yet — which it cannot be until evaluation has
    /// finished, since until then a token may still be named by a site not
    /// evaluated.
    fn staged(&self, kind: &str) -> Result<Vec<String>, String>;
}

/// Everything one const evaluation produced. The result is what the caller
/// wants; assets/stdout/exited are the interpreter's OBSERVABLE EFFECT
/// channels, and which of them a caller may ignore is exactly what separates
/// the two const forms (const-eval.md §9.2). `fuel_used` is the run's
/// measured cost — what the `VILAN_PHASE_TIMING` fuel line reports, so the
/// budget constant can be sized against real workloads instead of estimates.
struct ConstRun {
    value: ConstValue,
    assets: Vec<crate::const_eval::EmittedAsset>,
    /// The end-of-evaluation finalisers this run requested (G23), by emitted
    /// name, in registration order.
    scheduled: Vec<String>,
    stdout: String,
    exited: Option<i32>,
    fuel_used: u64,
}

/// Evaluates one const site against the pass's SHARED world (const-eval.md
/// §10.6) and returns the result as plain data (§1) together with every effect
/// it produced — the two public entries below decide what to do about those.
///
/// The declarations the site reaches, lowered once for the whole pass, are
/// hoisted into a scope this site alone owns, together with its own prelude and
/// its own body. What a per-site mini-program gave — a fresh root scope holding
/// exactly this site's declarations and this site's module-level bindings, and
/// nothing another site evaluated — is what this gives; only the LOWERING is
/// shared.
fn run_const<'a>(
    site: &'a ConstSite<'a>,
    limits: Limits,
    allow_assets: bool,
    snapshots: bool,
    reader: Option<&'a dyn AssetReader>,
) -> Result<ConstRun, Failure> {
    check_reach(&site.imports, &site.helpers)?;
    let mut interpreter = Interpreter::new(limits, allow_assets, snapshots);
    interpreter.reader = reader;
    let value = interpreter.run_const_site(site);
    // Either arm of `value` is owned plain data (`ConstValue` / `Failure`), and
    // so is everything below — nothing borrows a scope-held `Value` past this
    // point, so the run's scopes and their closure cycles are torn down here,
    // on the error paths as much as the success one (leak-soak.md §7.8).
    interpreter.clear_scopes();
    let fuel_used = limits.fuel - interpreter.fuel;
    let scheduled = interpreter
        .scheduled
        .iter()
        .map(|name| name.to_string())
        .collect();
    Ok(ConstRun {
        value: value?,
        assets: interpreter.assets,
        scheduled,
        stdout: interpreter.stdout,
        exited: interpreter.exited,
        fuel_used,
    })
}

/// What [`eval_const`] hands back: the plain-data result, the asset lines the
/// run emitted, and the fuel it consumed (the budget instrument — read back by
/// the const pass for the `VILAN_PHASE_TIMING` line).
pub struct ConstOutcome {
    pub value: ConstValue,
    pub assets: Vec<crate::const_eval::EmittedAsset>,
    /// The end-of-evaluation finalisers this site requested (G23), by the
    /// EMITTED name of each function, in registration order.
    pub scheduled: Vec<String>,
    pub fuel_used: u64,
}

/// The EXPLICIT `const` form (const-eval.md §1): the asset channel is live —
/// this is the one context where `asset::emit` and `asset::read` run (§3,
/// docs-port.md §3.3) — and stdout and `process::exit` are DISCARDED. That is
/// the contract, not an oversight: the user asked for this computation to
/// happen at compile time, and printing is part of the computation that moved.
pub fn eval_const<'a>(
    site: &'a ConstSite<'a>,
    limits: Limits,
    snapshots: bool,
    reader: Option<&'a dyn AssetReader>,
) -> Result<ConstOutcome, Failure> {
    let run = run_const(site, limits, true, snapshots, reader)?;
    Ok(ConstOutcome {
        value: run.value,
        assets: run.assets,
        scheduled: run.scheduled,
        fuel_used: run.fuel_used,
    })
}

/// The INFERRED form (const-eval.md §9.2): the same evaluator under tighter
/// budgets, with every effect channel closed.
///
/// - **Assets are off**, so reaching `asset::emit` is a capability miss and the
///   binding stays runtime. That is §5's "const-only functions never infer",
///   enforced at the reach rather than by a syntactic guess.
/// - **Any observable effect is a refusal.** An inferred fold is invisible, so
///   swallowing a `print` — which the explicit form legitimately does — would
///   silently change a working program's output when someone switched preset.
///   The caller turns the refusal into a silent fallback like any other.
pub fn eval_inferred<'a>(site: &'a ConstSite<'a>, limits: Limits) -> Result<ConstValue, Failure> {
    // No reader either: `asset::read` is const-only, so a fold that reaches it
    // was already refused statically — and the closed channel keeps that true
    // by construction even for a path the static check cannot see.
    let run = run_const(site, limits, false, false, None)?;
    if !run.stdout.is_empty() {
        return Err(Failure::unsupported(
            "output during evaluation (an inferred fold must be observably silent)",
        ));
    }
    if run.exited.is_some() {
        return Err(Failure::unsupported(
            "a process exit during evaluation (an inferred fold must be observably silent)",
        ));
    }
    Ok(run.value)
}

pub struct RunOutput {
    /// Everything `console.log` printed, newline-terminated per call — the
    /// interpreter's analog of the compiled program's stdout.
    pub stdout: String,
    /// `process.exit(code)`'s argument, or 0 for a normal finish.
    pub exit_code: i32,
}

/// Runs a whole transformed program: hoists its function declarations, then
/// executes its statements in order. This is the equivalence suite's entry;
/// macro expansion (Phase 1) drives the same evaluator per `macro fun` call.
pub fn run_program<'a>(program: &'a JsProgram<'a>, limits: Limits) -> Result<RunOutput, Failure> {
    check_capabilities(program)?;
    let mut interpreter = Interpreter::new(limits, false, false);
    let globals = interpreter.root_scope();
    let result = interpreter.exec_body(&program.nodes, &globals);
    // Everything read below — stdout, the exit code, the `Flow` variant, a
    // `Failure` — is owned; no scope-held `Value` is looked at again, so the
    // run's scopes are torn down first (leak-soak.md §7.8).
    interpreter.clear_scopes();
    if let Some(exit_code) = interpreter.exited {
        return Ok(RunOutput {
            stdout: interpreter.stdout,
            exit_code,
        });
    }
    match result {
        Ok(Flow::Normal) => Ok(RunOutput {
            stdout: interpreter.stdout,
            exit_code: 0,
        }),
        Ok(Flow::Return(_)) => Err(Failure::internal("`return` outside a function")),
        Ok(Flow::Break | Flow::Continue) => {
            Err(Failure::internal("`break`/`continue` outside a loop"))
        }
        Ok(Flow::BreakLabel(_)) => Err(Failure::internal("`break <label>` outside its block")),
        Err(failure) => Err(failure),
    }
}

/// A program needing host capabilities cannot run at expansion time.
fn check_capabilities(program: &JsProgram) -> Result<(), Failure> {
    check_reach(&program.imports, &program.helpers)
}

/// The same refusal over what a caller REACHES rather than over a whole
/// program — a const site against the shared world carries its own two lists
/// (const-eval.md §10.6), and they are what it is refused on.
fn check_reach(imports: &[String], helpers: &[&'static str]) -> Result<(), Failure> {
    if !imports.is_empty() {
        return Err(Failure::unsupported("host bindings ([extern])"));
    }
    for helper in helpers {
        // The impure helpers are absent by design; everything else is native.
        if matches!(
            *helper,
            "__stdin_line"
                | "__stdin_bytes"
                | "__term_enter"
                | "__term_leave"
                | "__stdout_write"
                | "__env"
                | "__args"
                | "__random_int"
                | "__random_float"
        ) {
            return Err(Failure::unsupported(format!("`{helper}`")));
        }
    }
    Ok(())
}

/// Which spelling of the channel's line-output direction is emitting.
///
/// The two differ in exactly one thing — whether the contribution carries its
/// own sort key (build-hooks.md §5.3) — and the fence below differs with them
/// in exactly one place, `css`. Everything else about a kind is the same
/// question for both, which is why they share one function rather than two.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EmitSpelling {
    /// `asset::emit(kind, line)` — the line is its own key.
    Unkeyed,
    /// `asset::emit_keyed(kind, key, line)` — the contributor computed the key.
    Keyed,
}

impl EmitSpelling {
    /// The `std::web::asset` path a diagnostic names this spelling by.
    fn name(self) -> &'static str {
        match self {
            EmitSpelling::Unkeyed => "asset::emit",
            EmitSpelling::Keyed => "asset::emit_keyed",
        }
    }
}

/// An emitted kind is an output-path segment, so it must BE one (E94) — for
/// either spelling, since both name the same file the same way.
///
/// The kind names the file the build writes beside its JavaScript —
/// `write_assets` does `output_js.with_extension(kind)` — so a kind carrying a
/// separator or `..` is not a kind at all, it is a path, and it directs the
/// write somewhere the build never chose. This is the write-direction twin of
/// `asset::read`'s escape fence (`const_eval::ProjectReader::read`), and it is
/// deliberately the same shape: lexical, total, and taken before anything
/// touches the filesystem, so the refusal is as deterministic as the channel it
/// guards. One rule covers both shapes an audit found — `../evil` and `a/b` —
/// because they are the same mistake: a kind names ONE file.
///
/// Deliberately NOT a charset allowlist. The rule is structural (one `Normal`
/// component, no separator of either platform's flavour), which refuses every
/// path a kind could become while leaving every kind a real `emit` passes
/// untouched.
///
/// **Shape was only half the question (G7).** One path segment beside the build
/// output can still be a segment the build itself writes there: `emit("vl", …)`
/// in a bare build passed this fence and OVERWROTE THE ENTRY SOURCE at exit 0,
/// because a lone package's outputs sit exactly where its entry does. So the
/// second rule asks *whose* file the segment names, and it asks
/// [`crate::const_eval::build_owned_emit_kind`] — the same list the CLI's per-kind
/// prune reads, so the write side and the prune side can never disagree about
/// what the build owns. `css` alone is admitted: it is owned by the build AND
/// `emit` is how it is written (the whole styling system reaches `<leg>.css`
/// this way); build-hooks.md §5.6 reserves it against a build *hook*, not
/// against the const channel that produces it.
///
/// Taken on the const-evaluated VALUE, so a computed kind is fenced exactly as
/// a literal one is — `emit(kind_name(), …)` with `kind_name()` folding to
/// `"vl"` clobbered the source just as the literal did, and there is no other
/// path to reach here: `asset::emit` is const-only (the const pass refuses any
/// runtime call to it, and `__emit_asset` is a capability miss outside
/// `eval_const`), so the value is always known where this runs.
///
/// **`css` is where the two spellings part (build-hooks.md §5.3/§5.6).** The
/// flush orders the style sidecar by the CSS CASCADE — `assemble_assets`'s
/// comparator reads the line and never the contribution's key — so a
/// `emit_keyed("css", …)` would have its key silently dropped, which is a
/// wrong answer where a refusal costs nothing. The un-keyed spelling stays
/// admitted for the reason G7 admits it: the whole styling system reaches
/// `<leg>.css` through `emit("css", …)`. Refusing the keyed form now is also
/// what keeps §5.3's noted migration open — if `Style::rule` ever passes a
/// band character as its key, the comparator and this arm change together;
/// a key that had been quietly ignored could not be given a meaning later.
fn check_emit_kind(kind: &str, spelling: EmitSpelling) -> Result<(), Failure> {
    let function = spelling.name();
    let one_segment = !kind.is_empty() && !kind.contains('/') && !kind.contains('\\') && {
        let mut components = std::path::Path::new(kind).components();
        matches!(components.next(), Some(std::path::Component::Normal(_)))
            && components.next().is_none()
    };
    if !one_segment {
        return Err(Failure::new(
            FailureKind::Thrown,
            format!(
                "`{function}` kinds name one file beside the build output; \
                 `{kind}` is not one path segment — pass a bare kind like `css`"
            ),
        ));
    }
    if let Some(owned) = crate::const_eval::build_owned_emit_kind(kind) {
        if owned != crate::const_eval::BuildOwnedKind::StyleSidecar {
            return Err(Failure::new(
                FailureKind::Thrown,
                format!(
                    "`{function}` kinds name one file beside the build output, and \
                     `{kind}` collides with {} — pass a kind of the program's own, \
                     like `routes`",
                    owned.collides_with()
                ),
            ));
        }
        if spelling == EmitSpelling::Keyed {
            return Err(Failure::new(
                FailureKind::Thrown,
                format!(
                    "`asset::emit_keyed` cannot order the `{kind}` kind: the style \
                     sidecar is ordered by the CSS cascade, not by a contribution's \
                     key — write a rule with `asset::emit`, or let `std::web::style` own \
                     the sheet"
                ),
            ));
        }
    }
    Ok(())
}

/// Runs one function of a transformed program — the macro-expansion entry
/// (macro-engine.md §3). Executes the program's top level first (hoisting its
/// functions, initializing module-level globals), then calls `entry` with the
/// given argument expressions, expecting a `macro_std` `Source` back (a
/// one-field struct, compiled to `[text]`); returns its text.
pub fn run_entry<'a>(
    program: &'a JsProgram<'a>,
    entry: &str,
    arguments: &'a [js::Node<'a>],
    limits: Limits,
) -> Result<String, Failure> {
    check_capabilities(program)?;
    let mut interpreter = Interpreter::new(limits, false, false);
    let text = interpreter.run_macro_entry(program, entry, arguments);
    // The expansion is an owned `String` (a `Failure` likewise), and the
    // expansion cache upstream stores only that text — no `Value` from a macro
    // run outlives it, so a macro run's scopes are torn down exactly as a
    // const run's are (leak-soak.md §7.8).
    interpreter.clear_scopes();
    text
}

// --- Values ---

/// A `Set`/`Map` key: JS SameValueZero over the primitives vilan admits as
/// keys (`NaN` equals itself, `-0` equals `0`). Emitted code never keys a
/// container by a reference value; hitting one is an internal error.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Undefined,
    Null,
    Bool(bool),
    /// The f64's bits with `NaN` canonicalized and `-0` folded to `0`.
    Number(u64),
    BigInt(i128),
    Str(Rc<str>),
}

impl Key {
    fn of(value: &Value) -> Result<Self, Failure> {
        Ok(match value {
            Value::Undefined => Key::Undefined,
            Value::Null => Key::Null,
            Value::Bool(x) => Key::Bool(*x),
            Value::Number(n) => {
                let canonical = if n.is_nan() {
                    f64::NAN
                } else if *n == 0.0 {
                    0.0
                } else {
                    *n
                };
                Key::Number(canonical.to_bits())
            }
            Value::BigInt(n) => Key::BigInt(*n),
            Value::Str(s) => Key::Str(s.clone()),
            _ => {
                return Err(Failure::internal(
                    "a non-primitive Set/Map key reached the interpreter",
                ));
            }
        })
    }
}

#[derive(Clone)]
enum Value<'a> {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    BigInt(i128),
    Str(Rc<str>),
    Array(Rc<RefCell<Vec<Value<'a>>>>),
    /// JS `Set`: insertion-ordered, SameValueZero identity. Stores the first
    /// inserted value per key so iteration yields the original values.
    Set(Rc<RefCell<IndexMap<Key, Value<'a>>>>),
    /// JS `Map`: insertion-ordered; stores `(original key value, value)`.
    Map(Rc<RefCell<IndexMap<Key, (Value<'a>, Value<'a>)>>>),
    /// The one object shape emitted code uses: `Shared`'s `{ v }` cell, plus
    /// whatever `JSON.parse` produces. Cloned by reference (like `__clone`).
    Object(Rc<RefCell<IndexMap<Rc<str>, Value<'a>>>>),
    Closure(Rc<ClosureData<'a>>),
}

struct ClosureData<'a> {
    parameters: &'a [js::Parameter],
    body: &'a [js::Node<'a>],
    env: Env<'a>,
    /// The declaration name for named functions (inspect prints it).
    name: Option<&'a str>,
    /// G24: the analyzer CLOSURE ENTITY this value was made from, carried
    /// through from the lowered arrow (`js::Closure::origin`) so a const
    /// result that IS a closure can name the body the real emitter must walk.
    origin: Option<crate::id::Id>,
}

// --- Environment ---

type Env<'a> = Rc<RefCell<Scope<'a>>>;

struct Scope<'a> {
    vars: HashMap<&'a str, Value<'a>>,
    parent: Option<Env<'a>>,
}

thread_local! {
    /// Scopes created minus scopes dropped, on this thread — the instrument
    /// behind M8's pin (leak-soak.md §7.8). A scope that declares a function
    /// holds a `Value::Closure` whose `env` is that scope: a reference cycle
    /// `Rc` cannot collect, so before the per-run teardown every such scope
    /// outlived its run and this counter grew without bound. With the teardown
    /// it must return to exactly where it started once every run on the thread
    /// has finished — only a counter can say so, because the leak is
    /// behaviour-neutral by construction. One `Cell` bump per scope is
    /// unmeasurable beside the `Rc`/`RefCell`/`HashMap` the scope itself costs.
    static LIVE_SCOPE_COUNT: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// Scopes currently alive on this thread (created minus dropped). Zero once
/// every interpreter run on the thread has completed; a positive residue is a
/// scope kept alive past its run's teardown — M8's leak. See
/// [`LIVE_SCOPE_COUNT`].
pub fn live_scope_count() -> isize {
    LIVE_SCOPE_COUNT.with(std::cell::Cell::get)
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        LIVE_SCOPE_COUNT.with(|count| count.set(count.get() - 1));
    }
}

fn lookup<'a>(env: &Env<'a>, name: &str) -> Option<Value<'a>> {
    let scope = env.borrow();
    if let Some(value) = scope.vars.get(name) {
        return Some(value.clone());
    }
    scope
        .parent
        .as_ref()
        .and_then(|parent| lookup(parent, name))
}

/// Writes through the scope chain to wherever `name` is bound. Emitted code
/// always declares before assigning, so a miss is an internal error.
fn assign<'a>(env: &Env<'a>, name: &'a str, value: Value<'a>) -> Result<(), Failure> {
    let mut scope = env.borrow_mut();
    if let Some(slot) = scope.vars.get_mut(name) {
        *slot = value;
        return Ok(());
    }
    match &scope.parent {
        Some(parent) => {
            let parent = parent.clone();
            drop(scope);
            assign(&parent, name, value)
        }
        None => Err(Failure::internal(format!(
            "assignment to undeclared `{name}`"
        ))),
    }
}

// --- Control flow ---

enum Flow<'a> {
    Normal,
    Return(Value<'a>),
    Break,
    /// `break <label>` — B214's `main` wrapper. It propagates outward through
    /// every loop and body (each one's `other => return Ok(other)` arm) until
    /// the [`js::Node::Labeled`] block naming it swallows it, which is what
    /// makes it leave `main` rather than the loop it was written inside.
    BreakLabel(&'a str),
    Continue,
}

struct Interpreter<'a> {
    fuel: u64,
    depth_left: u32,
    stdout: String,
    /// Set by `process.exit(code)`. Exit unwinds as an error through every
    /// frame (node exits the whole process from anywhere); `run_program`
    /// checks this first and converts the unwind back into success.
    exited: Option<i32>,
    /// The contributions `asset::emit` / `asset::emit_keyed` accumulated
    /// (const-eval.md §3, build-hooks.md §5.3), in call order — which is
    /// exactly what the flush must NOT read, and does not.
    assets: Vec<crate::const_eval::EmittedAsset>,
    /// `asset::emit` is live only under `eval_const`; anywhere else it is a
    /// capability miss.
    allow_assets: bool,
    /// G24: whether this run's RESULT may be a closure snapshot. Set only for
    /// a `const let` binding's initializer — every other const site keeps §1's
    /// "a `const` result must be plain data", and inference never admits one
    /// (R2: the declaration is required).
    snapshots: bool,
    /// `asset::read`'s host (docs-port.md §3.3) — present only under
    /// `eval_const` with a project to read from. `None` with `allow_assets`
    /// set means the context has no file channel (the wasm playground outside
    /// its overlay); the read then fails as a clean capability miss.
    reader: Option<&'a dyn AssetReader>,
    /// The end-of-evaluation finalisers this run requested (G23), by the
    /// EMITTED name of the function each request named, in registration order
    /// and deduplicated — a set, so three requests for one function are one
    /// finaliser. The emitted name is the identity because one name generator
    /// serves the whole const pass, so two reached functions can never share
    /// one emitted name (`ConstWorld::resolve_trace` rests on the same fact).
    scheduled: Vec<Rc<str>>,
    /// G25: every trait-object table this run built, by address — so a result
    /// holding one is refused as the `dyn` value it is, not as an object.
    method_tables: HashSet<usize>,
    /// The per-run scope registry (leak-soak.md §7.8): every scope this run
    /// created, weakly held. A hoisted or expression-position function is a
    /// `Value::Closure` whose `env` is the scope holding it — a reference
    /// cycle `Rc` cannot collect, one per function per scope that binds it,
    /// so every run used to strand its root scope (and, for a function
    /// declared inside a body, the call scope) with everything they bound.
    /// [`Interpreter::clear_scopes`] walks this and breaks every cycle once
    /// the run's result is owned plain data. Weak, so the registry never
    /// extends a scope's life: one that died naturally mid-run costs its slot
    /// and nothing else, and the run's liveness is exactly what it was.
    scopes: Vec<Weak<RefCell<Scope<'a>>>>,
    /// The next `Shared::identity` stamp this run will mint (M66) — the
    /// interpreter's half of the emitted `__shared_identity_next`. Per RUN, so
    /// a const evaluation or a macro expansion answers the same numbers
    /// whatever ran before it; `1` first, because `0 - 1` is the rpc runtime's
    /// "no cell identity" sentinel and nothing should be able to collide with
    /// it. A float because every interpreter number is one.
    next_shared_identity: f64,
    /// The `Shared` cells a `__dbg_shared` is inside, by address (debugging.md
    /// S1b's cycle cut, mirrored).
    dbg_inside: Vec<usize>,
}

impl<'a> Interpreter<'a> {
    fn new(limits: Limits, allow_assets: bool, snapshots: bool) -> Self {
        Self {
            fuel: limits.fuel,
            depth_left: limits.call_depth,
            stdout: String::new(),
            exited: None,
            assets: Vec::new(),
            allow_assets,
            snapshots,
            reader: None,
            scheduled: Vec::new(),
            method_tables: HashSet::default(),
            scopes: Vec::new(),
            next_shared_identity: 1.0,
            dbg_inside: Vec::new(),
        }
    }

    // --- Scopes ---

    /// A run's root scope. These two methods are the ONLY places a scope is
    /// created, so every scope is born registered and the teardown below can
    /// reach them all — a constructor outside the registry would quietly
    /// reopen the leak.
    fn root_scope(&mut self) -> Env<'a> {
        self.register(Scope {
            vars: HashMap::default(),
            parent: None,
        })
    }

    /// A child scope over `parent`: a block, a loop iteration, a call frame.
    fn child_scope(&mut self, parent: &Env<'a>) -> Env<'a> {
        self.register(Scope {
            vars: HashMap::default(),
            parent: Some(parent.clone()),
        })
    }

    fn register(&mut self, scope: Scope<'a>) -> Env<'a> {
        LIVE_SCOPE_COUNT.with(|count| count.set(count.get() + 1));
        let scope = Rc::new(RefCell::new(scope));
        self.scopes.push(Rc::downgrade(&scope));
        scope
    }

    /// The teardown: clears the bindings of every registered scope still
    /// alive, breaking every closure–scope cycle the run built.
    ///
    /// The soundness condition (leak-soak.md §7.8): a caller may invoke this
    /// only once the run's result has been extracted to owned plain data —
    /// `ConstValue`, `RunOutput`, an expansion's `String`, a `Failure` — so
    /// no `Value` read after this point resolves through a cleared scope.
    /// `Value`, `Scope` and `Env` are private to this module and the module
    /// holds no statics, so nothing outside a run's own entry function can be
    /// holding a scope-held `Value` when its entry returns.
    fn clear_scopes(&mut self) {
        for scope in self.scopes.drain(..) {
            if let Some(scope) = scope.upgrade() {
                scope.borrow_mut().vars.clear();
            }
        }
    }

    // --- Runs ---

    /// One const site's evaluation, to the owned result: hoists the site's
    /// three sections as one body, runs them as one body — a mini-program held
    /// the same three sections in the same order in a single `nodes` list —
    /// and extracts `__const_result` to plain data. Split from [`run_const`]
    /// so the teardown there covers every exit, the error paths included.
    fn run_const_site(&mut self, site: &'a ConstSite<'a>) -> Result<ConstValue, Failure> {
        let globals = self.root_scope();
        Self::hoist(site.world.iter().copied(), &globals)?;
        Self::hoist(site.prelude.iter(), &globals)?;
        Self::hoist(site.body.iter(), &globals)?;
        for section in [
            self.exec_statements(site.world.iter().copied(), &globals)?,
            self.exec_statements(site.prelude.iter(), &globals)?,
            self.exec_statements(site.body.iter(), &globals)?,
        ] {
            if !matches!(section, Flow::Normal) {
                return Err(Failure::internal(
                    "control flow escaped the const expression",
                ));
            }
        }
        let Some(result) = lookup(&globals, "__const_result") else {
            return Err(Failure::internal(
                "the const result binding was not emitted",
            ));
        };
        value_to_const(&result, self.snapshots, &self.method_tables).map_err(|what| {
            Failure::new(
                FailureKind::Unsupported,
                format!("a `const` result must be plain data; this evaluates to {what}"),
            )
        })
    }

    /// One macro expansion, to the owned text: runs the world's top level,
    /// calls `entry`, and reads the returned `Source`'s text. Split from
    /// [`run_entry`] so the teardown there covers every exit.
    fn run_macro_entry(
        &mut self,
        program: &'a JsProgram<'a>,
        entry: &str,
        arguments: &'a [js::Node<'a>],
    ) -> Result<String, Failure> {
        let globals = self.root_scope();
        match self.exec_body(&program.nodes, &globals)? {
            Flow::Normal => {}
            _ => return Err(Failure::internal("control flow escaped the top level")),
        }
        let Some(callee) = lookup(&globals, entry) else {
            return Err(Failure::internal(format!(
                "the macro entry `{entry}` was not emitted"
            )));
        };
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            values.push(self.eval(argument, &globals)?);
        }
        let result = self.call_value(&callee, values)?;
        // A `Source` is `struct Source { text: str }` — the one-field
        // positional array `[text]`.
        if let Value::Array(slots) = &result {
            let slots = slots.borrow();
            if let Some(Value::Str(text)) = slots.first() {
                return Ok(text.to_string());
            }
        }
        Err(Failure::new(
            FailureKind::Thrown,
            "the macro did not return a `Source` (build one with `macro_std::source(..)`)"
                .to_string(),
        ))
    }

    fn charge(&mut self) -> Result<(), Failure> {
        if self.fuel == 0 {
            return Err(Failure::new(
                FailureKind::Fuel,
                "the fuel budget was exhausted".to_string(),
            ));
        }
        self.fuel -= 1;
        Ok(())
    }

    /// A bulk charge for work proportional to data, not to evaluated nodes —
    /// `asset::read` pays one unit per byte read, so fuel bounds the bytes a
    /// const evaluation can pull in exactly as it bounds the nodes it can
    /// run. Draining to zero here still completes the current operation; the
    /// NEXT node's `charge` reports the exhaustion.
    fn charge_amount(&mut self, amount: u64) -> Result<(), Failure> {
        if self.fuel < amount {
            self.fuel = 0;
            return Err(Failure::new(
                FailureKind::Fuel,
                "the fuel budget was exhausted".to_string(),
            ));
        }
        self.fuel -= amount;
        Ok(())
    }

    // --- Statements ---

    /// Executes a statement list: function declarations hoist (bound over the
    /// current scope before anything runs, as JS hoists them), then statements
    /// run in order.
    fn exec_body(&mut self, body: &'a [js::Node<'a>], env: &Env<'a>) -> Result<Flow<'a>, Failure> {
        Self::hoist(body.iter(), env)?;
        self.exec_statements(body.iter(), env)
    }

    /// Binds every function declaration in `nodes` over `env`, as JS hoists
    /// them — the first half of [`Interpreter::exec_body`], split out so a const
    /// site can hoist its shared world, its prelude and its own body together
    /// before any of the three runs (`const-eval.md` §10.6).
    fn hoist(nodes: impl Iterator<Item = &'a js::Node<'a>>, env: &Env<'a>) -> Result<(), Failure> {
        for node in nodes {
            if let js::Node::Function(function) = node {
                if function.is_async {
                    return Err(Failure::unsupported("async (macro bodies are synchronous)"));
                }
                let closure = Value::Closure(Rc::new(ClosureData {
                    parameters: &function.parameters,
                    body: &function.body,
                    env: env.clone(),
                    name: Some(function.name.as_str()),
                    origin: None,
                }));
                env.borrow_mut()
                    .vars
                    .insert(function.name.as_str(), closure);
            }
        }
        Ok(())
    }

    /// Runs `nodes` in order — the second half of [`Interpreter::exec_body`].
    fn exec_statements(
        &mut self,
        nodes: impl Iterator<Item = &'a js::Node<'a>>,
        env: &Env<'a>,
    ) -> Result<Flow<'a>, Failure> {
        for node in nodes {
            match self.exec_statement(node, env)? {
                Flow::Normal => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_statement(
        &mut self,
        node: &'a js::Node<'a>,
        env: &Env<'a>,
    ) -> Result<Flow<'a>, Failure> {
        self.charge()?;
        match node {
            js::Node::Function(_) => Ok(Flow::Normal), // hoisted
            js::Node::LetVariable(variable) | js::Node::ConstVariable(variable) => {
                let value = self.eval(&variable.value, env)?;
                env.borrow_mut().vars.insert(variable.name.as_str(), value);
                Ok(Flow::Normal)
            }
            js::Node::Return(value) => {
                let value = self.eval(value, env)?;
                Ok(Flow::Return(value))
            }
            js::Node::Break => Ok(Flow::Break),
            js::Node::BreakLabel(label) => Ok(Flow::BreakLabel(label.as_str())),
            // `<label>: { <body> }` (B214). Its own break lands here and
            // completes normally; anything else — a break for an enclosing
            // label, a `return`, a loop's `break`/`continue` — passes through.
            js::Node::Labeled(label, body) => {
                let scope = self.child_scope(env);
                match self.exec_body(body, &scope)? {
                    Flow::BreakLabel(broken) if broken == label.as_str() => Ok(Flow::Normal),
                    other => Ok(other),
                }
            }
            js::Node::Continue => Ok(Flow::Continue),
            js::Node::Throw(value) => {
                let value = self.eval(value, env)?;
                Err(Failure::new(
                    FailureKind::Thrown,
                    self.to_js_string(&value)?,
                ))
            }
            js::Node::If(branch) => self.exec_if(branch, env),
            // `try { <body> } finally { <finally> }` — scope-end destruction
            // (destruction.md §7). The body's completion (a value, a `Flow`, or a
            // thrown `Failure`) is held while the `finally` runs; the `finally`'s
            // own abnormal completion REPLACES the in-flight one, matching JS —
            // and §5's "a drop that panics during unwind replaces the in-flight
            // error". `ret` / `break` / `continue` / a throw in the body all run
            // the `finally` on the way out.
            js::Node::Try(body, finally) => {
                let body_result = self.exec_body(body, env);
                match self.exec_body(finally, env)? {
                    Flow::Normal => body_result,
                    other => Ok(other),
                }
            }
            js::Node::While(condition, body) => {
                loop {
                    self.charge()?;
                    let condition = self.eval(condition, env)?;
                    if !truthy(&condition) {
                        break;
                    }
                    // A fresh scope per iteration: `let`s inside the body are
                    // per-iteration bindings (closures capture each turn's).
                    let iteration = self.child_scope(env);
                    match self.exec_body(body, &iteration)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        other => return Ok(other),
                    }
                }
                Ok(Flow::Normal)
            }
            js::Node::ForOf(binding, iterable, body) => {
                let iterable = self.eval(iterable, env)?;
                match iterable {
                    // Index-based over the live array, like the JS array
                    // iterator: element writes during iteration are visible.
                    Value::Array(items) => {
                        let mut index = 0;
                        loop {
                            let element = {
                                let items = items.borrow();
                                if index >= items.len() {
                                    break;
                                }
                                items[index].clone()
                            };
                            index += 1;
                            match self.run_for_iteration(binding, element, body, env)? {
                                Flow::Normal | Flow::Continue => {}
                                Flow::Break => break,
                                other => return Ok(other),
                            }
                        }
                    }
                    Value::Set(entries) => {
                        let snapshot: Vec<Value> = entries.borrow().values().cloned().collect();
                        for element in snapshot {
                            match self.run_for_iteration(binding, element, body, env)? {
                                Flow::Normal | Flow::Continue => {}
                                Flow::Break => break,
                                other => return Ok(other),
                            }
                        }
                    }
                    Value::Map(entries) => {
                        let snapshot: Vec<Value> = entries
                            .borrow()
                            .values()
                            .map(|(key, value)| {
                                Value::Array(Rc::new(RefCell::new(vec![
                                    key.clone(),
                                    value.clone(),
                                ])))
                            })
                            .collect();
                        for element in snapshot {
                            match self.run_for_iteration(binding, element, body, env)? {
                                Flow::Normal | Flow::Continue => {}
                                Flow::Break => break,
                                other => return Ok(other),
                            }
                        }
                    }
                    other => {
                        return Err(Failure::internal(format!(
                            "for..of over a non-iterable ({})",
                            type_name(&other)
                        )));
                    }
                }
                Ok(Flow::Normal)
            }
            // An expression in statement position (calls, assignments).
            other => {
                self.eval(other, env)?;
                Ok(Flow::Normal)
            }
        }
    }

    fn run_for_iteration(
        &mut self,
        binding: &'a str,
        element: Value<'a>,
        body: &'a [js::Node<'a>],
        env: &Env<'a>,
    ) -> Result<Flow<'a>, Failure> {
        let iteration = self.child_scope(env);
        iteration.borrow_mut().vars.insert(binding, element);
        self.exec_body(body, &iteration)
    }

    fn exec_if(
        &mut self,
        branch: &'a js::IfBranch<'a>,
        env: &Env<'a>,
    ) -> Result<Flow<'a>, Failure> {
        match branch {
            js::IfBranch::If(condition, body, else_) => {
                let condition = self.eval(condition, env)?;
                if truthy(&condition) {
                    let scope = self.child_scope(env);
                    self.exec_body(body, &scope)
                } else if let Some(else_) = else_ {
                    self.exec_if(else_, env)
                } else {
                    Ok(Flow::Normal)
                }
            }
            js::IfBranch::Else(body) => {
                let scope = self.child_scope(env);
                self.exec_body(body, &scope)
            }
        }
    }

    // --- Expressions ---

    fn eval(&mut self, node: &'a js::Node<'a>, env: &Env<'a>) -> Result<Value<'a>, Failure> {
        self.charge()?;
        match node {
            js::Node::Void => Ok(Value::Undefined),
            js::Node::Null => Ok(Value::Null),
            js::Node::Bool(x) => Ok(Value::Bool(*x)),
            js::Node::String(x) => Ok(Value::Str(Rc::from(x.as_ref()))),
            js::Node::Number(whole, fraction) => parse_number_literal(whole, fraction.as_deref()),
            js::Node::Array(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    if let js::Node::Spread(operand) = item {
                        let operand = self.eval(operand, env)?;
                        spread_into(&operand, &mut values)?;
                    } else {
                        values.push(self.eval(item, env)?);
                    }
                }
                Ok(Value::Array(Rc::new(RefCell::new(values))))
            }
            // A124 R3's vtable, the one producer of an object literal: keys in
            // written order, values evaluated left to right, exactly as the
            // emitted JS evaluates them.
            js::Node::Vtable(entries) => {
                let mut object: IndexMap<Rc<str>, Value<'a>> = IndexMap::default();
                for (name, value) in entries {
                    let value = self.eval(value, env)?;
                    object.insert(Rc::from(name.as_str()), value);
                }
                let table = Rc::new(RefCell::new(object));
                self.method_tables.insert(Rc::as_ptr(&table) as usize);
                Ok(Value::Object(table))
            }
            js::Node::Spread(_) => Err(Failure::internal("spread outside an array literal")),
            js::Node::Local(name) => self.eval_local(name, env),
            js::Node::Closure(closure) => {
                if closure.is_async {
                    return Err(Failure::unsupported("async (macro bodies are synchronous)"));
                }
                Ok(Value::Closure(Rc::new(ClosureData {
                    parameters: &closure.parameters,
                    body: &closure.body,
                    env: env.clone(),
                    name: None,
                    origin: closure.origin,
                })))
            }
            js::Node::Function(function) => {
                // A function in expression position (never emitted today, but
                // exec_body's hoisting handles the statement form; keep the
                // expression form coherent).
                Ok(Value::Closure(Rc::new(ClosureData {
                    parameters: &function.parameters,
                    body: &function.body,
                    env: env.clone(),
                    name: Some(function.name.as_str()),
                    origin: None,
                })))
            }
            js::Node::Await(_) => Err(Failure::unsupported("await (macro bodies are synchronous)")),
            js::Node::Unary(operator, operand) => {
                let operand = self.eval(operand, env)?;
                match operator {
                    '!' => Ok(Value::Bool(!truthy(&operand))),
                    '-' => match operand {
                        Value::Number(n) => Ok(Value::Number(-n)),
                        Value::BigInt(n) => n
                            .checked_neg()
                            .map(Value::BigInt)
                            .ok_or_else(bigint_overflow),
                        other => Err(Failure::internal(format!(
                            "unary `-` on {}",
                            type_name(&other)
                        ))),
                    },
                    other => Err(Failure::internal(format!("unary operator `{other}`"))),
                }
            }
            js::Node::Binary(op, lhs, rhs) => self.eval_binary(*op, lhs, rhs, env),
            js::Node::Assignment(target, value) => {
                let value = self.eval(value, env)?;
                self.write_target(target, value.clone(), env)?;
                Ok(value)
            }
            js::Node::Property(subject, member) => {
                let subject = self.eval(subject, env)?;
                self.read_property(&subject, member)
            }
            js::Node::PropertyIndex(subject, index) => {
                let subject = self.eval(subject, env)?;
                let index = self.eval(index, env)?;
                self.read_index(&subject, &index)
            }
            js::Node::Call(subject, arguments) => self.eval_call(subject, arguments, env),
            // B224's comma sequence: every item is evaluated, left to right,
            // and the LAST one is the value — which is how a short-circuit
            // operator's right operand runs the statements it needs without
            // leaving expression position. An empty sequence cannot be built
            // (the operand's own value is always its final item), so the
            // fallback is unreachable rather than meaningful.
            js::Node::Sequence(items) => {
                let mut value = Value::Undefined;
                for item in items {
                    value = self.eval(item, env)?;
                }
                Ok(value)
            }
            other => Err(Failure::internal(format!(
                "statement node in expression position: {other:?}"
            ))),
        }
    }

    fn eval_local(&mut self, name: &'a str, env: &Env<'a>) -> Result<Value<'a>, Failure> {
        if let Some(value) = lookup(env, name) {
            return Ok(value);
        }
        // Free names are host references; the renamer guarantees user bindings
        // never collide with these (they're reserved).
        Err(match name {
            "__stdin_line" | "__stdin_bytes" | "__term_enter" | "__term_leave"
            | "__stdout_write" | "__env" | "__args" | "__random_int" | "__random_float"
            | "__timer" => Failure::unsupported(format!("`{name}`")),
            // F1 M2, native-ui.md P1: a desktop window (`std::window`) and a
            // GPU window (`std::gfx`) are host capabilities the evaluator has
            // none of, BY DESIGN — a clean capability miss.
            _ if crate::transformer::native_only_extern(name).is_some()
                || crate::transformer::gpu_extern(name).is_some() =>
            {
                Failure::unsupported(format!("`{name}`"))
            }
            _ => Failure::internal(format!("`{name}` is not defined")),
        })
    }

    // --- Calls ---

    fn eval_call(
        &mut self,
        subject: &'a js::Node<'a>,
        arguments: &'a [js::Node<'a>],
        env: &Env<'a>,
    ) -> Result<Value<'a>, Failure> {
        // Host forms are dispatched structurally, before generic evaluation:
        // `console.log(..)` / `process.exit(..)` are Property calls on free
        // names; everything else host-side is a dotted `Local` name.
        if let js::Node::Property(receiver, method) = subject {
            if let js::Node::Local(base) = &**receiver
                && lookup(env, base).is_none()
            {
                return self.call_host_property(base, method, arguments, env);
            }
            let receiver = self.eval(receiver, env)?;
            let mut values = Vec::with_capacity(arguments.len());
            for argument in arguments {
                values.push(self.eval(argument, env)?);
            }
            return self.call_method(&receiver, method, values);
        }
        if let js::Node::Local(name) = subject
            && lookup(env, name).is_none()
        {
            let mut values = Vec::with_capacity(arguments.len());
            for argument in arguments {
                values.push(self.eval(argument, env)?);
            }
            return self.call_host(name, values);
        }
        let callee = self.eval(subject, env)?;
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            values.push(self.eval(argument, env)?);
        }
        self.call_value(&callee, values)
    }

    fn call_value(
        &mut self,
        callee: &Value<'a>,
        arguments: Vec<Value<'a>>,
    ) -> Result<Value<'a>, Failure> {
        let Value::Closure(closure) = callee else {
            return Err(Failure::internal(format!(
                "call of a non-function ({})",
                type_name(callee)
            )));
        };
        if self.depth_left == 0 {
            return Err(Failure::new(
                FailureKind::Depth,
                "the call-depth cap was exceeded".to_string(),
            ));
        }
        self.depth_left -= 1;
        let scope = self.child_scope(&closure.env);
        {
            let mut scope = scope.borrow_mut();
            for (index, parameter) in closure.parameters.iter().enumerate() {
                let value = arguments.get(index).cloned().unwrap_or(Value::Undefined);
                scope.vars.insert(parameter.name.as_str(), value);
            }
        }
        let result = self.exec_body(closure.body, &scope);
        self.depth_left += 1;
        // The frame trace is built on the way OUT: each named callee the error
        // unwinds through appends itself, so the vector reads innermost first
        // and the success path pays nothing (const-eval.md §8.2).
        let flow = match result {
            Ok(flow) => flow,
            Err(mut failure) => {
                if let Some(name) = closure.name {
                    failure.trace.push(name.to_string());
                }
                return Err(failure);
            }
        };
        match flow {
            Flow::Return(value) => Ok(value),
            Flow::Normal => Ok(Value::Undefined),
            Flow::Break | Flow::Continue | Flow::BreakLabel(_) => {
                Err(Failure::internal("`break`/`continue` escaped a function"))
            }
        }
    }

    /// `console.log(..)` and `process.exit(..)` — the only Property-shaped
    /// host calls the backend emits.
    fn call_host_property(
        &mut self,
        base: &str,
        method: &str,
        arguments: &'a [js::Node<'a>],
        env: &Env<'a>,
    ) -> Result<Value<'a>, Failure> {
        match (base, method) {
            ("console", "log") => {
                let mut values = Vec::with_capacity(arguments.len());
                for argument in arguments {
                    values.push(self.eval(argument, env)?);
                }
                let mut line = String::new();
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        line.push(' ');
                    }
                    line.push_str(&self.inspect(value, true)?);
                }
                self.stdout.push_str(&line);
                self.stdout.push('\n');
                Ok(Value::Undefined)
            }
            ("process", "exit") => {
                let code = match arguments.first() {
                    Some(node) => match self.eval(node, env)? {
                        Value::Number(n) => n as i32,
                        Value::Undefined => 0,
                        other => {
                            return Err(Failure::internal(format!(
                                "process.exit with {}",
                                type_name(&other)
                            )));
                        }
                    },
                    None => 0,
                };
                self.exited = Some(code);
                Err(Failure::internal("process.exit unwind"))
            }
            ("process", _) | ("document", _) | ("window", _) => {
                Err(Failure::unsupported(format!("`{base}.{method}`")))
            }
            _ => Err(Failure::internal(format!(
                "unknown host call `{base}.{method}`"
            ))),
        }
    }

    /// The `dbg` printer's document helpers (debugging.md S1, S3), mirroring
    /// `helper_source`'s `__dbg` block: a document is a string, or a group
    /// object `{ o, c, p, e, f }`. `print` writes an aggregate through them
    /// (`__dbg_flat`), so the equivalence suite meets them in ordinary programs.
    /// The writers (`__dbg`, `__dbg_value`, ..) print to stderr, which the
    /// macro engine has no stream for, and stay unavailable.
    fn call_dbg_helper(
        &mut self,
        name: &str,
        arguments: Vec<Value<'a>>,
    ) -> Result<Value<'a>, Failure> {
        let take = |index: usize| -> Value<'a> {
            arguments.get(index).cloned().unwrap_or(Value::Undefined)
        };
        match name {
            "__dbg_group" => Ok(dbg_group(take(0), take(1), take(2), take(3), take(4))),
            "__dbg_list" => {
                let items = array_items(&take(0))?;
                let show = take(1);
                let mut entries = Vec::new();
                let shown = items.len().min(100);
                for item in &items[..shown] {
                    let document = self.call_value(&show, vec![item.clone()])?;
                    entries.push(array(vec![Value::Str(Rc::from("")), document]));
                }
                if items.len() > shown {
                    entries.push(array(vec![
                        Value::Str(Rc::from("")),
                        Value::Str(Rc::from(format!("\u{2026} {} more", items.len() - shown))),
                    ]));
                }
                Ok(dbg_group(
                    Value::Str(Rc::from("[")),
                    Value::Str(Rc::from("]")),
                    Value::Bool(false),
                    array(entries),
                    take(2),
                ))
            }
            "__dbg_members" => {
                let open = take(0);
                let items = array_items(&take(1))?;
                let show = take(2);
                self.dbg_members(
                    open,
                    items,
                    |interpreter, item| interpreter.call_value(&show, vec![item]),
                    take(3),
                )
            }
            "__dbg_set" => {
                let open = take(0);
                let items = nmap_held_entries(&take(1))?
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                let show = take(2);
                self.dbg_members(
                    open,
                    items,
                    |interpreter, item| {
                        let document = interpreter.call_value(&show, vec![item])?;
                        Ok(array(vec![Value::Str(Rc::from("")), document]))
                    },
                    take(3),
                )
            }
            "__dbg_map" => {
                let open = take(0);
                let items = nmap_held_entries(&take(1))?
                    .into_iter()
                    .map(|(key, value)| array(vec![key, value]))
                    .collect();
                let (show_key, show_value) = (take(2), take(3));
                self.dbg_members(
                    open,
                    items,
                    |interpreter, entry| {
                        let slots = array_items(&entry)?;
                        let key = slots.first().cloned().unwrap_or(Value::Undefined);
                        let value = slots.get(1).cloned().unwrap_or(Value::Undefined);
                        let key_document = interpreter.call_value(&show_key, vec![key])?;
                        let label = format!("{} => ", dbg_flat(&key_document)?);
                        let value_document = interpreter.call_value(&show_value, vec![value])?;
                        Ok(array(vec![Value::Str(Rc::from(label)), value_document]))
                    },
                    Value::Bool(false),
                )
            }
            "__dbg_shared" => {
                let Value::Object(cell) = take(0) else {
                    return Err(Failure::internal("__dbg_shared over a non-cell"));
                };
                let address = Rc::as_ptr(&cell) as usize;
                if self.dbg_inside.contains(&address) {
                    return Ok(Value::Str(Rc::from("<cycle>")));
                }
                self.dbg_inside.push(address);
                let inner = cell.borrow().get("v").cloned().unwrap_or(Value::Undefined);
                let shown = self.call_value(&take(1), vec![inner]);
                self.dbg_inside.pop();
                Ok(dbg_group(
                    Value::Str(Rc::from("Shared(")),
                    Value::Str(Rc::from(")")),
                    Value::Bool(false),
                    array(vec![array(vec![Value::Str(Rc::from("")), shown?])]),
                    Value::Bool(false),
                ))
            }
            "__dbg_str" => {
                let text = self.to_js_string(&take(0))?;
                let mut out = String::from("\"");
                for character in text.chars() {
                    match character {
                        '\\' => out.push_str("\\\\"),
                        '"' => out.push_str("\\\""),
                        '\n' => out.push_str("\\n"),
                        '\t' => out.push_str("\\t"),
                        '\r' => out.push_str("\\r"),
                        '\0' => out.push_str("\\0"),
                        other => out.push(other),
                    }
                }
                out.push('"');
                Ok(Value::Str(Rc::from(out)))
            }
            "__dbg_float" => {
                let value = expect_number(&take(0))?;
                if value == 0.0 && value.is_sign_negative() {
                    return Ok(Value::Str(Rc::from("-0.0")));
                }
                let text = js_number_to_string(value);
                if value.is_finite() && value.fract() == 0.0 && !text.contains('e') {
                    Ok(Value::Str(Rc::from(format!("{text}.0"))))
                } else {
                    Ok(Value::Str(Rc::from(text)))
                }
            }
            "__dbg_flat" => Ok(Value::Str(Rc::from(dbg_flat(&take(0))?))),
            _ => Err(Failure::unsupported(format!("`{name}`"))),
        }
    }

    /// `__dbg_members`: a padded group of at most 100 members, then `… N more`.
    fn dbg_members(
        &mut self,
        open: Value<'a>,
        items: Vec<Value<'a>>,
        mut show: impl FnMut(&mut Self, Value<'a>) -> Result<Value<'a>, Failure>,
        fill: Value<'a>,
    ) -> Result<Value<'a>, Failure> {
        let mut entries = Vec::new();
        for item in items.iter().take(100) {
            entries.push(show(self, item.clone())?);
        }
        if items.len() > 100 {
            entries.push(array(vec![
                Value::Str(Rc::from("")),
                Value::Str(Rc::from(format!("\u{2026} {} more", items.len() - 100))),
            ]));
        }
        Ok(dbg_group(
            open,
            Value::Str(Rc::from("}")),
            Value::Bool(true),
            array(entries),
            fill,
        ))
    }

    /// Free-name host calls: the `__` runtime helpers (implemented natively,
    /// mirroring their JS sources in `helper_source`) and the dotted host
    /// globals the backend emits.
    fn call_host(&mut self, name: &str, arguments: Vec<Value<'a>>) -> Result<Value<'a>, Failure> {
        let take = |index: usize| -> Value<'a> {
            if index < arguments.len() {
                arguments[index].clone()
            } else {
                Value::Undefined
            }
        };
        if name.starts_with("__dbg_") {
            return self.call_dbg_helper(name, arguments);
        }
        match name {
            // `print` reaches here as the extern binding `[extern("console.log")]`
            // — a dotted free name, unlike the Property-shaped emission.
            "console.log" => {
                let mut line = String::new();
                for (index, value) in arguments.iter().enumerate() {
                    if index > 0 {
                        line.push(' ');
                    }
                    line.push_str(&self.inspect(value, true)?);
                }
                self.stdout.push_str(&line);
                self.stdout.push('\n');
                Ok(Value::Undefined)
            }
            // Both constructors accept an optional entries/values array — the
            // shape a serialized const result uses (`new Map([[k, v], ..])`).
            "new Set" => {
                let mut set = IndexMap::new();
                if let Value::Array(items) = take(0) {
                    for item in items.borrow().iter() {
                        set.insert(Key::of(item)?, item.clone());
                    }
                }
                Ok(Value::Set(Rc::new(RefCell::new(set))))
            }
            "new Map" => {
                let mut map = IndexMap::new();
                if let Value::Array(entries) = take(0) {
                    for entry in entries.borrow().iter() {
                        let Value::Array(pair) = entry else {
                            return Err(Failure::internal(
                                "a Map entry must be a [key, value] pair",
                            ));
                        };
                        let pair = pair.borrow();
                        let key = pair.first().cloned().unwrap_or(Value::Undefined);
                        let value = pair.get(1).cloned().unwrap_or(Value::Undefined);
                        map.insert(Key::of(&key)?, (key, value));
                    }
                }
                Ok(Value::Map(Rc::new(RefCell::new(map))))
            }
            // Writing a whole aggregate through a view (backlog B89): REPLACE the
            // pointee's contents, keeping its identity. A merge would leave any
            // trailing slot the value does not reach standing — the enum
            // reassigned to a shorter variant, or the shortened `&mut List<T>`.
            // Mirrors the emitted `__replace`, so node and the interpreter agree.
            "__replace" => match (take(0), take(1)) {
                (Value::Array(target), Value::Array(source)) => {
                    let elements: Vec<Value> = source.borrow().clone();
                    *target.borrow_mut() = elements;
                    Ok(Value::Array(target))
                }
                (Value::Object(target), Value::Object(source)) => {
                    let entries: Vec<_> = source
                        .borrow()
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    for (key, value) in entries {
                        target.borrow_mut().insert(key, value);
                    }
                    Ok(Value::Object(target))
                }
                (target, source) => Err(Failure::internal(format!(
                    "__replace of {} onto {}",
                    type_name(&source),
                    type_name(&target)
                ))),
            },
            "__clone" => Ok(deep_clone(&take(0))),
            // `[value; n]` — n independent slots. `deep_clone` per slot matches the
            // emitted helper (a primitive copies, an aggregate is cloned) for both
            // kinds, so node and the interpreter agree.
            "__repeat" => {
                let value = take(0);
                let count = expect_number(&take(1))?;
                let count = if count >= 0.0 && count.fract() == 0.0 {
                    count as usize
                } else {
                    0
                };
                let items = (0..count).map(|_| deep_clone(&value)).collect();
                Ok(Value::Array(Rc::new(RefCell::new(items))))
            }
            // HMR is a `run --watch`-only concern; the native evaluator never has
            // a shim, so the activity guard (`std::web::dev`, `hmr.md` §4) is always
            // false — keeping the guarded `dev::*` / std hooks inert here, so the
            // equivalence gate holds.
            "__hmr_active" => Ok(Value::Bool(false)),
            // A pipe run's nursery (A142 S2, `std::task::detached_nursery`),
            // mirroring the shape `helper_source`'s `__Nursery` presents where
            // std reads it: `cancel()`. The expansion environment has no tasks —
            // every `async` is refused — so the nursery owns nothing and
            // cancelling it has nothing to abort: a no-op, which is the whole of
            // what the host's would do to an empty nursery.
            "__nursery_new_detached" => {
                let env = self.root_scope();
                let cancel = Value::Closure(Rc::new(ClosureData {
                    parameters: &[],
                    body: &[],
                    env,
                    name: Some("cancel"),
                    origin: None,
                }));
                let mut nursery = IndexMap::new();
                nursery.insert(Rc::from("cancel"), cancel);
                Ok(Value::Object(Rc::new(RefCell::new(nursery))))
            }
            // M92's question of that nursery: it never holds a task here.
            "__nursery_has_spawned" => Ok(Value::Bool(false)),
            // The reactive core's two exception seams (tracker B292), mirroring
            // `helper_source`'s JS. Only a vilan `panic` is a THROW here
            // (`FailureKind::Thrown`); fuel, depth, an unsupported capability
            // and an internal bug are the expansion environment failing rather
            // than the program throwing, so they keep unwinding past both.
            "__with_finally" => {
                let outcome = self.call_value(&take(0), Vec::new());
                let after = self.call_value(&take(1), Vec::new());
                match outcome {
                    Err(failure) => Err(failure),
                    Ok(_value) => after.map(|_after| Value::Undefined),
                }
            }
            "__guarded" => match self.call_value(&take(0), Vec::new()) {
                Ok(_value) => Ok(option_none()),
                Err(failure) if failure.kind == FailureKind::Thrown => {
                    Ok(option_some(Value::Str(Rc::from(failure.message.as_str()))))
                }
                Err(failure) => Err(failure),
            },
            // The async twin has no native form: the expansion environment has
            // no suspension at all, so a body that reaches it is already
            // outside what a macro may evaluate. Named here so the answer is
            // this sentence rather than "unknown host call".
            "__with_finally_async" => Err(Failure::unsupported("`with_finally_async`")),
            // `__guarded_async` (B374) has no native form either, and for the
            // same reason: it guards a body that SUSPENDS, and the expansion
            // environment has no suspension at all.
            "__guarded_async" => Err(Failure::unsupported("`guarded_async`")),
            // A host `fetch` Response cannot exist in the expansion
            // environment — there is no `fetch` here to have made one.
            "__response_header" => Err(Failure::unsupported("`response_header`")),
            // proposal/lazy.md §5's memo cell and its forcing helper, mirroring
            // `helper_source`'s JS exactly — the equivalence gate the paper
            // names ("the helper needs its interpreter arm in the same commit").
            // The cell is the one object shape emitted code already uses, with
            // the paper's `{ state, value, thunk }` plus the `name` the cycle
            // and poison messages say.
            "__lazy" => {
                let mut cell = IndexMap::new();
                cell.insert(Rc::from("name"), take(0));
                cell.insert(Rc::from("state"), Value::Number(0.0));
                cell.insert(Rc::from("value"), Value::Undefined);
                cell.insert(Rc::from("thunk"), take(1));
                Ok(Value::Object(Rc::new(RefCell::new(cell))))
            }
            // 0 pending, 1 running, 2 done, 3 poisoned — `running` is the cycle
            // trap. Only a vilan `panic` POISONS (`FailureKind::Thrown`), for
            // `__with_finally`'s reason: fuel, depth, an unsupported capability
            // and an internal bug are the expansion environment failing rather
            // than the program throwing, and a cell must not remember those as
            // the program's own failure.
            "__force" => {
                let cell_value = take(0);
                let Value::Object(cell) = &cell_value else {
                    return Err(Failure::internal("__force on a non-cell".to_string()));
                };
                let slot = |key: &str| cell.borrow().get(key).cloned().unwrap_or(Value::Undefined);
                let state = match slot("state") {
                    Value::Number(state) => state,
                    _ => 0.0,
                };
                let name = match slot("name") {
                    Value::Str(name) => name.to_string(),
                    _ => String::new(),
                };
                if state == 2.0 {
                    return Ok(slot("value"));
                }
                if state == 1.0 {
                    return Err(Failure::new(
                        FailureKind::Thrown,
                        format!("lazy initialization cycle: `{name}`"),
                    ));
                }
                if state == 3.0 {
                    let poison = match slot("value") {
                        Value::Str(message) => message.to_string(),
                        _ => String::new(),
                    };
                    return Err(Failure::new(
                        FailureKind::Thrown,
                        format!("lazy `{name}` is poisoned: its initializer panicked: {poison}"),
                    ));
                }
                cell.borrow_mut()
                    .insert(Rc::from("state"), Value::Number(1.0));
                let thunk = slot("thunk");
                match self.call_value(&thunk, Vec::new()) {
                    Ok(value) => {
                        let mut slots = cell.borrow_mut();
                        slots.insert(Rc::from("value"), value.clone());
                        slots.insert(Rc::from("state"), Value::Number(2.0));
                        slots.insert(Rc::from("thunk"), Value::Null);
                        Ok(value)
                    }
                    Err(failure) if failure.kind == FailureKind::Thrown => {
                        let mut slots = cell.borrow_mut();
                        slots.insert(
                            Rc::from("value"),
                            Value::Str(Rc::from(failure.message.as_str())),
                        );
                        slots.insert(Rc::from("state"), Value::Number(3.0));
                        drop(slots);
                        Err(failure)
                    }
                    Err(failure) => Err(failure),
                }
            }
            "__shared_new" => {
                let mut cell = IndexMap::new();
                cell.insert(Rc::from("v"), take(0));
                Ok(Value::Object(Rc::new(RefCell::new(cell))))
            }
            // `Shared.identity()` — the JS half is `cell.__id ??= next++`, and
            // this is the same sentence over an `Object` cell (M66): the stamp
            // is a property beside `v`, minted on the first ask and read by
            // every later one, so two handles to one cell answer one number.
            // The counter is per-EXPANSION rather than per-process: a macro
            // world is torn down between expansions, and an identity that
            // outlived one would make the same program answer differently
            // depending on what ran before it.
            "__shared_identity" => {
                let cell = match take(0) {
                    Value::Object(cell) => cell,
                    other => {
                        return Err(Failure::unsupported(format!(
                            "`Shared::identity` over {}",
                            type_name(&other)
                        )));
                    }
                };
                let existing = cell.borrow().get("__id").cloned();
                match existing {
                    Some(value) => Ok(value),
                    None => {
                        let minted = self.next_shared_identity;
                        self.next_shared_identity += 1.0;
                        cell.borrow_mut()
                            .insert(Rc::from("__id"), Value::Number(minted));
                        Ok(Value::Number(minted))
                    }
                }
            }
            "__list_get" => {
                let list = expect_array(&take(0))?;
                let index = expect_number(&take(1))?;
                let list = list.borrow();
                if index >= 0.0 && (index as usize) < list.len() && index.fract() == 0.0 {
                    Ok(option_some(deep_clone(&list[index as usize])))
                } else {
                    Ok(option_none())
                }
            }
            "__list_pop" => {
                let list = expect_array(&take(0))?;
                let mut list = list.borrow_mut();
                match list.pop() {
                    Some(value) => Ok(option_some(value)),
                    None => Ok(option_none()),
                }
            }
            // `List.to_array<const N>()` (A172) — `Some` of a DEEP copy at the
            // length, `None` otherwise: the JS helper's `list.length === length
            // ? [ 0, list.map(__clone) ] : [ 1 ]` (B691: the shallow copy shared
            // every aggregate element with the list).
            "__list_to_array" => {
                let list = expect_array(&take(0))?;
                let length = expect_number(&take(1))?;
                let list = list.borrow();
                if list.len() as f64 == length {
                    Ok(option_some(Value::Array(Rc::new(RefCell::new(
                        list.iter().map(deep_clone).collect(),
                    )))))
                } else {
                    Ok(option_none())
                }
            }
            // `List.sort_by(cmp)` — the JS side is `list.slice().sort(compare)`,
            // whose stability ECMA-262 guarantees. `Vec::sort_by` cannot host the
            // comparator (it is `&mut self` and fallible), so this is an explicit
            // bottom-up merge sort, which is stable by construction: on a tie the
            // LEFT run's element goes first.
            "__list_sort_by" => {
                let list = expect_array(&take(0))?;
                let comparator = take(1);
                let mut values: Vec<Value<'a>> = list.borrow().clone();
                let mut width = 1;
                while width < values.len() {
                    let mut merged: Vec<Value<'a>> = Vec::with_capacity(values.len());
                    let mut start = 0;
                    while start < values.len() {
                        let middle = (start + width).min(values.len());
                        let end = (start + 2 * width).min(values.len());
                        let (mut left, mut right) = (start, middle);
                        while left < middle && right < end {
                            let ordering = expect_number(&self.call_value(
                                &comparator,
                                vec![values[left].clone(), values[right].clone()],
                            )?)?;
                            if ordering <= 0.0 {
                                merged.push(values[left].clone());
                                left += 1;
                            } else {
                                merged.push(values[right].clone());
                                right += 1;
                            }
                        }
                        merged.extend(values[left..middle].iter().cloned());
                        merged.extend(values[right..end].iter().cloned());
                        start = end;
                    }
                    values = merged;
                    width *= 2;
                }
                Ok(Value::Array(Rc::new(RefCell::new(values))))
            }
            // `Option.take` / `Option.replace` (destruction.md §6): snapshot the
            // slot (a structural copy — the payload MOVES out), then rewrite it in
            // place to `None` / `Some(value)`. Mirrors `__option_take` /
            // `__option_replace` in `helper_source`.
            "__option_take" => {
                let slot = expect_array(&take(0))?;
                let old: Vec<Value<'a>> = slot.borrow().clone();
                {
                    let mut cell = slot.borrow_mut();
                    cell.truncate(1);
                    cell[0] = Value::Number(1.0);
                }
                Ok(Value::Array(Rc::new(RefCell::new(old))))
            }
            "__option_replace" => {
                let slot = expect_array(&take(0))?;
                let value = take(1);
                let old: Vec<Value<'a>> = slot.borrow().clone();
                {
                    let mut cell = slot.borrow_mut();
                    cell.clear();
                    cell.push(Value::Number(0.0));
                    cell.push(value);
                }
                Ok(Value::Array(Rc::new(RefCell::new(old))))
            }
            // `asset::emit` / `asset::emit_keyed` — the const-only
            // compile-time effect: live only under `eval_const`
            // (const-eval.md §3); anywhere else (macro expansion, the
            // equivalence runner) it is a capability miss.
            //
            // ONE ARM ON PURPOSE (build-hooks.md §5.3). `emit(kind, line)` IS
            // `emit_keyed(kind, line, line)`, and this is where that identity
            // is spelled: one fence call, one push, one place a key can be
            // recorded — so an existing kind's bytes cannot move, because
            // there is no second path for them to move along. A second arm
            // would be a second implementation of the same rule, and the two
            // would drift the way G7's write side and prune side drifted.
            "__emit_asset" | "__emit_asset_keyed" => {
                let spelling = if name == "__emit_asset_keyed" {
                    EmitSpelling::Keyed
                } else {
                    EmitSpelling::Unkeyed
                };
                if !self.allow_assets {
                    return Err(Failure::unsupported(format!(
                        "`{}` outside a `const` expression",
                        spelling.name()
                    )));
                }
                let kind = expect_str(&take(0))?;
                // The key is data the CONTRIBUTOR computed and the flush never
                // re-derives; the un-keyed spelling contributes the line as its
                // own key. No rule of its own beyond `emit`'s rules for a line
                // — which are none — precisely because of that identity: a key
                // validated more strictly than a line would start refusing
                // `emit(kind, line)` calls that have always been legal.
                let (key, line) = match spelling {
                    EmitSpelling::Keyed => (expect_str(&take(1))?, expect_str(&take(2))?),
                    EmitSpelling::Unkeyed => {
                        let line = expect_str(&take(1))?;
                        (line.clone(), line)
                    }
                };
                // The kind becomes a filename (E94) — fenced before it is kept.
                check_emit_kind(&kind, spelling)?;
                self.assets.push(crate::const_eval::EmittedAsset {
                    kind: kind.to_string(),
                    key: key.to_string(),
                    line: line.to_string(),
                });
                Ok(Value::Undefined)
            }
            // `asset::schedule_at_end` (G23) — the END-OF-EVALUATION HOOK.
            // Const-only for the reason `emit` is: a runtime path reaching it
            // would compile clean and carry a live `__schedule_at_end` call
            // with no runtime binding.
            //
            // The argument must be a NAMED function, and the name is the
            // identity: a repeat request for the same function is a no-op
            // (the item's set), and the pass RE-ENTERS the function at the end
            // of evaluation from a site of its own — which an anonymous
            // closure could not survive, because its environment belongs to
            // the run that made it and is torn down with that run
            // (`clear_scopes`). Refusing it here is what keeps the hook's
            // contract ("it runs, once, at the end") true rather than
            // sometimes true.
            "__schedule_at_end" => {
                if !self.allow_assets {
                    return Err(Failure::unsupported(
                        "`asset::schedule_at_end` outside a `const` expression",
                    ));
                }
                let Value::Closure(closure) = take(0) else {
                    return Err(Failure::internal(
                        "`asset::schedule_at_end` took a non-function",
                    ));
                };
                let Some(name) = closure.name else {
                    return Err(Failure::unsupported(
                        "`asset::schedule_at_end` on an anonymous closure (it takes a named \
                         function: the name is the identity that makes a repeat request a \
                         no-op, and a closure's captured scope does not outlive the \
                         evaluation that made it)",
                    ));
                };
                if !self.scheduled.iter().any(|already| &**already == name) {
                    self.scheduled.push(Rc::from(name));
                }
                Ok(Value::Undefined)
            }
            // `asset::stage` / `asset::staged` (B308) — the channel's REGISTRY,
            // and the reason G23's hook is worth having: a contribution held
            // under a liveness TOKEN, and the surviving set read back by the
            // finaliser that emits it. Const-only for `emit`'s reason, and
            // host-held for a reason of its own — a const pass gives every
            // site its own scopes, so no vilan global can span one.
            "__stage_asset" => {
                if !self.allow_assets {
                    return Err(Failure::unsupported(
                        "`asset::stage` outside a `const` expression",
                    ));
                }
                let kind = expect_str(&take(0))?;
                let token = expect_str(&take(1))?;
                let line = expect_str(&take(2))?;
                let Some(reader) = self.reader else {
                    return Err(Failure::unsupported(
                        "the build's staging registry (`asset::stage`)",
                    ));
                };
                reader.stage(&kind, &token, &line);
                Ok(Value::Undefined)
            }
            "__staged_assets" => {
                if !self.allow_assets {
                    return Err(Failure::unsupported(
                        "`asset::staged` outside a `const` expression",
                    ));
                }
                let kind = expect_str(&take(0))?;
                let Some(reader) = self.reader else {
                    return Err(Failure::unsupported(
                        "the build's staging registry (`asset::staged`)",
                    ));
                };
                match reader.staged(&kind) {
                    Ok(lines) => {
                        // Charged like a read: the lines enter the program, so
                        // the budget bounds how much a finaliser carries
                        // exactly as it bounds how much a `read` does.
                        let total: usize = lines.iter().map(String::len).sum();
                        self.charge_amount(total as u64)?;
                        Ok(Value::Array(Rc::new(RefCell::new(
                            lines
                                .into_iter()
                                .map(|line| Value::Str(line.into()))
                                .collect(),
                        ))))
                    }
                    Err(why) => Err(Failure::new(FailureKind::Thrown, why)),
                }
            }
            // `asset::read` — the channel's input direction (docs-port.md
            // §3.3): live only under `eval_const`, like `emit`; resolution,
            // the read itself, and the build-input recording all live behind
            // the caller's `AssetReader`. A context with the channel open but
            // no filesystem (the wasm playground outside its overlay) has no
            // reader and refuses cleanly. The bytes read are charged as fuel,
            // so the budget bounds input size exactly as it bounds work.
            "__read_asset" => {
                if !self.allow_assets {
                    return Err(Failure::unsupported(
                        "`asset::read` outside a `const` expression",
                    ));
                }
                let path = expect_str(&take(0))?;
                let Some(reader) = self.reader else {
                    return Err(Failure::unsupported("the project's files (`asset::read`)"));
                };
                match reader.read(&path) {
                    Ok(text) => {
                        self.charge_amount(text.len() as u64)?;
                        Ok(Value::Str(text.into()))
                    }
                    Err(message) => Err(Failure::new(FailureKind::Thrown, message)),
                }
            }
            // `asset::bundle` — the channel's OUTPUT direction for whole
            // FILES (kolt.local 029), as against `emit`'s output direction for
            // lines. Const-only exactly like its two siblings, and behind the
            // same `AssetReader`: registering the file, hashing it as a build
            // input, and minting its url all live in the caller. No fuel is
            // charged for the file's SIZE — unlike `read`, whose bytes become a
            // `str` the const program then computes over, these bytes never
            // enter the program at all, so a size charge would bound how large
            // an asset may be rather than how much work a build does. The
            // charge below charges a flat per-call cost for the I/O instead:
            // ~3,900 distinct files fit the explicit budget, which bounds a
            // const function looping over paths without capping any one file.
            //
            // ONE ARM for both spellings, for the reason the emit pair shares
            // one: for any path free of `.` segments, `bundle(path)` IS
            // `bundle_as(path, "/" + path)` — `bundle` skips a `./` in the
            // source spelling when minting the name, where the target grammar
            // refuses one — and this is where the shared rule is spelled: one
            // fence call, one registration, one place a target can be decided.
            // A second arm would be a second implementation of the same rule.
            "__bundle_asset" | "__bundle_asset_as" => {
                let spelling = if name == "__bundle_asset_as" {
                    "asset::bundle_as"
                } else {
                    "asset::bundle"
                };
                if !self.allow_assets {
                    return Err(Failure::unsupported(format!(
                        "`{spelling}` outside a `const` expression"
                    )));
                }
                let path = expect_str(&take(0))?;
                let target = match spelling {
                    "asset::bundle_as" => Some(expect_str(&take(1))?),
                    _ => None,
                };
                let Some(reader) = self.reader else {
                    return Err(Failure::unsupported(format!(
                        "the project's files (`{spelling}`)"
                    )));
                };
                self.charge_amount(BUNDLE_FUEL)?;
                match reader.bundle(&path, target.as_deref()) {
                    Ok(url) => Ok(Value::Str(url.into())),
                    Err(message) => Err(Failure::new(FailureKind::Thrown, message)),
                }
            }
            // `asset::read_dir` / `read_dir_all` — the channel's DIRECTORY
            // listing (kolt.local 035, const-eval.md §3.1). `read`'s sibling
            // one level up: const-only exactly like it, behind the same
            // `AssetReader`, with resolution, the walk, the sort and the
            // build-input record all in the caller. One arm for the same
            // reason the bundle pair shares one — the two spellings differ
            // only in how deep the walk goes.
            //
            // Fuel is charged per ENTRY, the directory itself counting as one
            // so an empty listing is not free, and after the walk (as `read`
            // charges after its read).
            "__read_asset_dir" | "__read_asset_dir_all" => {
                let recursive = name == "__read_asset_dir_all";
                let spelling = if recursive {
                    "asset::read_dir_all"
                } else {
                    "asset::read_dir"
                };
                if !self.allow_assets {
                    return Err(Failure::unsupported(format!(
                        "`{spelling}` outside a `const` expression"
                    )));
                }
                let path = expect_str(&take(0))?;
                let Some(reader) = self.reader else {
                    return Err(Failure::unsupported(format!(
                        "the project's files (`{spelling}`)"
                    )));
                };
                match reader.read_dir(&path, recursive) {
                    Ok(entries) => {
                        self.charge_amount(DIR_ENTRY_FUEL * (entries.len() as u64 + 1))?;
                        let values = entries
                            .into_iter()
                            .map(|entry| Value::Str(entry.into()))
                            .collect();
                        Ok(Value::Array(Rc::new(RefCell::new(values))))
                    }
                    Err(message) => Err(Failure::new(FailureKind::Thrown, message)),
                }
            }
            // `asset::digest` — the file's sha-256 as lowercase hex
            // (kolt.local 035, const-eval.md §3.1), which is what makes a
            // content-hashed url mintable in the language that ships the file.
            // Const-only and reader-backed like its siblings; the bytes are
            // charged at an eighth of `read`'s rate, because they never enter
            // the program and the result is 64 characters whatever the file
            // weighs.
            "__digest_asset" => {
                if !self.allow_assets {
                    return Err(Failure::unsupported(
                        "`asset::digest` outside a `const` expression",
                    ));
                }
                let path = expect_str(&take(0))?;
                let Some(reader) = self.reader else {
                    return Err(Failure::unsupported(
                        "the project's files (`asset::digest`)",
                    ));
                };
                match reader.digest(&path) {
                    Ok((hex, bytes)) => {
                        self.charge_amount(bytes.div_ceil(DIGEST_BYTES_PER_FUEL))?;
                        Ok(Value::Str(hex.into()))
                    }
                    Err(message) => Err(Failure::new(FailureKind::Thrown, message)),
                }
            }
            // `__panic(message, location)` (debugging.md S0) builds the value a
            // `throw` raises. At compile time the location is the build's
            // business, not the message's: a const failure reads "const
            // evaluation failed in `f`: <message>", anchored by its own span,
            // so the thrown value is the message alone.
            "__panic" => Ok(take(0)),
            // The checked subscripts, matching the emitted `__at*` helpers: an
            // out-of-bounds index is a panic (`Thrown`), so a macro-time
            // violation fails the expansion with the same message a runtime
            // one prints.
            "__at" => {
                let list = expect_array(&take(0))?;
                let index = expect_number(&take(1))?;
                let list = list.borrow();
                if index >= 0.0 && (index as usize) < list.len() && index.fract() == 0.0 {
                    Ok(list[index as usize].clone())
                } else {
                    Err(index_out_of_bounds(list.len(), index))
                }
            }
            // `List.remove(i)`/`List.insert(i, v)` over the native `.splice`,
            // with the SAME guard the emitted helpers carry: `splice` reads a
            // negative index from the end and clamps one past it, so const eval
            // has to refuse the same indices the runtime refuses or a macro
            // could compute an answer the program cannot.
            "__remove_at" => {
                let list = expect_array(&take(0))?;
                let index = expect_number(&take(1))?;
                let mut list = list.borrow_mut();
                if index >= 0.0 && (index as usize) < list.len() && index.fract() == 0.0 {
                    Ok(list.remove(index as usize))
                } else {
                    Err(index_out_of_bounds(list.len(), index))
                }
            }
            "__insert_at" => {
                let list = expect_array(&take(0))?;
                let index = expect_number(&take(1))?;
                let value = take(2);
                let mut list = list.borrow_mut();
                if index >= 0.0 && (index as usize) <= list.len() && index.fract() == 0.0 {
                    list.insert(index as usize, value);
                    Ok(Value::Undefined)
                } else {
                    Err(index_out_of_bounds(list.len(), index))
                }
            }
            "__at_put" => {
                let list = expect_array(&take(0))?;
                let index = expect_number(&take(1))?;
                let value = take(2);
                let mut list = list.borrow_mut();
                if index >= 0.0 && (index as usize) < list.len() && index.fract() == 0.0 {
                    list[index as usize] = value.clone();
                    Ok(value)
                } else {
                    Err(index_out_of_bounds(list.len(), index))
                }
            }
            // B711: a key's place, matching the emitted helpers: the key's
            // parts are `key[0][0]`, each `[owner, index, name]`.
            // B711 S2b: the door's entry-resolved forms; the step is a cache
            // of what the key says, so the walk reads the key itself.
            "__key_step" => {
                let positions = key_positions(&take(0))?;
                Ok(Value::Number(match positions.as_slice() {
                    [only] => *only as f64,
                    _ => -1.0,
                }))
            }
            "__key_at" | "__key_at_step" => {
                let mut value = take(0);
                for index in key_positions(&take(1))? {
                    value = array_slot(&value, index)?;
                }
                Ok(value)
            }
            "__key_put" | "__key_view" | "__key_view_at" => {
                let mut value = take(0);
                let positions = key_positions(&take(1))?;
                let Some((last, parents)) = positions.split_last() else {
                    return Err(Failure::internal("a key with no steps".to_string()));
                };
                for index in parents {
                    value = array_slot(&value, *index)?;
                }
                let holder = expect_array(&value)?;
                if name == "__key_view" || name == "__key_view_at" {
                    return Ok(Value::Array(Rc::new(RefCell::new(vec![
                        Value::Array(holder),
                        Value::Number(*last as f64),
                    ]))));
                }
                let field = take(2);
                let mut slots = holder.borrow_mut();
                match slots.get_mut(*last) {
                    Some(slot) => *slot = field.clone(),
                    None => return Err(Failure::internal("a key past its struct".to_string())),
                }
                Ok(field)
            }
            // B711 S3a: a `MaybeKey`'s place, matching the emitted helpers:
            // each part is `[owner, index, name, kind]`, `kind` `[0]` for a
            // field and `[1, position, width]` for a variant's payload slot,
            // whose enum array is `[tag, ..payload]`.
            "__mkey_get" | "__mkey_lend" | "__mkey_put" => {
                let place = maybe_key_place(&take(0), &take(1))?;
                let Some((holder, slot)) = place else {
                    return Ok(match name {
                        "__mkey_get" => {
                            Value::Array(Rc::new(RefCell::new(vec![Value::Number(1.0)])))
                        }
                        _ => Value::Bool(false),
                    });
                };
                match name {
                    "__mkey_get" => {
                        let field = array_slot(&Value::Array(holder), slot)?;
                        let copy = expect_number(&take(2))? != 0.0;
                        let field = if copy { deep_clone(&field) } else { field };
                        Ok(Value::Array(Rc::new(RefCell::new(vec![
                            Value::Number(0.0),
                            field,
                        ]))))
                    }
                    "__mkey_put" => {
                        let field = take(2);
                        match holder.borrow_mut().get_mut(slot) {
                            Some(place) => *place = field,
                            None => {
                                return Err(Failure::internal("a key past its value".to_string()));
                            }
                        }
                        Ok(Value::Bool(true))
                    }
                    _ => {
                        let body = take(2);
                        let scalar = expect_number(&take(3))? != 0.0;
                        let lent = if scalar {
                            Value::Array(Rc::new(RefCell::new(vec![
                                Value::Array(holder),
                                Value::Number(slot as f64),
                            ])))
                        } else {
                            array_slot(&Value::Array(holder), slot)?
                        };
                        self.call_value(&body, vec![lent])?;
                        Ok(Value::Bool(true))
                    }
                }
            }
            "__at_view" => {
                let list = expect_array(&take(0))?;
                let index = expect_number(&take(1))?;
                let length = list.borrow().len();
                if index >= 0.0 && (index as usize) < length && index.fract() == 0.0 {
                    Ok(Value::Array(Rc::new(RefCell::new(vec![
                        Value::Array(list),
                        Value::Number(index),
                    ]))))
                } else {
                    Err(index_out_of_bounds(length, index))
                }
            }
            // B577: the option a call handing back a shared scalar view is
            // consumed as, matching the emitted helper: the `variant`'s
            // payload pair `[base, key]` is replaced by `base[key]`, in a new
            // array; any other variant passes through.
            "__payload_view_read" => {
                let value = take(0);
                let variant = take(1);
                let pair = match &value {
                    Value::Array(items) => {
                        let items = items.borrow();
                        match (items.first(), items.get(1)) {
                            (Some(tag), Some(pair)) if strict_equals(tag, &variant) => {
                                Some(pair.clone())
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                let Some(pair) = pair else {
                    return Ok(value);
                };
                let base = self.read_index(&pair, &Value::Number(0.0))?;
                let key = self.read_index(&pair, &Value::Number(1.0))?;
                let read = self.read_index(&base, &key)?;
                Ok(Value::Array(Rc::new(RefCell::new(vec![variant, read]))))
            }
            // The checked slice, matching the emitted `__substring` helper: a
            // range outside `0 <= start <= end <= len` is a panic (`Thrown`),
            // so a const-time violation fails the build with the same message a
            // runtime one prints.
            // B695: an empty pattern cuts between CHARACTERS, as the emitted
            // `__str_split` / `__str_replace` helpers do.
            "__str_split" => {
                let text = expect_str(&take(0))?;
                let separator = expect_str(&take(1))?;
                let parts: Vec<Value> = if separator.is_empty() {
                    text.chars()
                        .map(|character| Value::Str(Rc::from(character.to_string().as_str())))
                        .collect()
                } else {
                    text.split(&*separator)
                        .map(|part| Value::Str(Rc::from(part)))
                        .collect()
                };
                Ok(Value::Array(Rc::new(RefCell::new(parts))))
            }
            "__str_replace" => {
                let text = expect_str(&take(0))?;
                let from = expect_str(&take(1))?;
                let to = expect_str(&take(2))?;
                Ok(Value::Str(Rc::from(text.replace(&*from, &to).as_str())))
            }
            "__substring" => {
                let text = expect_str(&take(0))?;
                let start = expect_number(&take(1))?;
                let end = expect_number(&take(2))?;
                let out = substring_checked(&text, start, end)?;
                Ok(Value::Str(Rc::from(out.as_str())))
            }
            "__map_get" => {
                let map = expect_map(&take(0))?;
                let key = Key::of(&take(1))?;
                let map = map.borrow();
                match map.get(&key) {
                    Some((_, value)) => Ok(option_some(deep_clone(value))),
                    None => Ok(option_none()),
                }
            }
            // M191 (hash-map-lend.md §10): `NativeMap<K, V>` is the pair `[ map,
            // pending ]`, the `Map` from each hash to the entry `[ key, slot ]`,
            // the slot the `Option` array itself (`Value`'s aggregates are
            // `Rc`-shared, so handing it out IS the in-place view). Mirrors the
            // `__nmap_*` helpers in `helper_source`, settle rule and all.
            "__nmap_insert" => {
                let (pair, map) = nmap_parts(&take(0))?;
                nmap_settle(&pair, &map)?;
                let hash = take(1);
                let key = Key::of(&hash)?;
                let (key_value, value) = (take(2), take(3));
                let existing = map.borrow().get(&key).map(|(_, entry)| entry.clone());
                match existing {
                    Some(entry) => {
                        let entry = expect_array(&entry)?;
                        let mut entry = entry.borrow_mut();
                        entry.clear();
                        entry.push(key_value);
                        entry.push(option_some(value));
                    }
                    None => {
                        let entry = array(vec![key_value, option_some(value)]);
                        map.borrow_mut().insert(key, (hash, entry));
                    }
                }
                Ok(Value::Undefined)
            }
            "__nmap_get" | "__nmap_key" => {
                let (_, map) = nmap_parts(&take(0))?;
                let key = Key::of(&take(1))?;
                let held = map
                    .borrow()
                    .get(&key)
                    .and_then(|(_, entry)| nmap_held(entry));
                Ok(match held {
                    Some((key_value, value)) => option_some(deep_clone(if name == "__nmap_get" {
                        &value
                    } else {
                        &key_value
                    })),
                    None => option_none(),
                })
            }
            "__nmap_lend" => {
                let (_, map) = nmap_parts(&take(0))?;
                let key = Key::of(&take(1))?;
                let read = take(2);
                let slot = match map.borrow().get(&key) {
                    Some((_, entry)) => nmap_slot_of(entry)?,
                    None => option_none(),
                };
                self.call_value(&read, vec![slot])
            }
            "__nmap_slot" => {
                let (pair, map) = nmap_parts(&take(0))?;
                nmap_settle(&pair, &map)?;
                let hash = take(1);
                let key = Key::of(&hash)?;
                let key_value = take(2);
                let existing = map.borrow().get(&key).map(|(_, entry)| entry.clone());
                let entry = match existing {
                    Some(entry) => entry,
                    None => {
                        let entry = array(vec![key_value, option_none()]);
                        map.borrow_mut().insert(key, (hash.clone(), entry.clone()));
                        entry
                    }
                };
                if let Some(pending) = pair.borrow_mut().get_mut(1) {
                    *pending = hash;
                }
                nmap_slot_of(&entry)
            }
            "__nmap_has" => {
                let (_, map) = nmap_parts(&take(0))?;
                let key = Key::of(&take(1))?;
                let held = map
                    .borrow()
                    .get(&key)
                    .is_some_and(|(_, entry)| nmap_held(entry).is_some());
                Ok(Value::Bool(held))
            }
            "__nmap_remove" => {
                let (pair, map) = nmap_parts(&take(0))?;
                nmap_settle(&pair, &map)?;
                let key = Key::of(&take(1))?;
                map.borrow_mut().shift_remove(&key);
                Ok(Value::Undefined)
            }
            "__nmap_len" => {
                let (_, map) = nmap_parts(&take(0))?;
                let held = map
                    .borrow()
                    .values()
                    .filter(|(_, entry)| nmap_held(entry).is_some())
                    .count();
                Ok(Value::Number(held as f64))
            }
            "__nmap_hashes" | "__nmap_keys" | "__nmap_values" => {
                let (_, map) = nmap_parts(&take(0))?;
                let walked = map
                    .borrow()
                    .values()
                    .filter_map(|(hash, entry)| {
                        nmap_held(entry).map(|(key_value, value)| match name {
                            "__nmap_hashes" => hash.clone(),
                            "__nmap_keys" => deep_clone(&key_value),
                            _ => deep_clone(&value),
                        })
                    })
                    .collect();
                Ok(Value::Array(Rc::new(RefCell::new(walked))))
            }
            "__map_keys" => {
                let map = expect_map(&take(0))?;
                let keys = map
                    .borrow()
                    .values()
                    .map(|(key, _)| deep_clone(key))
                    .collect();
                Ok(Value::Array(Rc::new(RefCell::new(keys))))
            }
            "__map_values" => {
                let map = expect_map(&take(0))?;
                let values = map
                    .borrow()
                    .values()
                    .map(|(_, value)| deep_clone(value))
                    .collect();
                Ok(Value::Array(Rc::new(RefCell::new(values))))
            }
            // The `Set` struct is `[table]`; iterate the table's held KEYS — the
            // stored originals, by reference (matching the emitted helper).
            "__set_iter" => {
                let set = take(0);
                let Value::Array(elements) = &set else {
                    return Err(Failure::internal("__set_iter on a non-Set".to_string()));
                };
                let table = elements
                    .borrow()
                    .first()
                    .cloned()
                    .unwrap_or(Value::Undefined);
                let members = nmap_held_entries(&table)?
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                Ok(Value::Array(Rc::new(RefCell::new(members))))
            }
            // The externally-tagged enum discriminator (mirrors the
            // `__json_tag` codegen helper). A116: everything that is neither a
            // string nor a non-empty object answers `""` — a tag no variant can
            // be spelled with — so the derived decoder's `_` arm reports
            // "unknown variant" rather than this evaluator reporting an
            // internal error over a document the caller did not choose. The
            // codegen twin threw a `TypeError` out of `Object.keys(null)` for
            // the same inputs.
            "__json_tag" => match take(0) {
                Value::Str(text) => Ok(Value::Str(text)),
                Value::Object(object) => Ok(Value::Str(match object.borrow().keys().next() {
                    Some(key) => key.clone(),
                    None => Rc::from(""),
                })),
                _ => Ok(Value::Str(Rc::from(""))),
            },
            // The normalized JSON kind: `typeof`, with arrays and null named
            // (mirrors the `__json_kind` codegen helper). Basis for the decode
            // type checks (`JsonValue.kind()`).
            "__json_kind" => {
                let kind = match take(0) {
                    Value::Null => "null",
                    Value::Array(_) => "array",
                    Value::Number(_) | Value::BigInt(_) => "number",
                    Value::Str(_) => "string",
                    Value::Bool(_) => "boolean",
                    Value::Object(_) => "object",
                    Value::Undefined => "undefined",
                    _ => "object",
                };
                Ok(Value::Str(Rc::from(kind)))
            }
            // The backed-enum trap arm (backed-enums.md §9), worded exactly as
            // the emitted `__enum_trap` helper throws it. `Thrown`, not
            // `Internal`: a macro-time value outside the set is the macro's own
            // bug, like a `panic` in its body.
            "__enum_trap" => {
                let name = expect_str(&take(0))?;
                let mut value = String::new();
                json_stringify(&take(1), &mut value)?;
                Err(Failure::new(
                    FailureKind::Thrown,
                    format!("{name}: {value} is not one of its values"),
                ))
            }
            // The canonical key: a primitive keys as itself; an aggregate (array
            // or object) canonicalizes to its JSON string (mirrors `__hash`).
            "__hash" => {
                let value = take(0);
                match value {
                    Value::Array(_) | Value::Object(_) => {
                        let mut out = String::new();
                        json_stringify(&value, &mut out)?;
                        Ok(Value::Str(Rc::from(out.as_str())))
                    }
                    other => Ok(other),
                }
            }
            "__parse_i32" => {
                let text = expect_str(&take(0))?;
                let trimmed = text.trim();
                let integer_shaped = {
                    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                };
                let value = js_string_to_number(trimmed);
                if integer_shaped && (-2147483648.0..=2147483647.0).contains(&value) {
                    Ok(option_some(Value::Number(value)))
                } else {
                    Ok(option_none())
                }
            }
            "__parse_f64" => {
                let text = expect_str(&take(0))?;
                let trimmed = text.trim();
                let value = js_string_to_number(trimmed);
                if trimmed.is_empty() || value.is_nan() {
                    Ok(option_none())
                } else {
                    Ok(option_some(Value::Number(value)))
                }
            }
            "__try_parse_json" => {
                let text = expect_str(&take(0))?;
                match json_parse(&text) {
                    Ok(value) => Ok(option_some(value)),
                    Err(_) => Ok(option_none()),
                }
            }
            "JSON.stringify" => {
                let mut out = String::new();
                match json_stringify(&take(0), &mut out)? {
                    true => Ok(Value::Str(Rc::from(out.as_str()))),
                    false => Ok(Value::Undefined),
                }
            }
            "JSON.parse" => {
                let text = expect_str(&take(0))?;
                json_parse(&text).map_err(|message| Failure::new(FailureKind::Thrown, message))
            }
            "String" => Ok(Value::Str(Rc::from(self.to_js_string(&take(0))?.as_str()))),
            "Boolean" => Ok(Value::Bool(truthy(&take(0)))),
            // `Number(x)` is ToNumber everywhere but a BigInt, which the
            // constructor converts (to the nearest double) where ToNumber
            // throws — the path `BigInt::as_f64` and every `as_*` out of a
            // `BigInt` take in the emitted JS.
            "Number" => match take(0) {
                Value::BigInt(number) => Ok(Value::Number(number as f64)),
                other => to_number(&other).map(Value::Number),
            },
            "Number.isNaN" => Ok(Value::Bool(
                matches!(take(0), Value::Number(n) if n.is_nan()),
            )),
            "Number.isFinite" => Ok(Value::Bool(
                matches!(take(0), Value::Number(n) if n.is_finite()),
            )),
            "Math.abs" => Ok(Value::Number(expect_number(&take(0))?.abs())),
            "Math.sin" => Ok(Value::Number(expect_number(&take(0))?.sin())),
            "Math.cos" => Ok(Value::Number(expect_number(&take(0))?.cos())),
            "Math.tan" => Ok(Value::Number(expect_number(&take(0))?.tan())),
            "Math.asin" => Ok(Value::Number(expect_number(&take(0))?.asin())),
            "Math.acos" => Ok(Value::Number(expect_number(&take(0))?.acos())),
            "Math.atan" => Ok(Value::Number(expect_number(&take(0))?.atan())),
            "Math.atan2" => Ok(Value::Number(
                expect_number(&take(0))?.atan2(expect_number(&take(1))?),
            )),
            "Math.exp" => Ok(Value::Number(expect_number(&take(0))?.exp())),
            "Math.log" => Ok(Value::Number(expect_number(&take(0))?.ln())),
            "Math.log2" => Ok(Value::Number(expect_number(&take(0))?.log2())),
            "Math.log10" => Ok(Value::Number(expect_number(&take(0))?.log10())),
            "Math.cbrt" => Ok(Value::Number(expect_number(&take(0))?.cbrt())),
            "Math.hypot" => Ok(Value::Number(
                expect_number(&take(0))?.hypot(expect_number(&take(1))?),
            )),
            "Math.sign" => {
                // JS semantics: NaN passes through, ±0 keep their sign.
                let n = expect_number(&take(0))?;
                let sign = if n.is_nan() || n == 0.0 {
                    n
                } else if n > 0.0 {
                    1.0
                } else {
                    -1.0
                };
                Ok(Value::Number(sign))
            }
            "Math.floor" => Ok(Value::Number(expect_number(&take(0))?.floor())),
            "Math.trunc" => Ok(Value::Number(expect_number(&take(0))?.trunc())),
            "Math.ceil" => Ok(Value::Number(expect_number(&take(0))?.ceil())),
            "Math.sqrt" => Ok(Value::Number(expect_number(&take(0))?.sqrt())),
            "Math.round" => {
                // JS rounds half UP (toward +∞): Math.round(-0.5) is -0.
                let n = expect_number(&take(0))?;
                Ok(Value::Number((n + 0.5).floor()))
            }
            "Math.pow" => Ok(Value::Number(
                expect_number(&take(0))?.powf(expect_number(&take(1))?),
            )),
            "Math.max" | "Math.min" => {
                let mut result = if name == "Math.max" {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                };
                for argument in &arguments {
                    let n = expect_number(argument)?;
                    if n.is_nan() {
                        result = f64::NAN;
                        break;
                    }
                    result = if name == "Math.max" {
                        result.max(n)
                    } else {
                        result.min(n)
                    };
                }
                Ok(Value::Number(result))
            }
            "Object.keys" => {
                let Value::Object(object) = take(0) else {
                    return Err(Failure::internal("Object.keys on a non-object"));
                };
                let keys = object
                    .borrow()
                    .keys()
                    .map(|key| Value::Str(key.clone()))
                    .collect();
                Ok(Value::Array(Rc::new(RefCell::new(keys))))
            }
            // Structs are arrays, so the view write-through merge assigns
            // array onto array: index properties copy, a longer target keeps
            // its tail (JS index-property semantics).
            "Object.assign" => match take(0) {
                Value::Object(target) => {
                    for source in arguments.iter().skip(1) {
                        let Value::Object(source) = source else {
                            return Err(Failure::internal("Object.assign from a non-object"));
                        };
                        let entries: Vec<_> = source
                            .borrow()
                            .iter()
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect();
                        for (key, value) in entries {
                            target.borrow_mut().insert(key, value);
                        }
                    }
                    Ok(Value::Object(target))
                }
                Value::Array(target) => {
                    for source in arguments.iter().skip(1) {
                        let Value::Array(source) = source else {
                            return Err(Failure::internal(
                                "Object.assign onto an array from a non-array",
                            ));
                        };
                        let elements: Vec<Value> = source.borrow().clone();
                        let mut target = target.borrow_mut();
                        for (index, element) in elements.into_iter().enumerate() {
                            if index >= target.len() {
                                target.resize(index + 1, Value::Undefined);
                            }
                            target[index] = element;
                        }
                    }
                    Ok(Value::Array(target))
                }
                other => Err(Failure::internal(format!(
                    "Object.assign on {}",
                    type_name(&other)
                ))),
            },
            "Object.hasOwn" => {
                let Value::Object(object) = take(0) else {
                    return Ok(Value::Bool(false));
                };
                let key = self.to_js_string(&take(1))?;
                Ok(Value::Bool(object.borrow().contains_key(key.as_str())))
            }
            "Array.from" => {
                let mut values = Vec::new();
                spread_into(&take(0), &mut values)?;
                Ok(Value::Array(Rc::new(RefCell::new(values))))
            }
            "Array.isArray" => Ok(Value::Bool(matches!(take(0), Value::Array(_)))),
            "__stdin_line" | "__stdin_bytes" | "__term_enter" | "__term_leave"
            | "__stdout_write" | "__env" | "__args" | "__random_int" | "__random_float" => {
                Err(Failure::unsupported(format!("`{name}`")))
            }
            // `std::time::Timer`'s handle constructor. A host timer needs an
            // event loop to fire on, and this evaluator has none — so the
            // capability is absent BY DESIGN, exactly like the bare
            // `setTimeout` above it, and reaching one is a clean capability
            // miss rather than an "unknown host call" (which would read as a
            // compiler bug). Every observer of a timer is `wait`, which is
            // async — already outside the subset — so nothing is lost.
            "fetch" | "setTimeout" | "setInterval" | "structuredClone" | "__timer" => {
                Err(Failure::unsupported(format!("`{name}`")))
            }
            // The DOM helpers (`std::web::dom`, A121 and A59 before it). There is no
            // document at expansion time and there never will be — a macro body
            // runs in the compiler — so every one of them is a capability MISS
            // by design, exactly like `fetch` above, rather than the
            // "unknown host call" an unlisted name falls to (which reads as a
            // compiler bug and is the wrong thing to tell an author who wrote
            // `window()` in a macro). The prefix rather than a list: the table
            // these mirror is `helper_source`'s `__dom_*` family, and a new
            // member of it is absent here for the same reason as the rest.
            _ if name.starts_with("__dom_") => Err(Failure::unsupported(format!("`{name}`"))),
            other => Err(Failure::internal(format!("unknown host call `{other}`"))),
        }
    }

    /// Method calls on values — the JS prototype methods the backend emits for
    /// intrinsics (`str.trim()`, `set.add(..)`, tuple-comprehension `.map`, …).
    fn call_method(
        &mut self,
        receiver: &Value<'a>,
        method: &str,
        arguments: Vec<Value<'a>>,
    ) -> Result<Value<'a>, Failure> {
        let argument = |index: usize| -> Value<'a> {
            arguments.get(index).cloned().unwrap_or(Value::Undefined)
        };
        match receiver {
            Value::Array(items) => match method {
                "push" => {
                    let mut items = items.borrow_mut();
                    for value in arguments {
                        items.push(value);
                    }
                    Ok(Value::Number(items.len() as f64))
                }
                "pop" => Ok(items.borrow_mut().pop().unwrap_or(Value::Undefined)),
                "map" => {
                    let callback = argument(0);
                    let snapshot: Vec<Value> = items.borrow().clone();
                    let mut mapped = Vec::with_capacity(snapshot.len());
                    for (index, element) in snapshot.into_iter().enumerate() {
                        let result = self.call_value(
                            &callback,
                            vec![
                                element,
                                Value::Number(index as f64),
                                Value::Array(items.clone()),
                            ],
                        )?;
                        mapped.push(result);
                    }
                    Ok(Value::Array(Rc::new(RefCell::new(mapped))))
                }
                "slice" => {
                    let items = items.borrow();
                    let len = items.len() as f64;
                    let start = relative_index(argument(0), 0.0, len)?;
                    let end = relative_index(argument(1), len, len)?;
                    let slice: Vec<Value> = if start < end {
                        items[start as usize..end as usize].to_vec()
                    } else {
                        Vec::new()
                    };
                    Ok(Value::Array(Rc::new(RefCell::new(slice))))
                }
                "join" => {
                    let separator = match argument(0) {
                        Value::Undefined => ",".to_string(),
                        other => self.to_js_string(&other)?,
                    };
                    let items = items.borrow().clone();
                    let mut out = String::new();
                    for (index, item) in items.iter().enumerate() {
                        if index > 0 {
                            out.push_str(&separator);
                        }
                        if !matches!(item, Value::Undefined | Value::Null) {
                            out.push_str(&self.to_js_string(item)?);
                        }
                    }
                    Ok(Value::Str(Rc::from(out.as_str())))
                }
                "includes" => {
                    let needle = argument(0);
                    let found = items
                        .borrow()
                        .iter()
                        .any(|item| strict_equals(item, &needle));
                    Ok(Value::Bool(found))
                }
                // `arr.keys()` — the index iterator `for e in &mut container`
                // lowers through. Iteration is index-based over a fixed length,
                // so a snapshot of the indices is equivalent.
                "keys" => {
                    let indices = (0..items.borrow().len())
                        .map(|index| Value::Number(index as f64))
                        .collect();
                    Ok(Value::Array(Rc::new(RefCell::new(indices))))
                }
                other => Err(Failure::unsupported(format!("the array method `{other}`"))),
            },
            Value::Str(s) => self.call_string_method(s, method, arguments),
            Value::Set(entries) => match method {
                "add" => {
                    let value = argument(0);
                    let key = Key::of(&value)?;
                    entries.borrow_mut().entry(key).or_insert(value);
                    Ok(receiver.clone())
                }
                "has" => Ok(Value::Bool(
                    entries.borrow().contains_key(&Key::of(&argument(0))?),
                )),
                "delete" => Ok(Value::Bool(
                    entries
                        .borrow_mut()
                        .shift_remove(&Key::of(&argument(0))?)
                        .is_some(),
                )),
                other => Err(Failure::unsupported(format!("the Set method `{other}`"))),
            },
            Value::Map(entries) => match method {
                "set" => {
                    let key_value = argument(0);
                    let key = Key::of(&key_value)?;
                    entries.borrow_mut().insert(key, (key_value, argument(1)));
                    Ok(receiver.clone())
                }
                "get" => {
                    let key = Key::of(&argument(0))?;
                    Ok(entries
                        .borrow()
                        .get(&key)
                        .map(|(_, value)| value.clone())
                        .unwrap_or(Value::Undefined))
                }
                "has" => Ok(Value::Bool(
                    entries.borrow().contains_key(&Key::of(&argument(0))?),
                )),
                "delete" => Ok(Value::Bool(
                    entries
                        .borrow_mut()
                        .shift_remove(&Key::of(&argument(0))?)
                        .is_some(),
                )),
                other => Err(Failure::unsupported(format!("the Map method `{other}`"))),
            },
            // A host object whose method is a function-valued property — the
            // nursery `__nursery_new_detached` answers (A142 S2) is the one
            // emitted code reaches, through `[extern(method, "cancel")]`.
            Value::Object(object) => {
                let property = object.borrow().get(method).cloned();
                match property {
                    Some(callable @ Value::Closure(_)) => self.call_value(&callable, arguments),
                    _ => Err(Failure::unsupported(format!(
                        "the method `{method}` on {}",
                        type_name(receiver)
                    ))),
                }
            }
            other => Err(Failure::unsupported(format!(
                "the method `{method}` on {}",
                type_name(other)
            ))),
        }
    }

    fn call_string_method(
        &mut self,
        s: &Rc<str>,
        method: &str,
        arguments: Vec<Value<'a>>,
    ) -> Result<Value<'a>, Failure> {
        let argument = |index: usize| -> Value<'a> {
            arguments.get(index).cloned().unwrap_or(Value::Undefined)
        };
        let str_result = |out: String| Ok(Value::Str(Rc::from(out.as_str())));
        match method {
            "trim" => str_result(s.trim().to_string()),
            // `str.code_at` — the UTF-16 code unit as a number (NaN out of
            // range, like the host).
            "charCodeAt" => {
                let index = expect_number(&argument(0))?;
                let unit = (index >= 0.0 && index.fract() == 0.0)
                    .then(|| s.encode_utf16().nth(index as usize))
                    .flatten();
                Ok(Value::Number(
                    unit.map(|unit| unit as f64).unwrap_or(f64::NAN),
                ))
            }
            "toLowerCase" => str_result(s.to_lowercase()),
            "toUpperCase" => str_result(s.to_uppercase()),
            "includes" => Ok(Value::Bool(s.contains(&*expect_str(&argument(0))?))),
            "startsWith" => Ok(Value::Bool(s.starts_with(&*expect_str(&argument(0))?))),
            "endsWith" => Ok(Value::Bool(s.ends_with(&*expect_str(&argument(0))?))),
            "repeat" => {
                let count = expect_number(&argument(0))?;
                if count < 0.0 || !count.is_finite() {
                    return Err(Failure::new(
                        FailureKind::Thrown,
                        "Invalid count value".to_string(),
                    ));
                }
                str_result(s.repeat(count as usize))
            }
            "replaceAll" => {
                let from = expect_str(&argument(0))?;
                let to = expect_str(&argument(1))?;
                if from.is_empty() {
                    return Err(Failure::unsupported("replaceAll with an empty pattern"));
                }
                str_result(s.replace(&*from, &to))
            }
            // `str::index_of` / `last_index_of` over the host's `indexOf` /
            // `lastIndexOf` (G26): the position in UTF-16 code units — the
            // unit `len` and `substring` count — or `-1` when absent; an empty
            // needle is at 0 and at the length, as the host places it.
            "indexOf" => {
                let needle = expect_str(&argument(0))?;
                Ok(Value::Number(utf16_position(s, &needle, false)))
            }
            "lastIndexOf" => {
                let needle = expect_str(&argument(0))?;
                Ok(Value::Number(utf16_position(s, &needle, true)))
            }
            "split" => {
                let separator = expect_str(&argument(0))?;
                let parts: Vec<Value> = if separator.is_empty() {
                    // JS splits into UTF-16 code units.
                    s.encode_utf16()
                        .map(|unit| {
                            Value::Str(Rc::from(String::from_utf16_lossy(&[unit]).as_str()))
                        })
                        .collect()
                } else {
                    s.split(&*separator)
                        .map(|part| Value::Str(Rc::from(part)))
                        .collect()
                };
                Ok(Value::Array(Rc::new(RefCell::new(parts))))
            }
            "substring" => {
                // Vilan's rule, NOT JS's: no clamping and no swapping. Emitted
                // code routes through the `__substring` helper, so this arm is
                // reached only by a host string carrying the method directly —
                // it must still refuse, or the two paths would disagree.
                let start = to_number(&argument(0))?;
                let end = if arguments.len() > 1 {
                    to_number(&argument(1))?
                } else {
                    s.encode_utf16().count() as f64
                };
                str_result(substring_checked(s, start, end)?)
            }
            other => Err(Failure::unsupported(format!("the string method `{other}`"))),
        }
    }

    // --- Property access ---

    fn read_property(&mut self, subject: &Value<'a>, member: &str) -> Result<Value<'a>, Failure> {
        match (subject, member) {
            (Value::Str(s), "length") => Ok(Value::Number(s.encode_utf16().count() as f64)),
            (Value::Array(items), "length") => Ok(Value::Number(items.borrow().len() as f64)),
            (Value::Set(entries), "size") => Ok(Value::Number(entries.borrow().len() as f64)),
            (Value::Map(entries), "size") => Ok(Value::Number(entries.borrow().len() as f64)),
            (Value::Object(object), key) => Ok(object
                .borrow()
                .get(key)
                .cloned()
                .unwrap_or(Value::Undefined)),
            (other, member) => Err(Failure::internal(format!(
                "property `{member}` on {}",
                type_name(other)
            ))),
        }
    }

    fn read_index(&mut self, subject: &Value<'a>, index: &Value<'a>) -> Result<Value<'a>, Failure> {
        match subject {
            Value::Array(items) => {
                // JS canonicalizes string keys: `arr["0"]` is `arr[0]` (the
                // from_json path indexes tuple payloads with string keys).
                let n = match index {
                    Value::Str(key) => match key.parse::<usize>() {
                        Ok(n) => n as f64,
                        Err(_) => return Ok(Value::Undefined),
                    },
                    other => expect_number(other)?,
                };
                let items = items.borrow();
                if n >= 0.0 && n.fract() == 0.0 && (n as usize) < items.len() {
                    Ok(items[n as usize].clone())
                } else {
                    Ok(Value::Undefined)
                }
            }
            Value::Object(object) => {
                let key = self.to_js_string(index)?;
                Ok(object
                    .borrow()
                    .get(key.as_str())
                    .cloned()
                    .unwrap_or(Value::Undefined))
            }
            other => Err(Failure::internal(format!(
                "indexing into {}",
                type_name(other)
            ))),
        }
    }

    fn write_target(
        &mut self,
        target: &'a js::Node<'a>,
        value: Value<'a>,
        env: &Env<'a>,
    ) -> Result<(), Failure> {
        match target {
            js::Node::Local(name) => assign(env, name.as_str(), value),
            js::Node::PropertyIndex(subject, index) => {
                let subject = self.eval(subject, env)?;
                let index = self.eval(index, env)?;
                match subject {
                    Value::Array(items) => {
                        let n = expect_number(&index)?;
                        if n < 0.0 || n.fract() != 0.0 {
                            return Err(Failure::internal("non-integer array index write"));
                        }
                        let n = n as usize;
                        let mut items = items.borrow_mut();
                        if n >= items.len() {
                            items.resize(n + 1, Value::Undefined);
                        }
                        items[n] = value;
                        Ok(())
                    }
                    Value::Object(object) => {
                        let key = self.to_js_string(&index)?;
                        object.borrow_mut().insert(Rc::from(key.as_str()), value);
                        Ok(())
                    }
                    other => Err(Failure::internal(format!(
                        "index write into {}",
                        type_name(&other)
                    ))),
                }
            }
            js::Node::Property(subject, member) => {
                let subject = self.eval(subject, env)?;
                match subject {
                    Value::Object(object) => {
                        object.borrow_mut().insert(Rc::from(member.as_str()), value);
                        Ok(())
                    }
                    other => Err(Failure::internal(format!(
                        "property write on {}",
                        type_name(&other)
                    ))),
                }
            }
            other => Err(Failure::internal(format!(
                "unsupported assignment target: {other:?}"
            ))),
        }
    }

    // --- Operators ---

    fn eval_binary(
        &mut self,
        op: BinaryOp,
        lhs: &'a js::Node<'a>,
        rhs: &'a js::Node<'a>,
        env: &Env<'a>,
    ) -> Result<Value<'a>, Failure> {
        // && and || short-circuit and yield an *operand*, not a bool.
        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            let left = self.eval(lhs, env)?;
            let take_right = match op {
                BinaryOp::And => truthy(&left),
                _ => !truthy(&left),
            };
            return if take_right {
                self.eval(rhs, env)
            } else {
                Ok(left)
            };
        }
        let left = self.eval(lhs, env)?;
        let right = self.eval(rhs, env)?;
        match op {
            BinaryOp::Add => match (&left, &right) {
                (Value::Str(_), _) | (_, Value::Str(_)) => {
                    let mut out = self.to_js_string(&left)?;
                    out.push_str(&self.to_js_string(&right)?);
                    Ok(Value::Str(Rc::from(out.as_str())))
                }
                (Value::Number(a), Value::Number(b)) => Ok(Value::Number(a + b)),
                (Value::BigInt(a), Value::BigInt(b)) => a
                    .checked_add(*b)
                    .map(Value::BigInt)
                    .ok_or_else(bigint_overflow),
                _ => Err(mixed_types_error("+", &left, &right)),
            },
            BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                match (&left, &right) {
                    (Value::Number(a), Value::Number(b)) => Ok(Value::Number(match op {
                        BinaryOp::Sub => a - b,
                        BinaryOp::Mul => a * b,
                        BinaryOp::Rem => a % b,
                        _ => a / b,
                    })),
                    (Value::BigInt(a), Value::BigInt(b)) => {
                        let result = match op {
                            BinaryOp::Sub => a.checked_sub(*b),
                            BinaryOp::Mul => a.checked_mul(*b),
                            _ => {
                                if *b == 0 {
                                    return Err(Failure::new(
                                        FailureKind::Thrown,
                                        "Division by zero".to_string(),
                                    ));
                                }
                                if matches!(op, BinaryOp::Rem) {
                                    a.checked_rem(*b)
                                } else {
                                    a.checked_div(*b)
                                }
                            }
                        };
                        result.map(Value::BigInt).ok_or_else(bigint_overflow)
                    }
                    _ => Err(mixed_types_error(op_symbol(op), &left, &right)),
                }
            }
            BinaryOp::Shl
            | BinaryOp::Shr
            | BinaryOp::BitAnd
            | BinaryOp::BitXor
            | BinaryOp::BitOr => match (&left, &right) {
                (Value::Number(a), Value::Number(b)) => {
                    let a = to_int32(*a);
                    let result = match op {
                        BinaryOp::Shl => a.wrapping_shl(to_uint32(*b) & 31),
                        BinaryOp::Shr => a.wrapping_shr(to_uint32(*b) & 31),
                        BinaryOp::BitAnd => a & to_int32(*b),
                        BinaryOp::BitXor => a ^ to_int32(*b),
                        _ => a | to_int32(*b),
                    };
                    Ok(Value::Number(result as f64))
                }
                (Value::BigInt(a), Value::BigInt(b)) => {
                    let result = match op {
                        BinaryOp::Shl => {
                            let shift = u32::try_from(*b).map_err(|_| bigint_overflow())?;
                            a.checked_shl(shift).ok_or_else(bigint_overflow)?
                        }
                        BinaryOp::Shr => {
                            let shift = u32::try_from(*b).map_err(|_| bigint_overflow())?;
                            a.checked_shr(shift).ok_or_else(bigint_overflow)?
                        }
                        BinaryOp::BitAnd => a & b,
                        BinaryOp::BitXor => a ^ b,
                        _ => a | b,
                    };
                    Ok(Value::BigInt(result))
                }
                _ => Err(mixed_types_error(op_symbol(op), &left, &right)),
            },
            BinaryOp::UShr => match (&left, &right) {
                (Value::Number(a), Value::Number(b)) => Ok(Value::Number(
                    (to_uint32(*a) >> (to_uint32(*b) & 31)) as f64,
                )),
                _ => Err(mixed_types_error(">>>", &left, &right)),
            },
            BinaryOp::Eq => Ok(Value::Bool(strict_equals(&left, &right))),
            BinaryOp::NotEq => Ok(Value::Bool(!strict_equals(&left, &right))),
            BinaryOp::Lt | BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::GtEq => {
                let ordering = match (&left, &right) {
                    (Value::Str(a), Value::Str(b)) => a.encode_utf16().cmp(b.encode_utf16()),
                    (Value::Number(a), Value::Number(b)) => match a.partial_cmp(b) {
                        Some(ordering) => ordering,
                        None => return Ok(Value::Bool(false)), // NaN
                    },
                    (Value::BigInt(a), Value::BigInt(b)) => a.cmp(b),
                    _ => return Err(mixed_types_error(op_symbol(op), &left, &right)),
                };
                Ok(Value::Bool(match op {
                    BinaryOp::Lt => ordering.is_lt(),
                    BinaryOp::Gt => ordering.is_gt(),
                    BinaryOp::LtEq => ordering.is_le(),
                    _ => ordering.is_ge(),
                }))
            }
            BinaryOp::And | BinaryOp::Or => unreachable!("short-circuited above"),
        }
    }

    // --- Conversions & printing ---

    /// JS `ToString` — string concatenation and `String(x)`.
    ///
    /// `self` is the interpreter, not the subject: the value being converted is
    /// the PARAMETER, and the receiver is taken by `&mut` because a conversion
    /// can fail into the interpreter's failure path. `wrong_self_convention`
    /// reads the `to_` prefix as a claim about the receiver, which it is not.
    #[allow(
        clippy::wrong_self_convention,
        reason = "`self` is the interpreter, the subject is `value`"
    )]
    fn to_js_string(&mut self, value: &Value) -> Result<String, Failure> {
        Ok(match value {
            Value::Undefined => "undefined".to_string(),
            Value::Null => "null".to_string(),
            Value::Bool(x) => x.to_string(),
            Value::Number(n) => js_number_to_string(*n),
            Value::BigInt(n) => n.to_string(),
            Value::Str(s) => s.to_string(),
            Value::Array(items) => {
                let items = items.borrow().clone();
                let mut out = String::new();
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    if !matches!(item, Value::Undefined | Value::Null) {
                        out.push_str(&self.to_js_string(item)?);
                    }
                }
                out
            }
            Value::Object(_) => "[object Object]".to_string(),
            Value::Set(_) => "[object Set]".to_string(),
            Value::Map(_) => "[object Map]".to_string(),
            Value::Closure(_) => {
                return Err(Failure::unsupported("stringifying a function"));
            }
        })
    }

    /// Node's `console.log` rendering — what the equivalence suite compares
    /// against real stdout. Top-level strings print raw; nested ones quote.
    fn inspect(&mut self, value: &Value, top_level: bool) -> Result<String, Failure> {
        Ok(match value {
            Value::Str(s) if top_level => s.to_string(),
            Value::Str(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
            Value::Number(n) if *n == 0.0 && n.is_sign_negative() => "-0".to_string(),
            Value::Number(n) => js_number_to_string(*n),
            Value::BigInt(n) => format!("{n}n"),
            Value::Undefined => "undefined".to_string(),
            Value::Null => "null".to_string(),
            Value::Bool(x) => x.to_string(),
            Value::Array(items) => {
                let items = items.borrow().clone();
                if items.is_empty() {
                    "[]".to_string()
                } else {
                    let mut out = String::from("[ ");
                    for (index, item) in items.iter().enumerate() {
                        if index > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(&self.inspect(item, false)?);
                    }
                    out.push_str(" ]");
                    out
                }
            }
            Value::Set(entries) => {
                let values: Vec<Value> = entries.borrow().values().cloned().collect();
                let mut out = format!("Set({})", values.len());
                if values.is_empty() {
                    out.push_str(" {}");
                } else {
                    out.push_str(" { ");
                    for (index, item) in values.iter().enumerate() {
                        if index > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(&self.inspect(item, false)?);
                    }
                    out.push_str(" }");
                }
                out
            }
            Value::Map(entries) => {
                let pairs: Vec<(Value, Value)> = entries.borrow().values().cloned().collect();
                let mut out = format!("Map({})", pairs.len());
                if pairs.is_empty() {
                    out.push_str(" {}");
                } else {
                    out.push_str(" { ");
                    for (index, (key, value)) in pairs.iter().enumerate() {
                        if index > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(
                            out,
                            "{} => {}",
                            self.inspect(key, false)?,
                            self.inspect(value, false)?
                        );
                    }
                    out.push_str(" }");
                }
                out
            }
            Value::Object(object) => {
                let entries: Vec<(Rc<str>, Value)> = object
                    .borrow()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                if entries.is_empty() {
                    "{}".to_string()
                } else {
                    let mut out = String::from("{ ");
                    for (index, (key, value)) in entries.iter().enumerate() {
                        if index > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "{}: {}", key, self.inspect(value, false)?);
                    }
                    out.push_str(" }");
                    out
                }
            }
            Value::Closure(closure) => match closure.name {
                Some(name) => format!("[Function: {name}]"),
                None => "[Function (anonymous)]".to_string(),
            },
        })
    }
}

// --- Value helpers ---

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Undefined => "undefined",
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::BigInt(_) => "a BigInt",
        Value::Str(_) => "a string",
        Value::Array(_) => "an array",
        Value::Set(_) => "a Set",
        Value::Map(_) => "a Map",
        Value::Object(_) => "an object",
        Value::Closure(_) => "a function",
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Undefined | Value::Null => false,
        Value::Bool(x) => *x,
        Value::Number(n) => !(*n == 0.0 || n.is_nan()),
        Value::BigInt(n) => *n != 0,
        Value::Str(s) => !s.is_empty(),
        _ => true,
    }
}

/// JS `===`: same-type value equality; reference identity for containers.
/// The host's `indexOf` (`last` false) or `lastIndexOf` (`last` true) of
/// `needle` in `text`, in UTF-16 code units, `-1` when absent.
fn utf16_position(text: &str, needle: &str, last: bool) -> f64 {
    let text: Vec<u16> = text.encode_utf16().collect();
    let needle: Vec<u16> = needle.encode_utf16().collect();
    if needle.len() > text.len() {
        return -1.0;
    }
    let starts = 0..=text.len() - needle.len();
    let matches_at = |start: &usize| text[*start..*start + needle.len()] == needle[..];
    let found = if last {
        starts.rev().find(matches_at)
    } else {
        starts.into_iter().find(matches_at)
    };
    found.map_or(-1.0, |start| start as f64)
}

fn strict_equals<'a>(a: &Value<'a>, b: &Value<'a>) -> bool {
    match (a, b) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y, // NaN !== NaN, -0 === 0
        (Value::BigInt(x), Value::BigInt(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => Rc::ptr_eq(x, y),
        (Value::Set(x), Value::Set(y)) => Rc::ptr_eq(x, y),
        (Value::Map(x), Value::Map(y)) => Rc::ptr_eq(x, y),
        (Value::Object(x), Value::Object(y)) => Rc::ptr_eq(x, y),
        (Value::Closure(x), Value::Closure(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

/// `__clone`'s semantics exactly: arrays/Sets/Maps copy deeply, everything
/// else — primitives, closures, and `{ v }` cells — shares by reference.
fn deep_clone<'a>(value: &Value<'a>) -> Value<'a> {
    match value {
        Value::Array(items) => {
            let cloned = items.borrow().iter().map(deep_clone).collect();
            Value::Array(Rc::new(RefCell::new(cloned)))
        }
        Value::Set(entries) => {
            let cloned = entries
                .borrow()
                .iter()
                .map(|(key, value)| (key.clone(), deep_clone(value)))
                .collect();
            Value::Set(Rc::new(RefCell::new(cloned)))
        }
        Value::Map(entries) => {
            let cloned = entries
                .borrow()
                .iter()
                .map(|(key, (key_value, value))| {
                    (key.clone(), (deep_clone(key_value), deep_clone(value)))
                })
                .collect();
            Value::Map(Rc::new(RefCell::new(cloned)))
        }
        other => other.clone(),
    }
}

fn spread_into<'a>(value: &Value<'a>, out: &mut Vec<Value<'a>>) -> Result<(), Failure> {
    match value {
        Value::Array(items) => {
            out.extend(items.borrow().iter().cloned());
            Ok(())
        }
        Value::Set(entries) => {
            out.extend(entries.borrow().values().cloned());
            Ok(())
        }
        Value::Map(entries) => {
            out.extend(entries.borrow().values().map(|(key, value)| {
                Value::Array(Rc::new(RefCell::new(vec![key.clone(), value.clone()])))
            }));
            Ok(())
        }
        other => Err(Failure::internal(format!("spread of {}", type_name(other)))),
    }
}

/// The `Option` array forms the backend uses: `Some(v)` = `[0, v]`,
/// `None` = `[1]`.
fn option_some(value: Value) -> Value {
    Value::Array(Rc::new(RefCell::new(vec![Value::Number(0.0), value])))
}

fn option_none<'a>() -> Value<'a> {
    Value::Array(Rc::new(RefCell::new(vec![Value::Number(1.0)])))
}

fn expect_number(value: &Value) -> Result<f64, Failure> {
    match value {
        Value::Number(n) => Ok(*n),
        other => Err(Failure::internal(format!(
            "expected a number, got {}",
            type_name(other)
        ))),
    }
}

/// The checked-subscript panic (`__at`/`__at_put`/`__at_view`), worded exactly
/// as the emitted helpers throw it. `Thrown`, not `Internal`: an out-of-bounds
/// subscript is the macro's own bug, like a `panic` in its body.
/// B711: the field positions a key value's steps name, root first.
fn key_positions(key: &Value) -> Result<Vec<usize>, Failure> {
    let parts = array_slot(&array_slot(key, 0)?, 0)?;
    let parts = expect_array(&parts)?;
    let parts = parts.borrow();
    parts
        .iter()
        .map(|part| expect_number(&array_slot(part, 1)?).map(|index| index as usize))
        .collect()
}

/// B711 S3a: where a `MaybeKey` reaches in `value` — the array holding the
/// place and the place's slot — or `None` where a step misses (the walk
/// `__mkey_reach` emits): a variant step at another variant, a position past
/// the end (S3b), an entry its map does not hold (S3b).
#[allow(
    clippy::type_complexity,
    reason = "the holder and its slot, as the helper answers"
)]
fn maybe_key_place<'a>(
    value: &Value<'a>,
    key: &Value<'a>,
) -> Result<Option<(Rc<RefCell<Vec<Value<'a>>>>, usize)>, Failure> {
    let parts = array_slot(&array_slot(key, 0)?, 0)?;
    let parts = expect_array(&parts)?.borrow().clone();
    let mut value = value.clone();
    for (at, part) in parts.iter().enumerate() {
        let mut slot = expect_number(&array_slot(part, 1)?)? as usize;
        let kind = array_slot(part, 3)?;
        let tag_of_kind = expect_number(&array_slot(&kind, 0)?)?;
        if tag_of_kind == 1.0 {
            let tag = expect_number(&array_slot(&value, 0)?)? as usize;
            if tag != slot {
                return Ok(None);
            }
            slot = 1 + expect_number(&array_slot(&kind, 1)?)? as usize;
        } else if tag_of_kind == 2.0 {
            if slot >= expect_array(&value)?.borrow().len() {
                return Ok(None);
            }
        } else if tag_of_kind == 3.0 {
            // `HashMap { table }`, the table a `NativeMap` pair.
            let (_, map) = nmap_parts(&array_slot(&value, 0)?)?;
            let key = Key::of(&array_slot(&kind, 1)?)?;
            let entry = map.borrow().get(&key).map(|(_, entry)| entry.clone());
            let Some(entry) = entry.filter(|entry| nmap_held(entry).is_some()) else {
                return Ok(None);
            };
            value = nmap_slot_of(&entry)?;
            slot = 1;
        }
        if at + 1 == parts.len() {
            return Ok(Some((expect_array(&value)?, slot)));
        }
        value = array_slot(&value, slot)?;
    }
    Err(Failure::internal("a key with no steps".to_string()))
}

/// Slot `index` of an array value (B711's key walk).
fn array_slot<'a>(value: &Value<'a>, index: usize) -> Result<Value<'a>, Failure> {
    expect_array(value)?
        .borrow()
        .get(index)
        .cloned()
        .ok_or_else(|| Failure::internal(format!("no slot {index} in a struct value")))
}

fn index_out_of_bounds(length: usize, index: f64) -> Failure {
    Failure::new(
        FailureKind::Thrown,
        format!("index out of bounds: the length is {length} but the index is {index}"),
    )
}

/// `str.substring(start, end)` under the one rule the emitted `__substring`
/// helper enforces: `0 <= start <= end <= len`, in UTF-16 code units, refused
/// otherwise. Const eval and the runtime must agree here — this arm used to
/// reproduce JS's clamp-and-swap faithfully, which is exactly the silent
/// reinterpretation the ban removes, so it now refuses in the same words.
fn substring_checked(text: &str, start: f64, end: f64) -> Result<String, Failure> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let length = units.len();
    let whole = start.fract() == 0.0 && end.fract() == 0.0;
    if whole && 0.0 <= start && start <= end && end <= length as f64 {
        // B695: a bound between a pair's halves moves back to its start.
        let floor = |at: usize| {
            let inside_a_pair = at > 0
                && units.get(at).is_some_and(|unit| (unit & 0xFC00) == 0xDC00)
                && (units[at - 1] & 0xFC00) == 0xD800;
            if inside_a_pair { at - 1 } else { at }
        };
        return Ok(String::from_utf16_lossy(
            &units[floor(start as usize)..floor(end as usize)],
        ));
    }
    Err(Failure::new(
        FailureKind::Thrown,
        format!(
            "substring out of range: the length is {length} but the range is {start}..{end} \
             — substring requires 0 <= start <= end <= len and never clamps or swaps; to drop \
             a known affix use strip_prefix/strip_suffix, and for the rest of the string pass \
             s.len() as the end"
        ),
    ))
}

fn expect_str(value: &Value) -> Result<Rc<str>, Failure> {
    match value {
        Value::Str(s) => Ok(s.clone()),
        other => Err(Failure::internal(format!(
            "expected a string, got {}",
            type_name(other)
        ))),
    }
}

fn expect_array<'a>(value: &Value<'a>) -> Result<Rc<RefCell<Vec<Value<'a>>>>, Failure> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        other => Err(Failure::internal(format!(
            "expected an array, got {}",
            type_name(other)
        ))),
    }
}

fn expect_map<'a>(
    value: &Value<'a>,
) -> Result<Rc<RefCell<IndexMap<Key, (Value<'a>, Value<'a>)>>>, Failure> {
    match value {
        Value::Map(entries) => Ok(entries.clone()),
        other => Err(Failure::internal(format!(
            "expected a Map, got {}",
            type_name(other)
        ))),
    }
}

fn bigint_overflow() -> Failure {
    Failure::unsupported("a BigInt beyond 128 bits (the expansion engine's v1 bound)")
}

fn mixed_types_error(op: &str, left: &Value<'_>, right: &Value<'_>) -> Failure {
    Failure::internal(format!(
        "`{op}` on {} and {}",
        type_name(left),
        type_name(right)
    ))
}

fn op_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Rem => "%",
        BinaryOp::Shl => "<<",
        BinaryOp::Shr => ">>",
        BinaryOp::UShr => ">>>",
        BinaryOp::BitAnd => "&",
        BinaryOp::BitXor => "^",
        BinaryOp::BitOr => "|",
        BinaryOp::Eq => "===",
        BinaryOp::NotEq => "!==",
        BinaryOp::Lt => "<",
        BinaryOp::Gt => ">",
        BinaryOp::LtEq => "<=",
        BinaryOp::GtEq => ">=",
        BinaryOp::And => "&&",
        BinaryOp::Or => "||",
    }
}

// --- Numeric semantics ---

/// ECMA-262 `ToInt32`.
fn to_int32(n: f64) -> i32 {
    to_uint32(n) as i32
}

/// ECMA-262 `ToUint32`.
fn to_uint32(n: f64) -> u32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let n = n.trunc();
    let modulo = n.rem_euclid(4294967296.0);
    modulo as u32
}

/// A `js::Node::Number` literal: plain decimals, hex (`0x..`), and BigInt
/// (`..n`) — the forms the backend writes through from vilan literals.
fn parse_number_literal<'a>(whole: &str, fraction: Option<&str>) -> Result<Value<'a>, Failure> {
    let whole = whole.replace('_', "");
    if let Some(digits) = whole.strip_suffix('n') {
        let n = digits.parse::<i128>().map_err(|_| bigint_overflow())?;
        return Ok(Value::BigInt(n));
    }
    if let Some(hex) = whole
        .strip_prefix("0x")
        .or_else(|| whole.strip_prefix("0X"))
    {
        let n = u64::from_str_radix(hex, 16)
            .map_err(|_| Failure::internal(format!("bad hex literal `{whole}`")))?;
        return Ok(Value::Number(n as f64));
    }
    let text = match fraction {
        Some(fraction) => format!("{whole}.{fraction}"),
        None => whole.clone(),
    };
    text.parse::<f64>()
        .map(Value::Number)
        .map_err(|_| Failure::internal(format!("bad number literal `{text}`")))
}

/// JS `Number(string)` (ToNumber on a trimmed string).
fn js_string_to_number(trimmed: &str) -> f64 {
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16)
            .map(|n| n as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(oct) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        return u64::from_str_radix(oct, 8)
            .map(|n| n as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(bin) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        return u64::from_str_radix(bin, 2)
            .map(|n| n as f64)
            .unwrap_or(f64::NAN);
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust's f64 parser accepts the JS decimal grammar plus "nan"/"inf"
    // spellings JS rejects — filter those.
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.contains("nan") || lowered.contains("inf") {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// JS `ToNumber`.
fn to_number(value: &Value) -> Result<f64, Failure> {
    Ok(match value {
        Value::Number(n) => *n,
        Value::Bool(true) => 1.0,
        Value::Bool(false) | Value::Null => 0.0,
        Value::Undefined => f64::NAN,
        Value::Str(s) => js_string_to_number(s.trim()),
        other => {
            return Err(Failure::internal(format!(
                "ToNumber on {}",
                type_name(other)
            )));
        }
    })
}

/// ECMA-262 `Number::toString(10)`: shortest round-trip digits, integer forms
/// without a decimal point, exponential notation past the |n| ≥ 1e21 and
/// |n| < 1e-6 thresholds.
pub(crate) fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let magnitude = n.abs();
    if magnitude >= 1e21 {
        // "1e+21" — Rust writes "1e21"; JS puts a '+' on positive exponents.
        let s = format!("{n:e}");
        return match s.split_once('e') {
            Some((mantissa, exponent)) if !exponent.starts_with('-') => {
                format!("{mantissa}e+{exponent}")
            }
            _ => s,
        };
    }
    if magnitude < 1e-6 {
        return format!("{n:e}");
    }
    // Rust's `{}` is shortest-round-trip decimal without exponent — exactly
    // JS's rendering inside the thresholds.
    format!("{n}")
}

/// The number a slice method's relative index resolves to (JS `slice`).
fn relative_index(value: Value, default: f64, len: f64) -> Result<f64, Failure> {
    let n = match value {
        Value::Undefined => default,
        other => to_number(&other)?,
    };
    let n = if n.is_nan() { 0.0 } else { n.trunc() };
    Ok(if n < 0.0 {
        (len + n).max(0.0)
    } else {
        n.min(len)
    })
}

// --- JSON ---

/// `JSON.stringify`, over the values emitted code can hold. Returns whether
/// anything was written (`undefined`/functions stringify to nothing).
fn json_stringify(value: &Value, out: &mut String) -> Result<bool, Failure> {
    match value {
        Value::Undefined | Value::Closure(_) => Ok(false),
        Value::Null => {
            out.push_str("null");
            Ok(true)
        }
        Value::Bool(x) => {
            out.push_str(if *x { "true" } else { "false" });
            Ok(true)
        }
        Value::Number(n) => {
            if n.is_finite() {
                out.push_str(&js_number_to_string(*n));
            } else {
                out.push_str("null");
            }
            Ok(true)
        }
        Value::BigInt(_) => Err(Failure::new(
            FailureKind::Thrown,
            "Do not know how to serialize a BigInt".to_string(),
        )),
        Value::Str(s) => {
            json_escape(s, out);
            Ok(true)
        }
        Value::Array(items) => {
            out.push('[');
            let items = items.borrow();
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                if !json_stringify(item, out)? {
                    out.push_str("null");
                }
            }
            out.push(']');
            Ok(true)
        }
        Value::Object(object) => {
            out.push('{');
            let mut first = true;
            for (key, value) in object.borrow().iter() {
                let mut piece = String::new();
                if json_stringify(value, &mut piece)? {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    json_escape(key, out);
                    out.push(':');
                    out.push_str(&piece);
                }
            }
            out.push('}');
            Ok(true)
        }
        // JS serializes Set/Map as plain objects with no enumerable keys.
        Value::Set(_) | Value::Map(_) => {
            out.push_str("{}");
            Ok(true)
        }
    }
}

fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `JSON.parse` — a small strict parser producing interpreter values
/// (objects parse to `Value::Object`, preserving key order like JS).
fn json_parse<'a>(text: &str) -> Result<Value<'a>, String> {
    let bytes = text.as_bytes();
    let mut position = 0;
    let value = json_parse_value(text, bytes, &mut position)?;
    json_skip_whitespace(bytes, &mut position);
    if position != bytes.len() {
        return Err("Unexpected non-whitespace character after JSON data".to_string());
    }
    Ok(value)
}

fn json_skip_whitespace(bytes: &[u8], position: &mut usize) {
    while *position < bytes.len() && matches!(bytes[*position], b' ' | b'\t' | b'\n' | b'\r') {
        *position += 1;
    }
}

fn json_parse_value<'a>(
    text: &str,
    bytes: &[u8],
    position: &mut usize,
) -> Result<Value<'a>, String> {
    json_skip_whitespace(bytes, position);
    let Some(&byte) = bytes.get(*position) else {
        return Err("Unexpected end of JSON input".to_string());
    };
    match byte {
        b'n' => json_expect(text, position, "null").map(|_| Value::Null),
        b't' => json_expect(text, position, "true").map(|_| Value::Bool(true)),
        b'f' => json_expect(text, position, "false").map(|_| Value::Bool(false)),
        b'"' => json_parse_string(text, bytes, position).map(|s| Value::Str(Rc::from(s.as_str()))),
        b'[' => {
            *position += 1;
            let mut items = Vec::new();
            json_skip_whitespace(bytes, position);
            if bytes.get(*position) == Some(&b']') {
                *position += 1;
                return Ok(Value::Array(Rc::new(RefCell::new(items))));
            }
            loop {
                items.push(json_parse_value(text, bytes, position)?);
                json_skip_whitespace(bytes, position);
                match bytes.get(*position) {
                    Some(b',') => *position += 1,
                    Some(b']') => {
                        *position += 1;
                        return Ok(Value::Array(Rc::new(RefCell::new(items))));
                    }
                    _ => return Err("Expected ',' or ']' in JSON array".to_string()),
                }
            }
        }
        b'{' => {
            *position += 1;
            let mut object = IndexMap::new();
            json_skip_whitespace(bytes, position);
            if bytes.get(*position) == Some(&b'}') {
                *position += 1;
                return Ok(Value::Object(Rc::new(RefCell::new(object))));
            }
            loop {
                json_skip_whitespace(bytes, position);
                if bytes.get(*position) != Some(&b'"') {
                    return Err("Expected a string key in JSON object".to_string());
                }
                let key = json_parse_string(text, bytes, position)?;
                json_skip_whitespace(bytes, position);
                if bytes.get(*position) != Some(&b':') {
                    return Err("Expected ':' in JSON object".to_string());
                }
                *position += 1;
                let value = json_parse_value(text, bytes, position)?;
                object.insert(Rc::from(key.as_str()), value);
                json_skip_whitespace(bytes, position);
                match bytes.get(*position) {
                    Some(b',') => *position += 1,
                    Some(b'}') => {
                        *position += 1;
                        return Ok(Value::Object(Rc::new(RefCell::new(object))));
                    }
                    _ => return Err("Expected ',' or '}' in JSON object".to_string()),
                }
            }
        }
        b'-' | b'0'..=b'9' => {
            let start = *position;
            if bytes.get(*position) == Some(&b'-') {
                *position += 1;
            }
            while *position < bytes.len()
                && matches!(
                    bytes[*position],
                    b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                )
            {
                *position += 1;
            }
            text[start..*position]
                .parse::<f64>()
                .map(Value::Number)
                .map_err(|_| "Invalid number in JSON".to_string())
        }
        other => Err(format!("Unexpected token '{}' in JSON", char::from(other))),
    }
}

fn json_expect(text: &str, position: &mut usize, literal: &str) -> Result<(), String> {
    if text[*position..].starts_with(literal) {
        *position += literal.len();
        Ok(())
    } else {
        Err(format!("Expected `{literal}` in JSON"))
    }
}

fn json_parse_string(text: &str, bytes: &[u8], position: &mut usize) -> Result<String, String> {
    debug_assert_eq!(bytes[*position], b'"');
    *position += 1;
    let mut out = String::new();
    let mut chars = text[*position..].char_indices();
    while let Some((offset, c)) = chars.next() {
        match c {
            '"' => {
                *position += offset + 1;
                return Ok(out);
            }
            '\\' => {
                let Some((_, escaped)) = chars.next() else {
                    return Err("Unterminated escape in JSON string".to_string());
                };
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let mut code = 0u32;
                        for _ in 0..4 {
                            let Some((_, digit)) = chars.next() else {
                                return Err("Bad \\u escape in JSON string".to_string());
                            };
                            code = code * 16
                                + digit.to_digit(16).ok_or("Bad \\u escape in JSON string")?;
                        }
                        // Surrogate pairs: not reconstructed in v1 (macro
                        // inputs are source text, not binary); a lone
                        // surrogate becomes the replacement character.
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                    }
                    other => return Err(format!("Bad escape `\\{other}` in JSON string")),
                }
            }
            c if (c as u32) < 0x20 => {
                return Err("Unescaped control character in JSON string".to_string());
            }
            c => out.push(c),
        }
    }
    Err("Unterminated JSON string".to_string())
}

/// A JS array value.
fn array<'a>(items: Vec<Value<'a>>) -> Value<'a> {
    Value::Array(Rc::new(RefCell::new(items)))
}

fn array_items<'a>(value: &Value<'a>) -> Result<Vec<Value<'a>>, Failure> {
    match value {
        Value::Array(items) => Ok(items.borrow().clone()),
        other => Err(Failure::internal(format!(
            "expected an array, got {}",
            type_name(other)
        ))),
    }
}

/// `Array.from(table.values())` over a `Map` or a `Set`.
/// A `NativeMap` table's halves (M191): the `[ map, pending ]` pair and its map.
#[allow(clippy::type_complexity)]
fn nmap_parts<'a>(
    table: &Value<'a>,
) -> Result<
    (
        Rc<RefCell<Vec<Value<'a>>>>,
        Rc<RefCell<IndexMap<Key, (Value<'a>, Value<'a>)>>>,
    ),
    Failure,
> {
    let pair = expect_array(table)?;
    let map = expect_map(&pair.borrow().first().cloned().unwrap_or(Value::Undefined))?;
    Ok((pair, map))
}

/// An entry's `slot` — the `Option` array itself, shared (the in-place view).
fn nmap_slot_of<'a>(entry: &Value<'a>) -> Result<Value<'a>, Failure> {
    Ok(array_items(entry)?
        .get(1)
        .cloned()
        .unwrap_or_else(option_none))
}

/// An entry's `(key, value)` when its slot is `Some` — `None` for a tombstone.
fn nmap_held<'a>(entry: &Value<'a>) -> Option<(Value<'a>, Value<'a>)> {
    let entry = array_items(entry).ok()?;
    let slot = array_items(entry.get(1)?).ok()?;
    match (slot.first(), slot.get(1)) {
        (Some(Value::Number(tag)), Some(value)) if *tag == 0.0 => {
            Some((entry.first()?.clone(), value.clone()))
        }
        _ => None,
    }
}

/// The table's held entries in insertion order, by reference.
fn nmap_held_entries<'a>(table: &Value<'a>) -> Result<Vec<(Value<'a>, Value<'a>)>, Failure> {
    let (_, map) = nmap_parts(table)?;
    let held = map
        .borrow()
        .values()
        .filter_map(|(_, entry)| nmap_held(entry))
        .collect();
    Ok(held)
}

/// The settle every write runs first: the pending slot, still `None`, loses
/// its key.
fn nmap_settle<'a>(
    pair: &Rc<RefCell<Vec<Value<'a>>>>,
    map: &Rc<RefCell<IndexMap<Key, (Value<'a>, Value<'a>)>>>,
) -> Result<(), Failure> {
    let pending = pair.borrow().get(1).cloned().unwrap_or(Value::Undefined);
    if matches!(pending, Value::Undefined) {
        return Ok(());
    }
    if let Some(slot) = pair.borrow_mut().get_mut(1) {
        *slot = Value::Undefined;
    }
    let key = Key::of(&pending)?;
    let tombstone = map
        .borrow()
        .get(&key)
        .is_some_and(|(_, entry)| nmap_held(entry).is_none());
    if tombstone {
        map.borrow_mut().shift_remove(&key);
    }
    Ok(())
}

/// `__dbg_group(open, close, padded, entries, fill)`: `{ o, c, p, e, f }`.
fn dbg_group<'a>(
    open: Value<'a>,
    close: Value<'a>,
    padded: Value<'a>,
    entries: Value<'a>,
    fill: Value<'a>,
) -> Value<'a> {
    let mut object = IndexMap::new();
    object.insert(Rc::from("o"), open);
    object.insert(Rc::from("c"), close);
    object.insert(Rc::from("p"), padded);
    object.insert(Rc::from("e"), entries);
    object.insert(
        Rc::from("f"),
        Value::Bool(matches!(fill, Value::Bool(true))),
    );
    Value::Object(Rc::new(RefCell::new(object)))
}

/// `__dbg_flat(document)`: the document on one line.
fn dbg_flat(document: &Value) -> Result<String, Failure> {
    match document {
        Value::Str(text) => Ok(text.to_string()),
        Value::Object(group) => {
            let group = group.borrow();
            let text = |key: &str| -> String {
                match group.get(key) {
                    Some(Value::Str(text)) => text.to_string(),
                    _ => String::new(),
                }
            };
            let entries = match group.get("e") {
                Some(Value::Array(entries)) => entries.borrow().clone(),
                _ => Vec::new(),
            };
            if entries.is_empty() {
                return Ok(format!("{}{}", text("o"), text("c")));
            }
            let mut inner = Vec::with_capacity(entries.len());
            for entry in &entries {
                let pair = array_items(entry)?;
                let label = match pair.first() {
                    Some(Value::Str(label)) => label.to_string(),
                    _ => String::new(),
                };
                let nested = pair.get(1).cloned().unwrap_or(Value::Undefined);
                inner.push(format!("{label}{}", dbg_flat(&nested)?));
            }
            let padded = matches!(group.get("p"), Some(Value::Bool(true)));
            Ok(if padded {
                format!("{} {} {}", text("o"), inner.join(", "), text("c"))
            } else {
                format!("{}{}{}", text("o"), inner.join(", "), text("c"))
            })
        }
        other => Err(Failure::internal(format!(
            "a dbg document cannot be {}",
            type_name(other)
        ))),
    }
}

#[cfg(test)]
mod tests {
    /// M43's order pin, and the reason `Scope::vars` can be a plain
    /// [`crate::fx::FxHashMap`] rather than an `IndexMap`.
    ///
    /// The environment map moved off SipHash because 83M of the 85M Ir left in
    /// `sip.rs` after M31 was `lookup`/`assign` hashing short `&str` names —
    /// but a hasher swap is only invisible while nothing WALKS the table, and
    /// `fx.rs` seeds every table from one constant, so an iteration that
    /// appeared later would be stably ordered by the hash and nobody would
    /// notice until the constant changed. There is no runtime assertion that
    /// can catch that; the shape is the claim, so the shape is what is pinned.
    ///
    /// What a const evaluation genuinely iterates — a JS `Map`, `Set` or object
    /// literal it builds — is an `indexmap::IndexMap` and is untouched by M43.
    #[test]
    fn the_scope_map_is_never_iterated() {
        let source = include_str!("interpreter.rs");
        // Every use of the field, minus this test's own text.
        let body = source
            .split_once("mod tests {")
            .expect("this test's own module opens the tail")
            .0;
        for (number, line) in body.lines().enumerate() {
            let Some(rest) = line.split_once(".vars").map(|(_, rest)| rest) else {
                continue;
            };
            let walker = ["iter", "keys", "values", "drain", "into_iter", "retain"]
                .into_iter()
                .find(|walk| rest.trim_start_matches('.').starts_with(walk));
            assert!(
                walker.is_none(),
                "line {} walks `Scope::vars` ({}): the environment map is hashed by \
                 `fx`'s CONSTANT-seeded hasher, so an iteration order taken from it is a \
                 stable function of the hash rather than of the program. Give the table \
                 an `IndexMap` (as the interpreter's Map/Set/object values have) before \
                 walking it — see `fx.rs`'s header.",
                number + 1,
                line.trim()
            );
        }
        // Non-vacuity: the field IS used, so the scan has something to read.
        assert!(
            body.matches(".vars").count() >= 5,
            "the scan found almost no uses of `Scope::vars` — has the field been renamed?"
        );
    }
}
