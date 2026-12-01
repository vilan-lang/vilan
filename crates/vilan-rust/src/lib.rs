//! `vilan-rust` — the emit-Rust backend (tracker F1, slice S1a).
//!
//! The same `Program` the JS emitter reads, a Rust source file out. It sits
//! BESIDE `transformer.rs` rather than inside it, because the two share an
//! input and nothing else: the JS emitter's whole job is a dynamically typed
//! target where a struct is an array and a closure is a reference, and this
//! one's is a statically typed target where a struct is a struct and a closure
//! has to say who counts it.
//!
//! # Scope, which is hard and deliberate
//!
//! S1a is the FIRST cut of `native-apps.md` §5-S1. What it emits is what the
//! paper's probe translated: structs, enums, `Option`/`Result`, `str`, `List`,
//! `Map`/`Set`, closures, `impl`s, `print`, `panic`, and the counted cell. What
//! it does not emit — async, UI, rpc, the filesystem, the platform surface,
//! generic functions, module-level bindings — it REFUSES, by name, with a
//! sentence saying which. A backend that silently emitted something else for a
//! construct it did not understand would fail the differential in a way nobody
//! could read; a backend that names the construct turns its own gaps into the
//! work list for S1b, and [`crates/vilan-cli/tests/native_differential.rs`]
//! prints exactly that list.
//!
//! # Why the walk is cheap
//!
//! Most of what makes `transformer.rs` twelve thousand lines is already done by
//! the time a program reaches here. Contexts are threaded into ordinary
//! parameters, `const` is folded, and — the one that matters most — a method
//! call `p.bump(2)` has already been RESOLVED by the analyzer into a call whose
//! subject is the member's own id and whose first argument is the receiver. So
//! this emitter needs no impl selection and no dispatch table for the concrete
//! case.
//!
//! # S1b: monomorphisation, and where its parts come from
//!
//! 51 of S1a's 98 refusals were generics, and closing them is this slice. The
//! JS emitter has done monomorphisation since long before either backend
//! existed, and **its instance set is not a data structure this one can read**:
//! `Transformer::instances` is minted DURING the JS walk, keyed by
//! `(function, type keys, adapted-asyncness bits)`, and its values are JS
//! function nodes. There is no pre-computed set on `Program` to consume (see the
//! lane's report — this was the slice's first open question).
//!
//! What IS shared, and is what this emitter reads, is the backend-independent
//! half: [`vilan_core::impl_select`] (`select_member`, `bind_subject`,
//! `applying_trait_ids` — selecting an impl for a concrete receiver, and
//! recovering the bindings that selection implies) plus the analyzer's own
//! records, `method_call_substitution`, `generic_dispatch`,
//! `own_generic_call_bindings` and `bound_dispatch_traits`. The mechanism around
//! them — a substitution threaded through the walk, a `resolve_type_id` that
//! follows a `Generic` to its binding, a structural instance key, one memo per
//! instance — is reproduced here rather than lifted out of `transformer.rs`,
//! because lifting it is a refactor of a file three other lanes are editing this
//! order. That the two mechanisms must agree is exactly what the differential
//! measures.
//!
//! One thing is genuinely different, and it is the reason the reproduction is
//! not a copy: **JS needs no concrete types and Rust needs nothing else.** The
//! JS emitter resolves a bare `Generic` and stops, because `List<T>` and
//! `List<i32>` are the same array. Here `List<T>` must come out `Vec<i32>`, and
//! `struct Pair<T>` must come out as one Rust `struct` PER instantiation — so
//! type rendering resolves structurally, and a nominal declaration is emitted
//! once per concrete argument list.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use vilan_core::analyzer::{
    AdaptedInstance, Backing, BackingValue, ContinuationPath, CopyDecision, Expr, ExprIfBranch,
    ExprMatchLeg, ExprPattern, GenericDispatch, Intrinsic, KeyLiteralStep, Program, RENDER_MEMBER,
    TryDispatch,
};
use vilan_core::captures::{mutates_its_receiver, reads_its_receiver_in_place};
use vilan_core::error::Error;
use vilan_core::fx::FxHashMap as HashMap;
use vilan_core::id::Id;
use vilan_core::impl_select;
use vilan_core::mono;
use vilan_core::node::{BinaryOp, Convention, ExternBinding};
use vilan_core::options::BuildOptions;
use vilan_core::span::Span;
use vilan_core::teardown;
use vilan_core::type_::{TupleLabels, Type, TypeId};

/// What one emit produced: the Rust source, and the measurement R3 asked for.
pub struct Emitted {
    /// The whole program, as one `main.rs`.
    pub source: String,
    /// The HOST surface the program reached, in name order — the platform
    /// bindings, intrinsics and external types this backend has no native body
    /// for (tracker F18's work list).
    ///
    /// Filled only under `VILAN_NATIVE_HOST_CENSUS=1`, which makes a host gap a
    /// RECORDED `unimplemented!()` instead of a refusal so one emit can walk a
    /// whole program and answer with the list rather than with its first
    /// sentence. The source such an emit produces is a census, not a build:
    /// nothing compiles it, and the mode exists because "what does this program
    /// still need" is a question one run should answer.
    pub host_gaps: Vec<String>,
    /// The OPTIONAL runtime crates the program reached, so the cargo project
    /// written for it depends on exactly those (F18 slice 2's
    /// `vilan-rt-sqlite`, F40's `vilan-rt-crypto`, F45's `vilan-rt-signal`). A
    /// program that reaches none names none and never builds them.
    pub optional_crates: OptionalCrates,
    /// R3's measurement: how many bindings this program had to box into
    /// `vilan_rt::Captured<_>` (an `Rc<RefCell<_>>`) because a closure captures
    /// them and something writes them. C15's by-value capture optimisation is
    /// the later item this number pays for.
    pub boxed_bindings: usize,
    /// F31's measurement, the native twin of `copy-elision-census.tsv`: how
    /// many CONSUMED place reads this emit had to copy, and how many it moved
    /// because the read was the binding's last use.
    ///
    /// These are the copies rule 1's own marking never reached — a closure
    /// call's arguments, a variant constructor's, a destructure's — so they are
    /// exactly the number the native liveness pass is answerable for, and not a
    /// count of every `.clone()` in the emitted source (a refcount bump on a
    /// handle is one of those and is not a copy).
    pub consumed_copies: usize,
    pub consumed_copies_elided: usize,
    /// F50: how many CAPTURES this emit copied into a closure at its creation
    /// — the `let x = x.clone();` prelude every `move` closure carries — that
    /// are a real copy of the value rather than a handle bump (a boxed
    /// binding's cell, a closure, a counted host handle, a `str`) or a scalar.
    /// The consumed-read count above never sees them: a closure-creation
    /// copy is no consumed place read. kolt's native server carried 277
    /// prelude clones over 114 closures (closure-captures-on-native.md §4.2)
    /// that no census could count.
    pub capture_copies: usize,
    /// M199's measurement: how many pattern subjects read out of a `Shared`
    /// cell this emit COPIED out of the cell (the payload, whole, to match it)
    /// and how many it BORROWED in place ([`Emitter::borrowed_cell_subject`]).
    /// A subject of a natively `Copy` type is neither: its read copies a
    /// scalar.
    pub cell_read_copies: usize,
    pub cell_read_borrows: usize,
}

/// The runtime crates a program links only when it REACHES them — each one a
/// crates.io dependency `vilan-rt` must not take (Order 37's R8), kept out of it
/// in a crate of its own and named by the generated manifest on demand.
///
/// Both sit BESIDE `vilan-rt` — as siblings in the repository and in the
/// materialized cache alike — which is how [`cargo_manifest`] finds them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OptionalCrates {
    /// `std::db` — `vilan-rt-sqlite` (`rusqlite`, `bundled`; Order 39's R1).
    pub sqlite: bool,
    /// OS randomness, SHA-384/512, HMAC and PBKDF2 — `vilan-rt-crypto`
    /// (`getrandom`; F40, RULED (a)).
    pub crypto: bool,
    /// A server's graceful stop on a termination signal — `vilan-rt-signal`
    /// (`ctrlc`; F45, Order 43's R-i). Reached by starting an HTTP server.
    pub signal: bool,
    /// `process::keys()`'s terminal mode — `vilan-rt-term` (`libc` /
    /// `windows-sys`; A173 S2). Reached by `keys()` and `Keys`'s `Drop`.
    pub term: bool,
    /// `std::image` — `vilan-rt-image` (M185), the glue over `vilan-image`,
    /// the codec core on the `image` crate. The core is a path dependency of
    /// the glue and sits beside it in the cache too, so it is not named here:
    /// the manifest names the crate the PROGRAM depends on.
    pub image: bool,
    /// The event loop's readiness wait — `vilan-rt-poll` (`libc` /
    /// `windows-sys`; F160). Reached by the I/O the loop waits on: starting
    /// an HTTP server, dialing a WebSocket, reading stdin.
    pub poll: bool,
    /// A desktop window showing a web page — `vilan-rt-webview` (`wry` +
    /// `tao`; F1 M2, native-objective.md D2/D2a). Reached by `std::window`:
    /// the emitted `main` then runs the program beside the platform's event
    /// loop. Outside the compiler's workspace, with its own lockfile, which
    /// the CLI seeds the generated project with.
    pub window: bool,
    /// A window drawn by the GPU — `vilan-rt-gfx` (`wgpu` + `winit` + its
    /// own renderer; native-ui.md P1). Reached by `std::gfx`: the emitted
    /// `main` then hands the main thread to the crate's host, which runs the
    /// program's loop inside the window system's (R8). Outside the
    /// compiler's workspace, with its own lockfile, which the CLI seeds the
    /// generated project with.
    pub gfx: bool,
}

impl OptionalCrates {
    /// The crate directories reached, in a fixed order.
    pub fn names(self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.sqlite {
            names.push("vilan-rt-sqlite");
        }
        if self.crypto {
            names.push("vilan-rt-crypto");
        }
        if self.signal {
            names.push("vilan-rt-signal");
        }
        if self.term {
            names.push("vilan-rt-term");
        }
        if self.image {
            names.push("vilan-rt-image");
        }
        if self.poll {
            names.push("vilan-rt-poll");
        }
        if self.window {
            names.push("vilan-rt-webview");
        }
        if self.gfx {
            names.push("vilan-rt-gfx");
        }
        names
    }
}

/// Emits `program` as a single Rust source file.
///
/// `Err` carries the construct S1a does not reach, located at the expression
/// that wrote it, in exactly the shape a compiler diagnostic takes — so
/// `vilan build --backend rust` reports an unsupported program the way it
/// reports any other refusal, rather than producing Rust that will not build.
///
/// F168: an instance declares the hidden context parameters its body names
/// ([`Emitter::instance_contexts`]), which is known once its body is walked.
/// A call reaching an instance still being walked (recursion) cannot wait for
/// that, so it ASSUMES — nothing in the first round, the previous round's
/// answer after — and the round is repeated when an assumption turns out
/// wrong. Each round's answers contain the last's (passing more arguments
/// only names more parameters), and every answer is bounded by the function's
/// own parameters, so the rounds climb to the LEAST consistent answer and
/// stop: a recursion that only hands a context to itself declares nothing,
/// and one that reads it declares it in the second round. A program whose
/// recursions carry no context, or carry one they read and no caller lacks,
/// is emitted once.
pub fn emit(program: &Program<'_>, options: &BuildOptions) -> Result<Emitted, Error> {
    let mut seed: HashMap<String, HashSet<Id>> = HashMap::default();
    loop {
        let mut emitter = Emitter::new(program);
        emitter.dbg_policy = options.dbg;
        emitter.context_seed = std::mem::take(&mut seed);
        match emitter.run()? {
            Round::Done(emitted) => return Ok(emitted),
            Round::Again(next) => seed = next,
        }
    }
}

/// The name `async fun main`'s body takes, since `fn main` cannot be `async`
/// and the executor has to be entered from a synchronous frame.
const ASYNC_MAIN_BODY: &str = "vilan_async_main";

/// The name `main`'s body takes in a program that reaches `std::window` (F1
/// M2): `main` itself is the one call that hands it to the desktop shell.
const WINDOW_PROGRAM_MAIN: &str = "vilan_program_main";

/// F122 (array-lengths.md Q12): a fixed array whose estimated size passes
/// this many BYTES keeps its `[T; N]` type and lives on the heap natively
/// (`vilan_rt::HeapArray`), where the JS backend's array lives at any length.
///
/// Measured on a debug build (the one `vilan run` makes), 8 MB main stack:
/// an inline array costs four to five copies of itself in the frame that
/// builds it (`[0; 400000]`, 1.6 MB, runs; `[0; 500000]`, 2 MB, overflows),
/// and a RECURSION pays that per frame. A function holding a local
/// `[i32; 256]` (1 KiB) recursed past 7000 frames natively, beyond node's own
/// limit for it (5000 ran, 7000 overflowed on JS); at `[i32; 512]` (2 KiB)
/// the native build overflowed at 5000 frames while JS answered. So 1 KiB is
/// where an inline array stops costing a program depth it has on JS: a pixel,
/// a matrix, a 256-entry table stay inline, and past it the copy a value pays
/// is a memcpy of over a kilobyte, beside which one allocation is small.
const HEAP_ARRAY_BYTES: usize = 1024;

/// The prelude every emitted program carries.
const PRELUDE: &str = "\
#![allow(unused_imports, unused_parens, unused_variables, unused_mut, unused_braces)]
#![allow(dead_code)]
#![allow(unreachable_patterns, non_camel_case_types, non_snake_case, clippy::all)]
use vilan_rt::Js as _;
use vilan_rt::Json as _;
use vilan_rt::Subscript as _;
";

mod dbg;

/// F56: every nominal declaration (struct or enum) with an `impl … with Drop`,
/// mapped to that impl's `drop` function (F97 emits it as the Rust `Drop`).
///
/// Read off `drop_method_checks`, which the analyzer fills with each impl's
/// `drop` function keyed on the RESOLVED std `Drop` entity — so a user's own
/// `trait Drop` never counts — and then off the impl blocks declaring those
/// functions, whose subject names the declaration. A generic resource
/// (`impl Guard<type T> with Drop`) is one declaration with one `drop`, so the
/// answer is per declaration, not per instantiation.
/// F153: the `let` bindings that are the subject of a `for .. in` driven by a
/// `next` member (`Program::for_each_next`) and whose declared type is a
/// `[resource]`. Read off the declared type, before any substitution: a
/// binding only a generic instance makes a resource is not in it, and its
/// loop keeps the move ([`Emitter::for_each_borrows_its_subject`]).
fn for_each_resource_subjects(program: &Program<'_>) -> HashSet<Id> {
    let mut subjects = HashSet::new();
    for for_each_id in program.for_each_next.keys() {
        let Some(Expr::ForEach(iterable, _, _)) = program.entity_map.get(for_each_id) else {
            continue;
        };
        let Some(Expr::Local(binding)) = program.entity_map.get(iterable) else {
            continue;
        };
        if program
            .variables
            .get(binding)
            .is_some_and(|variable| program.resource_types.contains(&variable.type_id))
        {
            subjects.insert(*binding);
        }
    }
    subjects
}

/// B722: every binding a destructuring pattern declares — a `let (a, b) =
/// ..` and a closure's tuple parameter `|(name, _)| ..` alike. The emitted
/// `let` takes its subject as a copy (`Expr::Destructure`'s arm), so each such
/// binding holds a VALUE natively ([`Emitter::local_holds_a_value`]).
fn destructured_bindings(program: &Program<'_>) -> HashSet<Id> {
    let mut bindings = Vec::new();
    for expr in program.entity_map.values() {
        if let Expr::Destructure(_, pattern) = expr {
            collect_pattern_bindings(pattern, &mut bindings);
        }
    }
    bindings.into_iter().collect()
}

fn drop_implementing_nominals(program: &Program<'_>) -> HashMap<Id, DropImpl> {
    let drop_functions: HashSet<Id> = program
        .drop_method_checks
        .iter()
        .map(|(function_id, _, _)| *function_id)
        .collect();
    let mut nominals = HashMap::default();
    if drop_functions.is_empty() {
        return nominals;
    }
    for implementation in &program.implementations {
        let Some(member) = implementation.declarations.get("drop") else {
            continue;
        };
        let function_id = match program.entity_map.get(member) {
            Some(Expr::Function(function_id)) => *function_id,
            _ => *member,
        };
        if !drop_functions.contains(&function_id) {
            continue;
        }
        match program.type_id_to_type_map.get(&implementation.subject) {
            Some(Type::Struct(id, _)) | Some(Type::Enum(id, _)) => {
                nominals.insert(
                    *id,
                    DropImpl {
                        function: function_id,
                        subject: implementation.subject,
                    },
                );
            }
            _ => {}
        }
    }
    nominals
}

/// F117: the members of every impl whose subject is a BARE trait, each with
/// that subject. Such an impl is a blanket over every type implementing the
/// trait (B567: the subject is the implicit binder the call binds to its
/// receiver), so a `Self` its members write is the receiver an instance is
/// minted for — which the analyzer types as the trait itself, and natively a
/// trait is no value.
fn bare_trait_impl_members(program: &Program<'_>) -> HashMap<Id, TypeId> {
    let mut members = HashMap::default();
    for implementation in &program.implementations {
        if !matches!(
            program.type_id_to_type_map.get(&implementation.subject),
            Some(Type::Trait(..))
        ) {
            continue;
        }
        for member in implementation.declarations.values() {
            let function_id = match program.entity_map.get(member) {
                Some(Expr::Function(function_id)) => *function_id,
                _ => *member,
            };
            members.insert(function_id, implementation.subject);
        }
    }
    members
}

/// A nominal's `Drop` impl: its `drop` function, and the impl's SUBJECT in
/// the impl's own generic terms (`Guard<T>` for `impl Guard<type T> with
/// Drop`), which binds the impl's binders from one instantiation's arguments
/// (F116).
#[derive(Clone, Copy)]
struct DropImpl {
    function: Id,
    subject: TypeId,
}

fn unsupported(what: &str, span: Span) -> Error {
    Error {
        trace: Vec::new(),
        note: None,
        span,
        msg: format!(
            "the `rust` backend does not emit {what} yet — this is F1's slice S1b, \
             whose scope is structs, enums, generics, `Option`/`Result`, `str`, `List`, \
             `Map`/`Set`, closures, `impl`s, traits, operators, `?`, `print`, `panic` and \
             the reactive cell. Build this program with `--backend js`."
        ),
    }
}

/// One link of a spine read through a `Shared` view (F62): a field, by its
/// subject and index, a tuple access, as the Rust path it renders to (`.1.0`
/// for a nested one — see [`Emitter::tuple_slot_path`]), or a subscript.
enum Step {
    Field(Id, usize),
    Slot(String),
    /// A subscript: the subscript expression and its index expression (F90).
    Index(Id, Id),
    /// A subscript through a struct key HELD in a value (B711 S1b): the key
    /// expression. A literal key's subscript is its field chain, a `Slot`.
    Key(Id),
}

/// The Rust field a native `Key<S, F>` carries its access in (B711 S1b, R11):
/// no vilan field, so no source can name it.
const KEY_ACCESS: &str = "__access";

/// One step of a `const` key's path, as [`const_key_steps`] reads it.
enum ConstKeyStep {
    /// A field (its index) or a variant's payload slot (the variant's index
    /// and the slot).
    Declared(usize, Option<usize>),
    /// B711 S3b: a list's or an array's position.
    Position(usize),
    /// B711 S3b: a map's entry, by its key's `Hash` (a JS primitive).
    Entry(vilan_core::interpreter::ConstValue),
}

/// The steps of a `const` key's path, out of `std::key`'s layout (`[[parts]]`,
/// each part `[owner, index, name, kind]`).
fn const_key_steps(items: &[vilan_core::interpreter::ConstValue]) -> Option<Vec<ConstKeyStep>> {
    use vilan_core::interpreter::ConstValue;
    let [ConstValue::Array(path)] = items else {
        return None;
    };
    let [ConstValue::Array(parts)] = path.as_slice() else {
        return None;
    };
    parts
        .iter()
        .map(|part| {
            let ConstValue::Array(step) = part else {
                return None;
            };
            let index = match step.get(1) {
                Some(ConstValue::Number(index)) if *index >= 0.0 => *index as usize,
                _ => return None,
            };
            // `StepKind`: `[0]` a field, `[1, position, width]` a variant's
            // payload slot (B711 S3a), `[2]` a position, `[3, hash]` an entry
            // (S3b).
            let slot = match step.get(3) {
                Some(ConstValue::Array(kind)) => match kind.as_slice() {
                    [ConstValue::Number(tag), ConstValue::Number(position), ..]
                        if *tag == 1.0 && *position >= 0.0 =>
                    {
                        Some(*position as usize)
                    }
                    [ConstValue::Number(tag)] if *tag == 2.0 => {
                        return Some(ConstKeyStep::Position(index));
                    }
                    [ConstValue::Number(tag), hash] if *tag == 3.0 => {
                        return Some(ConstKeyStep::Entry(hash.clone()));
                    }
                    _ => None,
                },
                _ => None,
            };
            Some(ConstKeyStep::Declared(index, slot))
        })
        .collect()
}

/// A `const` `Hash` — the JS primitive it is — as `vilan_rt::Hash`.
fn const_hash(value: &vilan_core::interpreter::ConstValue) -> Option<String> {
    use vilan_core::interpreter::ConstValue;
    Some(match value {
        ConstValue::Str(text) => format!("vilan_rt::Hash::Text(vilan_rt::str_new({text:?}))"),
        ConstValue::Number(number) => format!("vilan_rt::Hash::Number({number:?}f64)"),
        ConstValue::Bool(value) => format!("vilan_rt::Hash::Bool({value})"),
        ConstValue::Null => "vilan_rt::Hash::Null".to_string(),
        _ => return None,
    })
}

/// How many value steps `steps` holds so far: the next one's operand number.
fn steps_operands(steps: &[KeyLiteralStep]) -> usize {
    vilan_core::analyzer::key_operands(steps).count()
}

/// What a [`Step`] spine reads through: a `Shared` view call's cell, or a
/// boxed binding's capture cell (F103).
enum CellRoot {
    View(Id),
    Boxed(Id),
}

/// Where in the emitted file one reserved slot's text goes, and under what name.
struct Reserved {
    name: String,
    slot: usize,
}

/// F168: what one emitted instance declares of its function's hidden context
/// parameters ([`Emitter::instance_contexts`]).
struct InstanceContexts {
    /// The instance's structural key — the key [`Emitter::context_seed`] and
    /// the round's assumptions are written against, stable across rounds where
    /// a name's sequence number need not be.
    key: String,
    /// The hidden parameters the signature declares: those the walked body
    /// names. `None` while the body is being walked.
    declared: Option<HashSet<Id>>,
}

/// F168: how one round of [`Emitter::run`] ended.
enum Round {
    /// Every assumption the round made about an instance still being walked
    /// held: the program.
    Done(Emitted),
    /// One did not; the next round's seed (see [`emit`]).
    Again(HashMap<String, HashSet<Id>>),
}

struct Emitter<'a, 'src> {
    program: &'a Program<'src>,
    /// `dbg`'s generated printers (debugging.md S1, `dbg.rs`): by type key
    /// the printer's name, and the bodies, in generation order.
    printers: HashMap<String, String>,
    printer_bodies: Vec<String>,
    /// What `dbg(..)` does in this build (`[build] dbg`, debugging.md Q4).
    dbg_policy: vilan_core::options::DbgPolicy,
    /// Function bodies, keyed by the slot reserved for them — so the emitted
    /// order is discovery order and a body written during a nested walk cannot
    /// reorder the file.
    functions: BTreeMap<usize, String>,
    /// Instances emitted or in progress, keyed by (function, the structural keys
    /// of the concrete types its generic parameters are bound to). An empty key
    /// list is the non-generic case, which keeps its plain `{name}_{id}`.
    ///
    /// The memo is written BEFORE the body is walked, exactly as the JS
    /// emitter's is — a self-recursive body has to be able to call itself.
    instances: HashMap<(Id, Vec<String>), Reserved>,
    /// Trait DEFAULT bodies, specialized per concrete receiver type: (default,
    /// that type's structural key). Keyed separately from [`Self::instances`]
    /// because what varies is `Self`, not a written generic parameter.
    default_instances: HashMap<(Id, String), Reserved>,
    /// F168: per instance, by its Rust name, which of its function's hidden
    /// context parameters its signature DECLARES — the ones its body names.
    ///
    /// The context pass mints a hidden parameter per FUNCTION, when any
    /// candidate of any dispatch inside it reads the context; an instance is
    /// a function at one binding, whose dispatches are resolved. One that
    /// selects only candidates reading nothing (`MaybeSignal`'s static arm,
    /// through `fun shown<V: MaybeSignal<str>>`) hands the parameter to no
    /// callee that takes it and reads it nowhere, so its body never names it
    /// and its signature does not declare it; a call to it passes only what
    /// it declares. That is what lets a caller with no owner call it: the
    /// checker accepted the call per entry (B737), JavaScript passes
    /// `undefined`, and natively there is nothing to pass.
    instance_contexts: HashMap<String, InstanceContexts>,
    /// F168: the hidden context parameters named while walking the current
    /// body ([`Self::binding_name`] records them; [`Self::function_body`]
    /// scopes the set per instance and a closure literal per body).
    referenced_hidden: std::cell::RefCell<HashSet<Id>>,
    /// F168: what this round assumes an instance STILL BEING WALKED declares
    /// (a recursive call reaches its own instance, or one up its chain), by
    /// structural key: the previous round's answer, and nothing in the first.
    context_seed: HashMap<String, HashSet<Id>>,
    /// F168: every such assumption this round made — (instance key, hidden
    /// parameter, whether it was assumed declared) — checked against the
    /// instance's own answer once the program is walked.
    context_assumptions: Vec<(String, Id, bool)>,
    /// F131: the binding each instance a DISPATCHED call reached was minted
    /// under ([`Self::dispatch_to_member`]), by instance name — what the
    /// call's arguments are positioned against, as a direct call's are.
    dispatched_bindings: HashMap<String, HashMap<TypeId, TypeId>>,
    /// Nominal type declarations, keyed by (declaration, its concrete
    /// arguments). `Pair<i32>` and `Pair<str>` are two Rust structs.
    types: BTreeMap<usize, String>,
    /// B711 S1b: each distinct key literal's value, to the function that
    /// copies it out of its `thread_local!` ([`Emitter::key_literal`]).
    key_literals: HashMap<String, String>,
    /// B711 S2b: the KEY parameter of every `[field_syntax]` method — a value
    /// in vilan that this backend receives by reference, as it does a bare
    /// `self` ([`Emitter::receiving_form`]): the door only reads its key, and
    /// a field-syntax read hands it a literal, which is then lent from its
    /// `thread_local!` instead of copied ([`Emitter::key_literal`]).
    door_keys: HashSet<Id>,
    type_instances: HashMap<(Id, Vec<String>), Reserved>,
    /// The next reserved slot. Functions and types number independently
    /// (they are two sections of the file).
    next_function_slot: usize,
    next_type_slot: usize,
    /// The generic binding in force while a body is walked: generic constraint
    /// id -> the type it is bound to. [`Emitter::concrete`] follows it.
    current_substitution: HashMap<TypeId, TypeId>,
    /// Types this emitter MINTED (F82): a declared type with some of its
    /// parameters replaced structurally — a field's `Maybe<V>` read under a
    /// literal's own instantiation, `Maybe<str>`, which the analyzer never
    /// interned. Keyed by ids counted DOWN from `u32::MAX`, so they cannot
    /// meet the program's, and read through [`Emitter::type_entry`] beside the
    /// program's table. See [`Emitter::substituted`].
    minted_types: HashMap<TypeId, Type>,
    /// The concrete type a trait default is being specialized for, so a
    /// `self.method()` inside it re-dispatches there (the JS emitter's
    /// `current_self_type`).
    current_self_type: Option<TypeId>,
    /// The trait whose default is being specialized, plus its supertraits.
    ///
    /// Inside a default body `self` is typed as the TRAIT, not as the type the
    /// default is being specialized for — so `fun shout(self): str {
    /// self.describe() + "!" }` asks this emitter to render a parameter of
    /// trait type, which natively is nothing. The set is what makes the
    /// rewrite to `current_self_type` narrow: only the traits this body's
    /// `Self` actually satisfies are rewritten, so a genuinely trait-typed
    /// value elsewhere keeps its refusal rather than quietly becoming `Self`.
    current_self_traits: HashSet<Id>,
    /// Whether the function being emitted hands back a VIEW (`borrows`). Its
    /// return positions then pass the loan on instead of copying out of it —
    /// `fun same(x: &mut i32): &mut i32 { x }` returns `x`, and rule 1's copy
    /// there is a type error, not a copy.
    current_returns_view: bool,
    /// The type the position an expression is being emitted INTO declares, when
    /// that position declares one — a binding's annotation, a call argument's
    /// parameter, a struct field, a `ret`'s return type.
    ///
    /// It exists for one job the JS emitter has no use for: a generic variant
    /// CONSTRUCTOR records an open type at its own site (`Tree::Leaf(7)` is
    /// `Tree<any>` until the annotation beside it closes the hole), and a Rust
    /// enum cannot be minted over a hole. Consulted ONLY where the recorded
    /// type is not grounded, and only when it names the same declaration, so it
    /// can narrow an answer and never change one.
    expected_type: Option<TypeId>,
    /// The CALLEE's substitution while a direct call's arguments are rendered,
    /// so an argument's position is its parameter's type under the binding
    /// the call makes (`Signal::new(Map::new())`: the argument's position is
    /// `T`, which the CALL binds to `Map<str, i32>`). Consulted only to compute
    /// that expectation — never while the argument itself is walked, where the
    /// caller's substitution is the one in force.
    argument_substitution: Option<HashMap<TypeId, TypeId>>,
    /// B605: the CALLEE's binding while one argument's own erasure into its
    /// parameter's `dyn` type is built — the coercion's recorded trait
    /// arguments are the parameter's (`dyn Source<Option<P>>` for `pipe_of`'s
    /// `value`), which only the call's binding closes. Set around the
    /// argument's value and read by [`Emitter::erase_into_object`] for that
    /// argument's id alone.
    erasing_argument: Option<(Id, HashMap<TypeId, TypeId>)>,
    /// How deep [`Emitter::pattern`] is inside a variant's payload or a tuple,
    /// and the guards a `match` leg collects from the string literals it finds
    /// there. A `str` literal at the TOP of a leg is matched against the
    /// subject read as `&str`; one NESTED in a payload (`Some("api")` over an
    /// `Option<str>`) cannot be — the payload is an `Rc<str>` — so it binds a
    /// name and the leg gains `if &*name == "api"`. `None` outside a `match`,
    /// where there is no guard to carry it and the pattern is refused by name.
    pattern_nesting: usize,
    literal_guards: Option<Vec<String>>,
    /// R3: the bindings boxed into a counted cell, and why they had to be.
    /// Computed over EVERY closure the program loaded, std's unreached ones
    /// included — it is a lookup the walk consults, not a measurement.
    boxed: HashSet<Id>,
    /// The subset of [`Emitter::boxed`] whose declaration this walk actually
    /// EMITTED as a `vilan_rt::Captured` — R3's measurement. The two differ by
    /// every mutably-captured binding in a function the program never reaches:
    /// A108 gave `json_codec` and `binary_codec` one each, and a program that
    /// merely loads `std::json` would otherwise report two boxes its binary
    /// does not contain.
    boxed_emitted: HashSet<Id>,
    /// B724: the VIEW parameters some closure captures — the subset of
    /// [`Emitter::boxed`] whose cell is filled from the caller's place on
    /// entry, a `&mut` one's written back to it on every exit
    /// ([`Emitter::compute_captured_view_parameters`]).
    captured_views: HashMap<Id, Convention>,
    /// F124: how each LOAN GROUP that holds an alias (`let c = b;` over a view
    /// `b`) is lowered — see [`Emitter::compute_loan_groups`].
    loans: LoanPlan,
    /// Every module-level binding in the world, lowered to a `thread_local!`.
    module_bindings: HashSet<Id>,
    /// The module-level bindings this program actually READ, in reach order,
    /// with the `thread_local!` block each lowered to.
    module_binding_cells: BTreeMap<u32, String>,
    /// Module-level bindings whose cell is being built, so a binding whose
    /// initializer reads another one does not recurse forever.
    module_bindings_started: HashSet<Id>,
    /// B105: expression ids standing for a temp the compound-assignment hoist
    /// declared ahead of the write. Live only while one assignment is rendered.
    hoisted: HashMap<Id, String>,
    /// Whether this emit is a HOST CENSUS rather than a build (see
    /// [`Emitted::host_gaps`]).
    census: bool,
    /// The host surface a census emit reached, deduplicated and ordered.
    host_gaps: std::collections::BTreeSet<String>,
    /// `is`-test captures currently bound by an enclosing `if let` — the only
    /// scope in which a capture has a native name at all (it has no `variables`
    /// record; the JS emitter substitutes the payload accessor instead).
    is_captures: HashSet<Id>,
    /// J6: the name of the function whose body is being walked — a spawn's
    /// ORIGIN, which is what the unobserved-failure report names. The JS
    /// emitter keeps the same thing under the same name.
    current_origin: Option<&'src str>,
    /// Whether the value being emitted initializes a binding that HOLDS a view
    /// (F20) — `let v = &mut n;`, `let items = holder.items_view();`.
    ///
    /// Such a binding is the one value position that wants the REFERENCE rather
    /// than what it points at: the type system has no reference form, so the
    /// binding's recorded type is its pointee's and only the initializer's own
    /// shape says otherwise. Without this, B109's read-through copy fired here
    /// too and `let v = &mut n` bound an `i32`.
    declaring_a_view: bool,
    /// Whether the position whose TYPE is being rendered, or whose VALUE is
    /// being emitted, is a DECLARED-async closure one (F20).
    ///
    /// Asyncness is not part of `Type::Closure` — the analyzer records it per
    /// SITE (`async_fields`, `async_values`, `async_returning`), because
    /// `async |T| U` and `|T| U` are the same TYPE with different call
    /// obligations. Natively they are two different types: an async closure
    /// answers a future, so it is `Rc<dyn Fn(T) -> Boxed<U>>` and a literal
    /// landing there is `pin_future(async move { .. })`.
    ///
    /// A flag rather than a parameter on `rust_type` because the three sites
    /// that know (a struct field, a parameter, a return type) are far from the
    /// one arm that needs it; it is cleared as soon as that arm reads it, so
    /// only the OUTERMOST closure of a position is affected.
    expects_async: bool,
    /// Whether the VALUE position being emitted is a declared-async closure one
    /// — the twin of [`Emitter::expects_async`] on the value side, so a SYNC
    /// closure literal landing in an `async |T| U` field or parameter is wrapped
    /// into a future rather than handed over with the wrong type.
    /// `Server::builder()`'s default handler is the shape.
    expects_async_value: bool,
    /// Set while a call's arguments are rendered for a caller that renders
    /// its receiver itself ([`Emitter::object_call`]): no argument is taken
    /// as a cell VIEW there (F49), since the receiver's text is discarded.
    no_cell_views: bool,
    /// The DECLARED return type of the function being emitted, threaded to its
    /// return positions so a generic aggregate built there instantiates at the
    /// signature's arguments rather than at the ones its own site recorded.
    ///
    /// The signature is what the body has to satisfy; a literal's own record
    /// can be open (`Taken<Self, T>` inside a trait default) and a Rust struct
    /// cannot be minted over a hole. Consulted only where the recorded
    /// arguments are NOT grounded and only when the two name the same
    /// declaration, which is `Emitter::expected_type`'s standing rule.
    current_return_type: Option<TypeId>,
    /// Whether this program reached `std::db` (F18 slice 2, Order 39's R1).
    ///
    /// SQLite is the one runtime surface with a crates.io dependency, so it is
    /// a crate of its own and the emitted cargo project names it only when the
    /// program needs it — a program that does not pays neither the lockfile
    /// entry nor the C compile of SQLite's amalgamation. The flag is set where
    /// one of the three host TYPES is rendered, which is the narrowest point
    /// every reach passes through: a binding takes or answers one.
    reaches_sqlite: bool,
    /// Whether this program reached `vilan-rt-crypto` (F40, RULED (a)): OS
    /// randomness, SHA-384/512, HMAC or PBKDF2. Set by
    /// [`Emitter::crypto_host_binding`] and by rendering a node `Buffer`'s type
    /// — the two places a program's text can name that crate.
    reaches_crypto: bool,
    /// Whether this program starts an HTTP server, and so links
    /// `vilan-rt-signal` (F45): the emitted `main` installs the termination
    /// handler that stops its servers gracefully. Set where `createServer` is
    /// lowered, the one door every server passes through.
    reaches_signal: bool,
    /// Whether this program reaches `process::keys()` and so links
    /// `vilan-rt-term` (A173 S2) for raw mode. Set where `__term_enter` and
    /// `__term_leave` are lowered — the two doors the terminal mode has.
    reaches_term: bool,
    /// Whether this program reaches `std::image` and so links
    /// `vilan-rt-image` (M185). Set where one of the nine `__image_*` host
    /// helpers is lowered and where `std::image::Image` is rendered — every
    /// reach passes through one or the other.
    reaches_image: bool,
    /// Whether this program does I/O the event loop waits on, and so links
    /// `vilan-rt-poll` (F160): the emitted `main` installs the readiness wait
    /// before its body runs. Set where `createServer`, `new WebSocket`,
    /// `__stdin_line` and `__stdin_bytes` are lowered — the doors every
    /// `IoSource` the runtime registers is reached through.
    reaches_poll: bool,
    /// Whether this program reaches `std::window` (F1 M2), and so links
    /// `vilan-rt-webview`: the emitted `main` becomes `vilan_program_main`,
    /// and `main` hands it to `vilan_rt_webview::run`, which keeps the main
    /// thread for the platform's event loop. Set where `__window_open` and
    /// `__window_close` are lowered.
    reaches_window: bool,
    /// Whether this program reaches `std::gfx` (native-ui.md P1), and so
    /// links `vilan-rt-gfx`: the emitted `main` installs its host first and
    /// runs the program's loop through the host's `run_pending` / `block_on`
    /// (R8). Set where an `__gfx_*` extern is lowered, and by a reference to
    /// one of the two host values `std::gfx` declares.
    reaches_gfx: bool,
    /// Whether the function being emitted DECLARES an `async |T| U` return
    /// type (J2's `async_returning`) — so the closure literal it hands back is
    /// a future-answering one.
    ///
    /// [`Emitter::expects_async`] is the same fact on the TYPE side and was
    /// already read; the value side was not, so `fold_service_requests` —
    /// `std::rpc::server`'s fold, which every `Server::builder()` reaches —
    /// returned a closure whose body calls an `async` one and was refused as an
    /// adapted instance. It is not one: the position DECLARES the asyncness,
    /// which is precisely the case F20 lifted the refusal for at a field and at
    /// an argument.
    ///
    /// Saved and restored around a nested body, because a synchronous closure
    /// inside such a function still returns a value.
    returns_an_async_closure: bool,
    /// The bindings each enclosing closure CAPTURES, innermost last (F20).
    ///
    /// A `move` closure owns its captures, so a body that hands one on by value
    /// moves out of the closure — which makes it `FnOnce`, and no closure-typed
    /// position natively takes one: every closure type is `Rc<dyn Fn>` (F16).
    /// JavaScript never had to ask, because a capture there is a binding two
    /// frames share. So a read of a captured binding in a VALUE position copies,
    /// which is rule 1's answer anyway — the analyzer's own `clone_sites` elides
    /// it at a LAST use, and a last use inside a closure body is not a last use
    /// of the capture.
    closure_captures: Vec<HashSet<Id>>,
    /// F21: whether the TYPE being rendered is an `Option` whose payload is a
    /// VIEW, and whether that view is writable.
    ///
    /// The type system has no reference form — a payload's type is its
    /// pointee's and viewness is recorded beside it — so `Option<&mut i32>` and
    /// `Option<i32>` are one type id and only the position says which. A flag
    /// rather than a parameter for the same reason
    /// [`Emitter::expects_async`] is one: the site that knows (a signature's
    /// return position) is far from the arm that needs it, and it is TAKEN by
    /// that arm so only the outermost `Option` of a position is affected.
    expects_payload_view: Option<bool>,
    /// F21: whether the expression being rendered is a `match` SUBJECT — the
    /// one position an `Option` with a view payload is carried through today.
    /// Taken by the call arm that reads it, so only the outermost call of the
    /// subject is affected.
    matching_the_subject: bool,
    /// F99: set while a by-value or `&` argument that IS a call handing back
    /// an `Option<&T>` is rendered — the position consumes the option at
    /// once, so its payload is read out (a copy, rule 1's) and the option
    /// arrives at the pointee type every generic over it is monomorphised at.
    copying_a_payload_view: bool,
    /// B721: the declared parameter types of the host binding whose arguments
    /// are being rendered, so [`Self::value_argument`] can hand an `any`
    /// position down to its argument (`run_guarded(recorder, [step.name,
    /// now().millis])` in std's own `migrate`, whose list literal had no
    /// position to wrap its elements at).
    host_parameter_types: Vec<TypeId>,
    /// F22 (async-polymorphism.md A.1): the ADAPTED INSTANCE being emitted —
    /// which of the callee's closure parameters arrive async at this instance,
    /// and the emission decisions the analyzer already made for that pairing.
    ///
    /// This emitter monomorphises on TYPES, and asyncness is not one: a callee
    /// handed an async closure at one call site and a synchronous one at
    /// another is two functions natively, exactly as it is two on the JS
    /// backend. The bits are independent of the type substitution, so one
    /// `AdaptedInstance` serves every type instantiation and the instance key
    /// carries both.
    current_adapted_bits: Vec<Id>,
    current_instance: Option<AdaptedInstance>,
    /// F31: the READS that are their binding's last use in the body they sit
    /// in, so the conservative copy [`Emitter::copy_a_consumed_place_read`]
    /// takes can be downgraded to a move.
    ///
    /// The JS emitter gets this from the analyzer (`clone_sites`' rule-2
    /// elision, `lifetimes.md` §6); the positions this backend copies at are
    /// the ones rule 1's marking never reached, so the answer is computed here
    /// over the SAME bodies the emitter walks.
    last_uses: HashSet<Id>,
    /// F153: the `let` bindings a `for x in <binding>` walks whose declared
    /// type is a `[resource]` — the loop LOANS such a binding (the analyzer
    /// drops it after the loop), so it is borrowed `&mut` and its `let` is
    /// emitted `mut`. See [`Emitter::for_each_borrows_its_subject`].
    for_each_resource_subjects: HashSet<Id>,
    /// B722: the bindings a destructuring pattern declares — see
    /// [`destructured_bindings`].
    destructured_bindings: HashSet<Id>,
    /// M199: the captures of a pattern whose subject this emitter BORROWS
    /// out of a `Shared` cell ([`Emitter::borrowed_cell_subject`]): each is a
    /// `&T` into the cell's storage natively while it is a `T` in vilan, read
    /// as a loaned `self` is (a value read copies out of it).
    borrowed_captures: HashSet<Id>,
    /// B725: the function whose body is being emitted (the innermost
    /// instance), for [`Emitter::calls_back_into_itself`].
    current_function: Option<Id>,
    /// B725: per function, every function its body reaches through the call
    /// graph — memoized, since each awaited call asks.
    reachable_functions: HashMap<Id, HashSet<Id>>,
    /// F37: the FIELD reads (`record.live`) that are their field path's last
    /// use — [`Emitter::compute_liveness`]'s path-aware half.
    last_field_uses: HashSet<Id>,
    /// The function bodies whose liveness has been computed, so a function
    /// emitted at three instantiations is walked once. Keyed on the
    /// FUNCTION, because the expression ids under it are the same at every
    /// instantiation.
    liveness_walked: HashSet<Id>,
    /// F31's census, the native twin of `copy-elision-census.tsv`: how many
    /// consumed place reads this emit COPIED and how many it moved.
    copies_taken: usize,
    copies_elided: usize,
    /// F50's column: the capture-prelude copies — see [`Emitted::capture_copies`].
    capture_copies: usize,
    /// M199's columns — see [`Emitted::cell_read_copies`].
    cell_read_copies: usize,
    cell_read_borrows: usize,
    /// A124 R3: the Rust trait each OBJECT type lowers to — one per vilan trait
    /// at its concrete arguments (`dyn Source<i32>` and `dyn Source<str>` are
    /// two), keyed like a nominal instance. See [`Emitter::ensure_object_trait`].
    object_traits: HashMap<(Id, Vec<String>), ObjectTrait>,
    /// The `impl ObjectX for Concrete` blocks already written, by the object
    /// trait's name and the RENDERED concrete type — rendered, because two
    /// vilan types that lower to one Rust type must share one impl.
    object_impls: HashSet<(String, String)>,
    /// F56: the nominal declarations (struct or enum) that implement std's
    /// `Drop`, each with its `drop` impl. F97: one is emitted with a Rust
    /// `Drop` impl calling it; F116: a GENERIC one calls the `drop` instance
    /// its instantiation binds. See [`drop_implementing_nominals`].
    drop_nominals: HashMap<Id, DropImpl>,
    /// F117: each member of an impl whose subject is a BARE trait
    /// (`impl Iterator<type T> with Again<T>`), with that subject. See
    /// [`bare_trait_impl_members`].
    bare_trait_members: HashMap<Id, TypeId>,
    /// The call expression an intrinsic is being emitted for, set by
    /// [`Self::call_expression`] at its dispatch and taken by
    /// [`Self::emit_intrinsic`] before anything else is walked: `std::tuple`'s
    /// `get` reads the type its call answers (F118).
    intrinsic_call: Option<Id>,
    /// F118: the jump targets of the `for` bodies being walked, innermost
    /// last — `None` for a real Rust loop, the walk's and the slot's labels
    /// for a `for` over a tuple, which is UNROLLED and has no loop for an
    /// unlabeled `break`/`continue` to reach.
    loop_jumps: Vec<Option<(String, String)>>,
    /// A counter naming each unrolled tuple walk's labels apart.
    tuple_walks: usize,
}

/// B711 S2b: the key parameter of each `[field_syntax]` method
/// ([`Emitter::door_keys`]).
fn door_keys(program: &Program<'_>) -> HashSet<Id> {
    let surface = program.field_syntax();
    program
        .field_syntax_methods
        .iter()
        .filter_map(|(_, member)| surface.function_of(*member))
        .filter_map(|function| program.functions.get(&function))
        .filter_map(|function| function.parameters.get(1).copied())
        .collect()
}

/// One object type's Rust trait: its name and its slots, each slot's
/// signature rendered ONCE, at the object's own arguments, so an impl written
/// later — under another body's substitution — repeats it verbatim.
#[derive(Clone)]
struct ObjectTrait {
    name: String,
    slots: Vec<ObjectSlot>,
    /// S1b: the method printing the erased value for `dbg`, in a program
    /// that prints one — named clear of every slot.
    show: Option<String>,
}

#[derive(Clone)]
struct ObjectSlot {
    /// The vilan member's name, which is also the slot method's.
    member: String,
    /// The member as the trait (or the supertrait that declares it) declares
    /// it — whose parameters' conventions a call through the object renders
    /// its arguments against.
    declaration: Id,
    /// `fn get(&self, observer: T) -> R`, without the trailing `;` or body.
    signature: String,
    /// The non-receiver parameters' names, in order — what an impl forwards.
    forwarded: Vec<String>,
    /// B470: the declaration takes `own self`, so the slot CONSUMES the
    /// object — `self: Rc<Self>` — and hands the value on unshared when the
    /// pointer is the only one (a `[resource]` object always is), rather than
    /// copying it out from behind a borrow.
    consumes: bool,
}

/// F31's walk state: where each binding was declared, and the last read of it
/// that is a candidate for a move.
#[derive(Clone, Default)]
struct Liveness {
    /// The region depth a binding was declared at. A read deeper than that is
    /// inside a loop, a closure or a spawn RELATIVE to the declaration, so it
    /// may run more than once for one declaration and is never a last use;
    /// a binding the loop body itself declares is fresh on every iteration and
    /// elides at its last use, which is the distinction a lexical
    /// "inside a loop" set cannot make (`lifetimes.md` §6 makes the same one).
    declared_at: HashMap<Id, usize>,
    /// The candidate reads per binding: the latest read that may move, or
    /// nothing once a read that may repeat has been seen. Overwritten by every
    /// later read, so what survives the walk is the last one — and after a
    /// BRANCH it may be several, one per exclusive path that read the binding
    /// (F37), each of which is its path's last use.
    candidate: HashMap<Id, Vec<Id>>,
    /// The bindings read since the enclosing branch forked — what tells a
    /// merge which arms have a read of their own that supersedes the reads
    /// before the fork.
    touched: HashSet<Id>,
    /// Every read that sits at the top of a FIELD spine rooted at a binding
    /// (`record.live`, `a.b.c`), in walk order: the read, the root binding, the
    /// field path, and whether it may move (not deeper than the declaration).
    /// Kept beside `candidate` so a field read can be judged against the
    /// binding's later reads by PATH (F37): `subscriber.id` then
    /// `subscriber.live` touch disjoint fields, and each is its field's last
    /// use though neither is the binding's.
    field_reads: Vec<FieldRead>,
    /// For each binding, every read in walk order as (sequence, path): a whole
    /// read has the empty path. What a field read is judged against.
    reads: HashMap<Id, Vec<(usize, Vec<usize>)>>,
    /// The next read's sequence number.
    sequence: usize,
}

/// One read at the top of a field spine — see [`Liveness::field_reads`].
#[derive(Clone)]
struct FieldRead {
    read: Id,
    root: Id,
    path: Vec<usize>,
    sequence: usize,
    movable: bool,
}

impl<'a, 'src> Emitter<'a, 'src> {
    fn new(program: &'a Program<'src>) -> Self {
        Emitter {
            program,
            printers: HashMap::default(),
            printer_bodies: Vec::new(),
            dbg_policy: vilan_core::options::DbgPolicy::Keep,
            functions: BTreeMap::new(),
            instances: HashMap::default(),
            default_instances: HashMap::default(),
            instance_contexts: HashMap::default(),
            referenced_hidden: std::cell::RefCell::new(HashSet::new()),
            context_seed: HashMap::default(),
            context_assumptions: Vec::new(),
            dispatched_bindings: HashMap::default(),
            types: BTreeMap::new(),
            key_literals: HashMap::default(),
            door_keys: door_keys(program),
            type_instances: HashMap::default(),
            next_function_slot: 0,
            next_type_slot: 0,
            current_substitution: HashMap::default(),
            minted_types: HashMap::default(),
            current_self_type: None,
            current_self_traits: HashSet::new(),
            current_returns_view: false,
            expected_type: None,
            argument_substitution: None,
            erasing_argument: None,
            pattern_nesting: 0,
            literal_guards: None,
            boxed: HashSet::new(),
            boxed_emitted: HashSet::new(),
            captured_views: HashMap::default(),
            loans: LoanPlan::default(),
            module_bindings: HashSet::new(),
            module_binding_cells: BTreeMap::new(),
            module_bindings_started: HashSet::new(),
            hoisted: HashMap::default(),
            is_captures: HashSet::new(),
            census: std::env::var_os("VILAN_NATIVE_HOST_CENSUS").is_some(),
            host_gaps: std::collections::BTreeSet::new(),
            current_origin: None,
            declaring_a_view: false,
            expects_async: false,
            expects_async_value: false,
            no_cell_views: false,
            current_return_type: None,
            reaches_sqlite: false,
            reaches_crypto: false,
            reaches_signal: false,
            reaches_term: false,
            reaches_image: false,
            reaches_poll: false,
            reaches_window: false,
            reaches_gfx: false,
            returns_an_async_closure: false,
            closure_captures: Vec::new(),
            expects_payload_view: None,
            matching_the_subject: false,
            copying_a_payload_view: false,
            host_parameter_types: Vec::new(),
            current_adapted_bits: Vec::new(),
            current_instance: None,
            last_uses: HashSet::new(),
            for_each_resource_subjects: for_each_resource_subjects(program),
            destructured_bindings: destructured_bindings(program),
            borrowed_captures: HashSet::new(),
            current_function: None,
            reachable_functions: HashMap::default(),
            last_field_uses: HashSet::new(),
            liveness_walked: HashSet::new(),
            copies_taken: 0,
            copies_elided: 0,
            capture_copies: 0,
            cell_read_copies: 0,
            cell_read_borrows: 0,
            object_traits: HashMap::default(),
            object_impls: HashSet::new(),
            drop_nominals: drop_implementing_nominals(program),
            bare_trait_members: bare_trait_impl_members(program),
            intrinsic_call: None,
            loop_jumps: Vec::new(),
            tuple_walks: 0,
        }
    }

    fn run(mut self) -> Result<Round, Error> {
        let global_scope = self
            .program
            .scopes
            .get(&self.program.global_scope_id)
            .ok_or_else(|| unsupported("a program with no global scope", Span::new((), 0..0)))?;
        let main_id = *global_scope
            .name_to_id_map
            .get("main")
            .filter(|id| self.program.functions.contains_key(*id))
            .ok_or_else(|| Error {
                trace: Vec::new(),
                note: None,
                msg: "Cannot execute program without a main function".to_string(),
                span: Span::new((), 0..0),
            })?;

        // A module-level binding is a `static` with a constructor. It is
        // lowered where one is READ, not where one exists: std declares several
        // (`PI`, the reactive turn's registers) and a program reaching none of
        // them must carry none of them.
        self.module_bindings = self.program.module_level_bindings().into_iter().collect();
        self.compute_boxed_bindings();
        self.compute_loan_groups();

        let main = self.ensure_function(main_id, &HashMap::default())?;
        let mut main_body = self
            .functions
            .remove(&main.slot)
            .expect("main was just emitted");
        // F45: a program that starts an HTTP server routes the termination
        // signals to the runtime's graceful stop before its body runs. Known
        // only now — `main` has been walked, and everything it reaches.
        if self.reaches_signal {
            main_body = main_body.replacen(
                "fn main() {\n",
                "fn main() {\n    vilan_rt_signal::install();\n",
                1,
            );
        }
        // F160: a program whose loop waits on I/O waits for READINESS, not on
        // the runtime's 1 ms tick — installed before anything can register a
        // source.
        if self.reaches_poll {
            main_body = main_body.replacen(
                "fn main() {\n",
                "fn main() {\n    vilan_rt_poll::install();\n",
                1,
            );
        }

        // native-ui.md P1 (R8): a program that reaches `std::gfx` runs its
        // loop INSIDE the window system's, on the main thread: the host is
        // installed before anything else (it opens the window system's loop
        // and makes the executor a hosted one woken through it), and the
        // owned loop's entry is the host's. Known only now, as every reach.
        if self.reaches_gfx {
            main_body = self.hand_main_to_the_gfx_host(main_body)?;
        }

        // F1 M2: a program with a window gives the main thread to the
        // platform's event loop (macOS requires it; GTK and Windows bind a
        // window to the thread that made it) and runs on a second thread —
        // the installs above included, so its loop's bell and its signal
        // handler are the program's. Last, so the installs are inside.
        if self.reaches_window {
            main_body = main_body.replacen(
                "fn main() {\n",
                &format!("fn main() {{\n    vilan_rt_webview::run({WINDOW_PROGRAM_MAIN});\n}}\n\nfn {WINDOW_PROGRAM_MAIN}() {{\n"),
                1,
            );
        }

        // F168: every assumption this round made about an instance still
        // being walked, against the instance's own answer. One that did not
        // hold makes this round's text wrong where it was made, so the
        // program is walked again on the answers (see [`emit`]).
        if let Some(next) = self.next_context_seed()? {
            return Ok(Round::Again(next));
        }

        let mut source = String::from(PRELUDE);
        // B711 S1c: a tuple key's place is a method (`t.tuple_ref::<U>(k)`),
        // so a view of a tuple reaches its element through the view, not
        // through a borrow of the binding holding it.
        if !self.program.tuple_key_subscripts.is_empty() {
            source.push_str("use vilan_rt::TupleKeyed as _;\n");
        }
        for declaration in self.types.values() {
            source.push('\n');
            source.push_str(declaration);
        }
        for cell in self.module_binding_cells.values() {
            source.push('\n');
            source.push_str(cell);
        }
        for body in self.functions.values() {
            source.push('\n');
            source.push_str(body);
        }
        for printer in &self.printer_bodies {
            source.push('\n');
            source.push_str(printer);
        }
        source.push('\n');
        source.push_str(&main_body);
        Ok(Round::Done(Emitted {
            source,
            host_gaps: self.host_gaps.iter().cloned().collect(),
            optional_crates: OptionalCrates {
                sqlite: self.reaches_sqlite,
                crypto: self.reaches_crypto,
                signal: self.reaches_signal,
                term: self.reaches_term,
                image: self.reaches_image,
                poll: self.reaches_poll,
                window: self.reaches_window,
                gfx: self.reaches_gfx,
            },
            boxed_bindings: self.boxed_emitted.len(),
            consumed_copies: self.copies_taken,
            consumed_copies_elided: self.copies_elided,
            capture_copies: self.capture_copies,
            cell_read_copies: self.cell_read_copies,
            cell_read_borrows: self.cell_read_borrows,
        }))
    }

    /// F168: `None` when every assumption this round made about an instance
    /// still being walked matches what the instance declared; otherwise the
    /// next round's seed — this round's answers, joined with the seed it ran
    /// on, so the rounds only ever climb.
    ///
    /// Climbing is what bounds the loop in [`emit`]: an answer is a subset of
    /// its function's hidden parameters, so a round that changes no answer
    /// while an assumption fails would loop forever — an emitter defect
    /// (the round's answers are a function of its seed), refused by name
    /// rather than spun on.
    fn next_context_seed(&self) -> Result<Option<HashMap<String, HashSet<Id>>>, Error> {
        let answers: HashMap<&str, &HashSet<Id>> = self
            .instance_contexts
            .values()
            .filter_map(|instance| {
                instance
                    .declared
                    .as_ref()
                    .map(|declared| (instance.key.as_str(), declared))
            })
            .collect();
        // An instance with no answer never finished its body — only a census
        // walk discards an error and goes on, and its text is thrown away — so
        // nothing was written against the assumption that could be wrong.
        let held = self
            .context_assumptions
            .iter()
            .all(|(key, parameter, assumed)| {
                answers
                    .get(key.as_str())
                    .is_none_or(|declared| declared.contains(parameter) == *assumed)
            });
        if held {
            return Ok(None);
        }
        let mut next = self.context_seed.clone();
        let mut climbed = false;
        for (key, declared) in answers {
            let entry = next.entry(key.to_string()).or_default();
            for parameter in declared {
                climbed |= entry.insert(*parameter);
            }
        }
        if !climbed {
            return Err(unsupported(
                "a recursion whose context parameters do not settle (an emitter defect: F168)",
                Span::new((), 0..0),
            ));
        }
        Ok(Some(next))
    }

    /// R3, as ruled: v1 boxes EVERY mutably-captured binding into a counted
    /// cell (`Rc<RefCell<_>>`), and the count over the exit corpus is the
    /// measurement C15's by-value capture optimisation has to beat.
    ///
    /// Spec §6.9 is why there is no choice here: a closure captures the
    /// BINDING, not the value, so a `mut` local a closure reads is a place two
    /// frames share. JavaScript boxes every place for free; natively the box is
    /// the emitter's to write.
    ///
    /// A `mut` PARAMETER is a binding too (F47, UNSOUND until it joined): `fun
    /// late(mut n: i32): i32 { let show = || n; n = 5; show() }` printed `5` on
    /// JS and `0` natively, because the closure captured a COPY of `n`, and a
    /// closure that wrote one (`|| { n = n + 1; }`) was refused by rustc as
    /// `FnMut` where `Fn` was wanted. A boxed parameter is received as the plain
    /// value its signature says and re-bound into its cell on entry — see
    /// [`Emitter::boxed_parameter_prologue`].
    fn compute_boxed_bindings(&mut self) {
        self.boxed
            .extend(vilan_core::captures::captured_mut_bindings(self.program));
        self.compute_captured_view_parameters();
        self.boxed.extend(self.captured_views.keys().copied());
    }

    /// B724: a VIEW parameter a closure captures is boxed as a captured `mut`
    /// local is — the closure holds the counted cell, and every use in the
    /// body goes through it — with the cell filled from the caller's place on
    /// entry, and a `&mut` one's written back to that place on every exit, the
    /// panic's unwind included (`vilan_rt::WriteBack`).
    ///
    /// The closure itself cannot hold the loan: every closure is an `Rc<dyn
    /// Fn>`, which owns what it captures for as long as any handle lives, so a
    /// borrowed `&T` in it must outlive `'static`, and a `&mut T` it writes
    /// through is also `FnMut` where `Fn` is wanted (E0525). The copy is
    /// observably the place: a `&mut` place is LOANED exclusively to this body
    /// for the call, so nothing else reads it between the fill and the write
    /// back, and a `&` place cannot be written while it is lent; and C16
    /// refuses a view-capturing closure to any callee that keeps it, so no
    /// handle on the cell outlives the call.
    fn compute_captured_view_parameters(&mut self) {
        let mut memo = vilan_core::captures::ClosureCaptures::default();
        let mut closures: Vec<Id> = self.program.closures.keys().copied().collect();
        closures.sort_by_key(|closure| closure.0);
        for closure_id in closures {
            let captures =
                vilan_core::captures::closure_captures(self.program, closure_id, &mut memo);
            for binding in captures.iter() {
                if let Some(parameter) = self.program.parameters.get(binding)
                    && matches!(parameter.convention, Convention::Ref | Convention::RefMut)
                {
                    self.captured_views.insert(*binding, parameter.convention);
                }
            }
        }
    }

    /// F124, the aliasing-loans model (`F99-aliasing-loans.md`): a root
    /// binding and every view binding whose origin is it form a LOAN GROUP,
    /// and a group that holds an ALIAS — `let c = b;` over a view `b`, two
    /// loans of one place, rule 3's aliasing that Rust's one-`&mut` rule
    /// forbids — is lowered by the shape of its accesses:
    ///
    /// * shared views only: the alias copies the `&` (`let c = b;`);
    /// * §2.1, NESTED (every member's accesses fall inside its source's
    ///   live interval, no ancestor touched while it lives — stack
    ///   discipline): the alias is a Rust reborrow, `let c = &mut *b;`,
    ///   which the borrow checker accepts and costs nothing;
    /// * §2.2, INTERLEAVED (transparent-references.vl: `b`, `a`, `c` take
    ///   turns): the root lives in the counted cell a captured `mut` binding
    ///   already uses (R3's `Captured`), and each view is a HANDLE on it —
    ///   `let b = a.clone();`, an `Rc` naming the same cell — so every
    ///   access is a momentary borrow, a `&mut` callee runs under one
    ///   `borrow_mut`, and a write settles its value before it borrows;
    /// * §2.3, the rest stay named: a root that is a parameter or a
    ///   module binding, a view projecting a field or an element of an
    ///   interleaved root, a member a closure names, a group in an `async`
    ///   body.
    ///
    /// Groups without an alias are untouched: a lone view of a place is a
    /// Rust reference as it always was.
    fn compute_loan_groups(&mut self) {
        // Every view binding of a local root: `let v = &[mut] place`.
        let mut sources: HashMap<Id, Id> = HashMap::default();
        let mut mutable: HashMap<Id, bool> = HashMap::default();
        let mut projects: HashSet<Id> = HashSet::default();
        let mut roots: HashMap<Id, Id> = HashMap::default();
        let mut variables: Vec<(Id, Id)> = self
            .program
            .variables
            .values()
            .filter_map(|variable| Some((variable.id, variable.initial?)))
            .collect();
        variables.sort_by_key(|(binding, _)| binding.0);
        for (binding, initial) in &variables {
            let Some(&Expr::Reference(place, writes)) = self.program.entity_map.get(initial) else {
                continue;
            };
            let Some((root, path_is_empty)) = self.loan_root(place) else {
                continue;
            };
            sources.insert(*binding, root);
            roots.insert(*binding, root);
            mutable.insert(*binding, writes);
            if !path_is_empty {
                projects.insert(*binding);
            }
        }
        // The ALIASES: `let c = b;` over a member, to a fixpoint (an alias of
        // an alias). Declarations come in source order within a body, so ids
        // order them too.
        let mut aliases: Vec<Id> = Vec::new();
        loop {
            let mut changed = false;
            for (binding, initial) in &variables {
                if roots.contains_key(binding) {
                    continue;
                }
                let Some(&Expr::Local(source)) = self.program.entity_map.get(initial) else {
                    continue;
                };
                let Some(root) = roots.get(&source).copied() else {
                    continue;
                };
                sources.insert(*binding, source);
                roots.insert(*binding, root);
                let writes = mutable.get(&source).copied().unwrap_or(false);
                mutable.insert(*binding, writes);
                aliases.push(*binding);
                changed = true;
            }
            if !changed {
                break;
            }
        }
        if aliases.is_empty() {
            return;
        }
        // The groups that hold an alias, by root, members in id order.
        let mut groups: BTreeMap<u32, (Id, Vec<Id>)> = BTreeMap::new();
        for alias in &aliases {
            let root = roots[alias];
            groups.entry(root.0).or_insert_with(|| (root, Vec::new()));
        }
        let mut members_by_id: Vec<(Id, Id)> = roots
            .iter()
            .map(|(member, root)| (*member, *root))
            .collect();
        members_by_id.sort_by_key(|(member, _)| member.0);
        for (member, root) in members_by_id {
            if let Some((_, members)) = groups.get_mut(&root.0) {
                members.push(member);
            }
        }
        // The ordered access list (§3), for every binding a group names.
        let tracked: HashSet<Id> = groups
            .values()
            .flat_map(|(root, members)| std::iter::once(*root).chain(members.iter().copied()))
            .collect();
        let mut log = AccessLog::default();
        let mut functions: Vec<Id> = self.program.functions.keys().copied().collect();
        functions.sort_by_key(|function| function.0);
        for function_id in functions {
            let Some(function) = self.program.functions.get(&function_id) else {
                continue;
            };
            let (statements, tail, _) = function.body.clone();
            for parameter in &function.parameters {
                if tracked.contains(parameter) {
                    log.owner.insert(*parameter, function_id);
                }
            }
            let mut visited = HashSet::default();
            for statement in statements.iter().chain(std::iter::once(&tail)) {
                self.log_accesses(
                    *statement,
                    function_id,
                    &tracked,
                    &mut log,
                    &mut visited,
                    false,
                );
            }
        }
        for (_, (root, members)) in groups {
            let any_mutable = members
                .iter()
                .any(|member| mutable.get(member).copied().unwrap_or(false));
            let group_aliases: Vec<Id> = members
                .iter()
                .copied()
                .filter(|member| aliases.contains(member))
                .collect();
            if !any_mutable {
                for alias in group_aliases {
                    self.loans.copies.insert(alias, sources[&alias]);
                }
                continue;
            }
            let interleaved = members
                .iter()
                .any(|member| self.loan_interleaves(*member, &sources, &log));
            if !interleaved {
                for alias in group_aliases {
                    self.loans.reborrows.insert(alias, sources[&alias]);
                }
                continue;
            }
            match self.loan_group_refusal(root, &members, &projects, &log) {
                Some(reason) => {
                    for alias in group_aliases {
                        self.loans.refused.insert(alias, reason);
                    }
                }
                None => {
                    self.boxed.insert(root);
                    self.loans.group_of.insert(root, root);
                    for member in members {
                        self.boxed.insert(member);
                        self.loans.handles.insert(member, sources[&member]);
                        self.loans.group_of.insert(member, root);
                    }
                }
            }
        }
    }

    /// F124 §2.2's one hazard, refused at compile time: a call handed two
    /// loans of one PROMOTED root, one of them `&mut` — `both(b, c)` with `b`
    /// and `c` handles on the same cell. The `&mut` argument holds the cell's
    /// `borrow_mut` for the call's length, so the other would abort the run
    /// (`REENTRANT_READ`) where JS answers; named instead.
    fn refuse_two_loans_of_one_promoted_root(
        &self,
        conventions: &[Receiving],
        argument_ids: &[Id],
    ) -> Result<(), Error> {
        if self.loans.group_of.is_empty() {
            return Ok(());
        }
        let mut loans: Vec<(Id, bool, Id)> = Vec::new();
        for (index, argument) in argument_ids.iter().enumerate() {
            let writes = match conventions.get(index) {
                Some(Receiving::RefMut) => true,
                Some(Receiving::Ref) => false,
                _ => continue,
            };
            let reached = match self.program.entity_map.get(argument) {
                Some(Expr::Local(binding)) => Some(*binding),
                Some(&Expr::Reference(place, _)) => self.loan_root(place).map(|(root, _)| root),
                _ => None,
            };
            let Some(group) = reached.and_then(|binding| self.loans.group_of.get(&binding)) else {
                continue;
            };
            if let Some((_, other_writes, _)) = loans.iter().find(|(root, _, _)| root == group)
                && (writes || *other_writes)
            {
                return Err(unsupported(
                    "a call handed two loans of one place, one of them `&mut` (`both(b, c)` \
                     where `b` and `c` alias one root: the `&mut` holds the place for the call, \
                     and the other loan would meet it at run time)",
                    self.span_of(*argument),
                ));
            }
            loans.push((*group, writes, *argument));
        }
        Ok(())
    }

    /// B711 S1b: a call handed two loans into one binding, one of them `&mut`
    /// and one reaching its place through a struct key HELD in a value —
    /// `both(&mut s[j], &mut s[k])`. Vilan declines exclusivity, so the
    /// checker accepts it, as it accepts `both(&mut s.a, &mut s.b)`. Rust takes
    /// two `&mut` into one value only where it can see the places are
    /// disjoint fields; a held key's place is chosen at run time (as a list
    /// element's is), so rustc would refuse the emitted call (E0499) and the
    /// user would read a backend defect. It is refused by name instead. A key
    /// LITERAL's place is its field chain, so it is the field form, whatever
    /// that answers.
    fn refuse_two_loans_through_a_held_key(
        &self,
        conventions: &[Receiving],
        argument_ids: &[Id],
    ) -> Result<(), Error> {
        if self.program.key_subscripts.is_empty() {
            return Ok(());
        }
        let mut loans: Vec<(Id, bool, bool, Id)> = Vec::new();
        for (index, argument) in argument_ids.iter().enumerate() {
            let writes = match conventions.get(index) {
                Some(Receiving::RefMut) => true,
                Some(Receiving::Ref) => false,
                _ => continue,
            };
            let place = match self.program.entity_map.get(argument) {
                Some(&Expr::Reference(place, _)) => place,
                _ => continue,
            };
            let Some(root) = self.root_binding_of_place(place) else {
                continue;
            };
            let through_a_key = self.place_reaches_through_a_held_key(place);
            if let Some(&(_, _, _, other_place)) =
                loans
                    .iter()
                    .find(|(other_root, other_writes, other_key, _)| {
                        *other_root == root
                            && (writes || *other_writes)
                            && (through_a_key || *other_key)
                    })
            {
                // B711 S1c: a tuple key's position is chosen at run time too.
                let tuple = [place, other_place]
                    .iter()
                    .any(|place| self.place_reaches_through_a_held_tuple_key(*place));
                return Err(unsupported(
                    if tuple {
                        "two loans into one value at a call, one of them `&mut` and one through a \
                         tuple key held in a value (`both(&mut t[j], &mut t[k])`: the key's \
                         position is chosen at run time, so Rust cannot see the two are apart)"
                    } else {
                        "two loans into one value at a call, one of them `&mut` and one through a \
                         struct key held in a value (`both(&mut s[j], &mut s[k])`: the key's place \
                         is chosen at run time, so Rust cannot see the two are apart)"
                    },
                    self.span_of(*argument),
                ));
            }
            loans.push((root, writes, through_a_key, place));
        }
        Ok(())
    }

    /// Whether a place spine passes through a subscript by a struct key held
    /// in a value (B711 S1b).
    fn place_reaches_through_a_held_key(&self, mut place: Id) -> bool {
        loop {
            match self.program.entity_map.get(&place) {
                Some(&Expr::Index(subject, index)) => {
                    if self.program.key_subscripts.contains(&place)
                        && self.key_literal_steps(index).is_none()
                    {
                        return true;
                    }
                    place = subject;
                }
                Some(
                    &Expr::Field(subject, _, _)
                    | &Expr::TupleIndex(subject, _, _)
                    | &Expr::Dereference(subject),
                ) => place = subject,
                _ => return false,
            }
        }
    }

    /// Whether a place spine passes through a subscript by a TUPLE key
    /// (B711 S1c) — always held in a value.
    fn place_reaches_through_a_held_tuple_key(&self, mut place: Id) -> bool {
        loop {
            match self.program.entity_map.get(&place) {
                Some(&Expr::Index(subject, index)) => {
                    if self.program.tuple_key_subscripts.contains_key(&index) {
                        return true;
                    }
                    place = subject;
                }
                Some(
                    &Expr::Field(subject, _, _)
                    | &Expr::TupleIndex(subject, _, _)
                    | &Expr::Dereference(subject),
                ) => place = subject,
                _ => return false,
            }
        }
    }

    /// F124: the ROOT binding a borrowed place names — a local `let` (a
    /// parameter's or a module binding's root is not one a group can promote,
    /// and is left to the lowering it has) — and whether the place IS the
    /// root (no field, element or slot in between).
    fn loan_root(&self, place: Id) -> Option<(Id, bool)> {
        let mut current = place;
        let mut path_is_empty = true;
        loop {
            match self.program.entity_map.get(&current)? {
                Expr::Local(binding) => {
                    let binding = *binding;
                    let local = self.program.variables.contains_key(&binding)
                        && !self.program.parameters.contains_key(&binding)
                        && !self.module_bindings.contains(&binding);
                    return local.then_some((binding, path_is_empty));
                }
                Expr::Field(subject, _, _)
                | Expr::Index(subject, _)
                | Expr::TupleIndex(subject, _, _) => {
                    path_is_empty = false;
                    current = *subject;
                }
                _ => return None,
            }
        }
    }

    /// F124 §3: one body's accesses to the tracked bindings, in evaluation
    /// order — a `let` declares after its initializer runs, a `for` body's
    /// touch of a binding declared before the loop counts again at the
    /// loop's end (the next iteration reaches it), and a closure body's
    /// names are recorded apart.
    fn log_accesses(
        &self,
        expr_id: Id,
        function_id: Id,
        tracked: &HashSet<Id>,
        log: &mut AccessLog,
        visited: &mut HashSet<Id>,
        in_closure: bool,
    ) {
        if !visited.insert(expr_id) {
            return;
        }
        let Some(expr) = self.program.entity_map.get(&expr_id) else {
            return;
        };
        match expr {
            Expr::Variable(binding) => {
                let binding = *binding;
                if let Some(initial) = self
                    .program
                    .variables
                    .get(&binding)
                    .and_then(|variable| variable.initial)
                {
                    self.log_accesses(initial, function_id, tracked, log, visited, in_closure);
                }
                if tracked.contains(&binding) {
                    log.declared.insert(binding, log.next);
                    log.owner.insert(binding, function_id);
                    log.next += 1;
                }
            }
            Expr::Local(binding) | Expr::Parameter(binding) => {
                let binding = *binding;
                if !tracked.contains(&binding) {
                    return;
                }
                if in_closure {
                    log.in_closures.insert(binding);
                    return;
                }
                log.accesses.entry(binding).or_default().push(log.next);
                log.next += 1;
                let declared_at = log.declared.get(&binding).copied();
                for (start, touched) in &mut log.loops {
                    if declared_at.is_none_or(|declared| declared < *start) {
                        touched.insert(binding);
                    }
                }
            }
            Expr::Closure(_) => {
                for child in self.children_of(expr_id) {
                    self.log_accesses(child, function_id, tracked, log, visited, true);
                }
            }
            Expr::For(..) | Expr::ForEach(..) if !in_closure => {
                log.loops.push((log.next, HashSet::new()));
                for child in self.children_of(expr_id) {
                    self.log_accesses(child, function_id, tracked, log, visited, in_closure);
                }
                let (_, touched) = log.loops.pop().unwrap_or_default();
                let mut touched: Vec<Id> = touched.into_iter().collect();
                touched.sort_by_key(|binding| binding.0);
                for binding in touched {
                    log.accesses.entry(binding).or_default().push(log.next);
                    log.next += 1;
                }
            }
            _ => {
                for child in self.children_of(expr_id) {
                    self.log_accesses(child, function_id, tracked, log, visited, in_closure);
                }
            }
        }
    }

    /// F124 §2.1's test: whether a member's live interval — its declaration
    /// to its last access — holds an access to any of its ANCESTORS (its
    /// source, that one's source, up to the root). Nested loans never do,
    /// which is exactly what a chain of Rust reborrows needs.
    fn loan_interleaves(&self, member: Id, sources: &HashMap<Id, Id>, log: &AccessLog) -> bool {
        let Some(&declared) = log.declared.get(&member) else {
            return true;
        };
        let last = log
            .accesses
            .get(&member)
            .and_then(|accesses| accesses.iter().max().copied())
            .unwrap_or(declared);
        let mut ancestor = sources.get(&member).copied();
        let mut steps = 0;
        while let Some(current) = ancestor {
            steps += 1;
            if steps > 64 {
                return true;
            }
            if log.accesses.get(&current).is_some_and(|accesses| {
                accesses
                    .iter()
                    .any(|access| *access > declared && *access < last)
            }) {
                return true;
            }
            ancestor = sources.get(&current).copied();
        }
        false
    }

    /// F124 §2.3: why an interleaved group cannot be promoted, or `None`
    /// when it can.
    fn loan_group_refusal(
        &self,
        root: Id,
        members: &[Id],
        projects: &HashSet<Id>,
        log: &AccessLog,
    ) -> Option<&'static str> {
        if members.iter().any(|member| projects.contains(member)) {
            return Some(
                "an interleaved loan group whose view projects a field, an element or a slot \
                 (`let b = &mut a.x; let c = b;` with `a`, `b` and `c` taking turns: a view \
                 handle into part of a cell, F124's lens, this backend has not got)",
            );
        }
        if std::iter::once(&root)
            .chain(members)
            .any(|binding| log.in_closures.contains(binding) && *binding != root)
        {
            return Some(
                "an interleaved loan group a closure names (`let c = b;` with `b`, `c` and \
                 their root taking turns, and a closure reading one of the views)",
            );
        }
        // A view BOUND from a `borrows` call over a member (`let d =
        // same(b);`) would hold a borrow of the cell past its statement.
        let group: HashSet<Id> = std::iter::once(root)
            .chain(members.iter().copied())
            .collect();
        let binds_a_projection = self.program.variables.values().any(|variable| {
            variable.initial.is_some_and(|initial| {
                self.is_a_view_call(initial)
                    && matches!(self.program.entity_map.get(&initial), Some(Expr::Call(call_id))
                    if self.program.function_calls.get(call_id).is_some_and(|call| {
                        call.argument_ids.iter().any(|argument| {
                            match self.program.entity_map.get(argument) {
                                Some(Expr::Local(binding)) => group.contains(binding),
                                Some(&Expr::Reference(place, _)) => self
                                    .loan_root(place)
                                    .is_some_and(|(reached, _)| group.contains(&reached)),
                                _ => false,
                            }
                        })
                    }))
            })
        });
        if binds_a_projection {
            return Some(
                "an interleaved loan group one of whose views is handed to a `borrows` call \
                 whose answer is bound (`let d = same(b);` with `b`, `c` and their root \
                 taking turns: the view it answers is a projection of a cell)",
            );
        }
        let async_body = log.owner.get(&root).is_some_and(|function| {
            self.program.async_functions.contains(function)
                || self
                    .program
                    .functions
                    .get(function)
                    .is_some_and(|declared| declared.is_async)
        });
        if async_body {
            return Some(
                "an interleaved loan group in an `async` body (`let c = b;` with `b`, `c` and \
                 their root taking turns across a suspension)",
            );
        }
        None
    }

    /// The native type a context's THREADED VALUE has — `let ambient_nursery:
    /// Context<Nursery>` carries it as the declared type's one argument.
    fn context_value_type(&mut self, context: Id, span: Span) -> Result<String, Error> {
        let name = self
            .program
            .variables
            .get(&context)
            .map(|variable| variable.name)
            .unwrap_or("a context");
        let declared = self
            .program
            .variables
            .get(&context)
            .map(|variable| variable.type_id)
            .ok_or_else(|| {
                unsupported(&format!("the context `{name}`, which has no type"), span)
            })?;
        let argument = match self.resolve(declared).cloned() {
            Some(Type::Struct(_, arguments)) => arguments.first().copied(),
            _ => None,
        };
        let Some(argument) = argument else {
            return Err(unsupported(
                &format!("the context `{name}`, whose value type did not resolve"),
                span,
            ));
        };
        self.rust_type(argument, span)
    }

    /// The native type one entry of a `context` clause contributes to a closure
    /// type (J6).
    ///
    /// A clause entry is a context BINDING id, and the parameter the pass
    /// appends for it carries that binding's value type — bare, or under an
    /// `Option` where the position is CLEARED (B482): a callee calls through it
    /// under `context.clear(..)`, so every literal that can land there takes
    /// the value as an `Option`. The pass records that per closure TYPE
    /// (`Program::cleared_clause_contexts`), having united every position a
    /// value can travel between, so the type alone answers. Every other clause
    /// position is bare: a `run` body and an injected literal are handed the
    /// bare value (F23 records each literal's flavour on its parameter, and the
    /// two agree by construction).
    fn context_clause_type(
        &mut self,
        context: Id,
        closure_type: TypeId,
        span: Span,
    ) -> Result<String, Error> {
        let optional = self
            .program
            .cleared_clause_contexts
            .contains(&(closure_type, context))
            || self
                .program
                .cleared_clause_contexts
                .contains(&(self.concrete(closure_type), context));
        let value = self.context_value_type(context, span)?;
        Ok(if optional {
            format!("Option<{value}>")
        } else {
            value
        })
    }

    /// F25: `print` of a HOST HANDLE or of a value holding a function is
    /// refused where it is written, not where it runs.
    ///
    /// What node prints for either is its own object inspection —
    /// `Promise { <pending> }`, `[Function (anonymous)]`, `[Function: name]`
    /// depending on how the function was WRITTEN — and none of it is anything
    /// the language defines. Order 38 answered it with a runtime panic carrying
    /// the reason, which is honest and one release too late: the program that
    /// does it cannot work, so it is a compile-time refusal (the standing
    /// preference, F25's own recommendation).
    ///
    /// The test is the RENDERED type, which is where the two facts already
    /// live: every closure type is `Rc<dyn Fn(..) -> ..>` (F16) and every host
    /// handle is a `vilan_rt::executor::` or `vilan_rt::http::` path. A value
    /// that holds one NESTED — a `List` of structs each holding a closure —
    /// renders as neither, and the runtime panic in the generated `impl Js`
    /// stays as the backstop for it rather than being replaced by a walk that
    /// would have to chase every type this emitter can mint.
    fn refuse_unprintable(&mut self, argument_ids: &[Id], span: Span) -> Result<(), Error> {
        let Some(&argument) = argument_ids.first() else {
            return Ok(());
        };
        let Some(type_id) = self.type_of(argument) else {
            return Ok(());
        };
        // F130: an ASYNC handle is refused by its vilan type, before any
        // rendering — `async work()` over a callee that never suspends is
        // typed `Promise<T>` (std's `Task` is not in that program), which has
        // no native type to render, so the rendered test below never saw it:
        // the build went through and the run panicked "printing a `Task` is a
        // host object's own inspection". The value is the executor's task
        // either way.
        if let Some(handle) = self.async_handle_name(type_id) {
            return Err(unsupported(
                &format!("`print` of the host handle `{handle}`"),
                span,
            ));
        }
        // A type this emitter cannot render is refused by the render itself,
        // where the diagnosis is better; nothing to add here.
        let Ok(rendered) = self.rust_type(type_id, span) else {
            return Ok(());
        };
        if is_closure_type(&rendered) {
            return Err(unsupported("`print` of a value holding a function", span));
        }
        if let Some(handle) = host_handle_name(&rendered) {
            return Err(unsupported(
                &format!("`print` of the host handle `{handle}`"),
                span,
            ));
        }
        Ok(())
    }

    /// F130: the name of std's ASYNC handle a vilan type is — `Task<T>`, or
    /// `Promise<T>` (what `async e` is typed where `std::task` is not in the
    /// program) — both the executor's task natively, and neither a value the
    /// language gives a printed form.
    fn async_handle_name(&self, type_id: TypeId) -> Option<&'src str> {
        let Some(Type::Struct(struct_id, _)) = self.resolve(type_id) else {
            return None;
        };
        let declaration = self.program.structs.get(struct_id)?;
        let in_std = self
            .program
            .source_of(*struct_id)
            .is_some_and(|source| self.program.std_sources.contains(&source));
        (declaration.external && in_std && matches!(declaration.name, "Task" | "Promise"))
            .then_some(declaration.name)
    }

    /// A closure's body, with the destructures a TUPLE PARAMETER owes in front
    /// of it (F18).
    ///
    /// `|(value, factor)| value * factor` has one parameter — an unnamed tuple —
    /// and the analyzer records a destructure per pattern in
    /// `Closure::parameter_destructures`, to run before the body. The emitter
    /// rendered the parameter and the body and dropped the destructures, so the
    /// body referred to bindings nothing declared; `destructuring.vl` was
    /// refused for the `let` form before this slice and became a rustc refusal
    /// the moment that form was admitted, which is how it was found.
    /// The `let`s that re-bind a function's or a closure's BOXED parameters
    /// into their cells on entry (F47): the signature receives the plain value
    /// its type says, and every read and write in the body goes through the
    /// cell a closure shares, exactly as a boxed `let` does.
    fn boxed_parameter_prologue(&mut self, parameters: &[Id]) -> String {
        let mut prologue = String::new();
        for parameter in parameters {
            if self.boxed.contains(parameter) {
                self.boxed_emitted.insert(*parameter);
                let name = self.binding_name(*parameter);
                match self.captured_views.get(parameter) {
                    Some(Convention::RefMut) => {
                        let _ = write!(
                            prologue,
                            "let __write_back_{name} = vilan_rt::WriteBack::new({name}); \
                             let {name} = __write_back_{name}.cell(); "
                        );
                        continue;
                    }
                    Some(_) => {
                        let _ = write!(
                            prologue,
                            "let {name} = vilan_rt::Captured::new((*{name}).clone()); "
                        );
                        continue;
                    }
                    None => {}
                }
                let _ = write!(prologue, "let {name} = vilan_rt::Captured::new({name}); ");
            }
        }
        prologue
    }

    fn closure_body(
        &mut self,
        closure: &vilan_core::analyzer::Closure,
        depth: usize,
    ) -> Result<String, Error> {
        let boxed = self.boxed_parameter_prologue(&closure.parameters);
        // An expression body is the closure's VALUE, so it takes what every
        // value position takes ([`Self::value_of`]); a block body's tail
        // already did. F53: a concrete value landing at a `dyn` return
        // (`roots.map(|r| r)` into a `List<dyn Src>`) becomes the object here.
        // And a read of a CAPTURE handed back (`|| v`, A142's `Switch` node
        // over a generic `v`) is a copy, or the closure moves its own capture
        // out and is `FnOnce` where every closure type is a `dyn Fn`.
        //
        // F63: the body's value is handed BACK, which is a consuming position
        // like a function body's tail, so a place read there takes rule 1's
        // copy — `|index| cells[index]` moved an element out of the captured
        // `Vec` (E0507), and `|| row.name` a field out of the captured `row`.
        //
        // The body's POSITION is the closure's RETURN, not the closure: the
        // expectation the literal arrived under is the closure TYPE, and handing
        // that down unchanged told the body it was producing a closure — which
        // matched nothing, so a constructor whose site recorded an open type
        // (`|k: i32| Maybe::Just(k + 1)`, recorded `Maybe<any>`) had no position
        // to close from and was refused as instantiated at `any`. The return
        // the position declares, else the one the literal wrote; only a closed
        // one, since an open expectation says nothing and an `any` would wrap.
        let expecting = self.closure_return_position(closure);
        let body = self.value_of_expecting_in(closure.return_, expecting, depth, true)?;
        if closure.parameter_destructures.is_empty() {
            if boxed.is_empty() {
                return Ok(body);
            }
            return Ok(format!("{{ {boxed}{body} }}"));
        }
        let mut prefix = boxed;
        for destructure in &closure.parameter_destructures {
            let rendered = self.expression(*destructure, depth)?;
            let _ = write!(prefix, "{rendered}; ");
        }
        Ok(format!("{{ {prefix}{body} }}"))
    }

    /// The position a closure's body fills: the RETURN of the closure type
    /// the literal is rendered into, when that is closed, else the literal's
    /// own written return type, when that is. [`Self::closure_body`] renders
    /// the body at it, and [`Self::closure`] writes it into the literal's
    /// `dyn Fn` cast, so the two always agree.
    fn closure_return_position(&self, closure: &vilan_core::analyzer::Closure) -> Option<TypeId> {
        self.expected_type
            .and_then(|type_id| match self.resolve(type_id) {
                Some(Type::Closure(_, returns, _, _)) => Some(*returns),
                _ => None,
            })
            .filter(|returns| self.is_grounded(*returns))
            .or(closure.return_type_id)
            .filter(|returns| self.is_grounded(*returns))
    }

    /// Every name a closure's PARAMETER LIST introduces: the parameters
    /// themselves, plus the binders a tuple parameter's destructures bind.
    ///
    /// The second half is why this is a function. `|(value, factor)| ..` has one
    /// parameter — an unnamed tuple — and `value` and `factor` are declared by
    /// `Closure::parameter_destructures`, which the body walk never reaches, so
    /// every seed built from `closure.parameters` alone reads them as captures.
    /// Whether a closure's body evaluates to nothing — the test that says a
    /// dropped future loses no value. See the floating arm in
    /// [`Emitter::closure`].
    ///
    /// **Silence is a NO.** The first spelling of this asked the body tail's
    /// recorded type and read `None` as void, which is what every BLOCK-bodied
    /// closure answers — `adapt.vl`'s `|url| { …; length }` among them — so
    /// three closures whose callers read their value were floated and rustc
    /// refused the emission with `expected i32, found ()`. A future may only be
    /// dropped where there is provably nothing to drop, so every arm here has
    /// to say void POSITIVELY: a written annotation that is void, no `ret`
    /// carrying a value, and a tail that is either absent or typed void.
    fn closure_answers_void(&self, closure: &vilan_core::analyzer::Closure) -> bool {
        if let Some(type_id) = closure.return_type_id {
            return matches!(self.resolve(type_id), Some(Type::Void));
        }
        if closure.rets.iter().any(|(_, value)| value.is_some()) {
            return false;
        }
        let tail = match self.program.entity_map.get(&closure.return_) {
            Some(Expr::Block((_, tail))) => *tail,
            _ => closure.return_,
        };
        match self.program.entity_map.get(&tail) {
            // A block whose last statement carried a `;` has no tail at all.
            Some(Expr::Void) | None => true,
            _ => matches!(
                self.type_of(tail).and_then(|type_id| self.resolve(type_id)),
                Some(Type::Void)
            ),
        }
    }

    fn closure_parameter_bindings(&self, closure: &vilan_core::analyzer::Closure) -> HashSet<Id> {
        vilan_core::captures::closure_parameter_bindings(self.program, closure)
    }

    /// Walks a closure body, collecting the bindings it DECLARES and the
    /// bindings it READS. The difference is what it captured
    /// ([`vilan_core::captures::scan_closure`], the walk both backends share).
    fn scan_closure(
        &self,
        expr_id: Id,
        declared: &mut HashSet<Id>,
        referenced: &mut HashSet<Id>,
        visited: &mut HashSet<Id>,
    ) {
        vilan_core::captures::scan_closure(self.program, expr_id, declared, referenced, visited);
    }

    // ------------------------------------------------------- F31 liveness ---

    /// F31: computes, once per FUNCTION, which reads are their binding's last
    /// use — the answer [`Emitter::copy_a_consumed_place_read`] needs to
    /// downgrade a conservative copy to a move.
    ///
    /// The JS backend does not need this: rule 1's marking is made against a
    /// NAMED callee's parameter modes, so the positions this backend copies at
    /// (a closure call's arguments, a variant constructor's, a destructure's)
    /// carry no `clone_sites` decision at all and the JS emitter moves there for
    /// free. Natively the same read is a real move, so it was taken
    /// conservatively as a copy — which is right, and four copies a second
    /// backward look would not take.
    ///
    /// **The rule.** A read is a last use when no later read of the same
    /// binding follows it AND it is not deeper in a repeatable region than the
    /// declaration. The walk is forward and the candidate is overwritten, which
    /// is the same answer a backward walk gives for structured control flow and
    /// is written forward because `children_of` already enumerates a node's
    /// children in evaluation order.
    ///
    /// **Why it is sound where it is not complete.** A read in one branch of an
    /// `if` is "earlier" than one in the other, so the first keeps its copy and
    /// the second moves — each path moves once, which is what rustc asks. A
    /// read whose statement is unreachable on the path that took an early
    /// `return` is later in the walk, so the `return`'s own read keeps its copy.
    /// And a read inside a loop, a closure or a spawn is never a candidate
    /// unless its binding was declared inside the same region, because the
    /// region may run again for one declaration — the classic trap, and the one
    /// shape a "no later read" rule alone gets wrong.
    fn compute_liveness(&mut self, function_id: Id, statements: &[Id], tail: Id) {
        if !self.liveness_walked.insert(function_id) {
            return;
        }
        let mut state = Liveness::default();
        for statement in statements {
            self.walk_liveness(*statement, 0, &mut state);
        }
        self.walk_liveness(tail, 0, &mut state);
        for candidate in state.candidate.values().flatten() {
            self.last_uses.insert(*candidate);
        }
        // F37: a field read is its FIELD's last use when every later read of
        // its root touches a disjoint field — neither the whole binding nor a
        // path that contains, or is contained in, its own. Reads on exclusive
        // branches were walked in sequence too, so this is conservative across
        // arms (a read in one arm "follows" one in the other), never wrong.
        for field_read in &state.field_reads {
            if !field_read.movable {
                continue;
            }
            let overlapped_later = state.reads.get(&field_read.root).is_some_and(|reads| {
                reads.iter().any(|(sequence, path)| {
                    *sequence > field_read.sequence
                        && (path.starts_with(&field_read.path) || field_read.path.starts_with(path))
                })
            });
            if !overlapped_later {
                self.last_field_uses.insert(field_read.read);
            }
        }
    }

    /// Records one read of `binding` at `path` (empty for the whole binding).
    fn record_read(state: &mut Liveness, binding: Id, path: Vec<usize>) -> usize {
        let sequence = state.sequence;
        state.sequence += 1;
        state
            .reads
            .entry(binding)
            .or_default()
            .push((sequence, path));
        sequence
    }

    fn walk_liveness(&self, expr_id: Id, depth: usize, state: &mut Liveness) {
        match self.program.entity_map.get(&expr_id).cloned() {
            Some(Expr::Variable(binding)) => {
                // The INITIALIZER is read before the binding exists, so it is
                // walked first and the declaration recorded after it.
                if let Some(initial) = self
                    .program
                    .variables
                    .get(&binding)
                    .and_then(|variable| variable.initial)
                {
                    self.walk_liveness(initial, depth, state);
                }
                state.declared_at.insert(binding, depth);
            }
            // M151: a read of a context-threaded HIDDEN parameter is never a
            // last-use candidate. What it carries is a handle (J6: every read
            // of one is retained, `reads_a_handle_binding`), so a move would
            // save nothing — and `context::apply` shares ONE reference entity
            // among every threaded call of a node (M137), so a candidate keyed
            // by that entity would name every one of those reads the binding's
            // last use at once. Neither the read nor a field spine over it is
            // recorded: no later read can be "after" a read that is not here.
            Some(Expr::Local(binding) | Expr::Parameter(binding))
                if self
                    .program
                    .context_hidden_parameters
                    .contains_key(&binding) => {}
            Some(Expr::Local(binding) | Expr::Parameter(binding)) => {
                let declared = state.declared_at.get(&binding).copied().unwrap_or(0);
                let candidate = if depth <= declared {
                    vec![expr_id]
                } else {
                    Vec::new()
                };
                state.candidate.insert(binding, candidate);
                state.touched.insert(binding);
                Self::record_read(state, binding, Vec::new());
            }
            // The top of a field spine over a binding: recorded with its PATH,
            // and the root read registered as the whole-binding walk would
            // have (the spine has no other children to visit).
            Some(Expr::Field(..) | Expr::TupleIndex(..))
                if let Some((binding, path)) = self.liveness_spine(expr_id)
                    && !self
                        .program
                        .context_hidden_parameters
                        .contains_key(&binding) =>
            {
                let declared = state.declared_at.get(&binding).copied().unwrap_or(0);
                let movable = depth <= declared;
                // The root read still supersedes every earlier read of the
                // binding as a WHOLE, so an earlier `record` is not a last use.
                state.candidate.insert(binding, Vec::new());
                state.touched.insert(binding);
                // A read deeper than the declaration is inside a closure, a
                // spawn or a loop, and a closure CAPTURES the whole binding (the
                // capture prelude clones all of it), so for overlap it is a read
                // of the whole — never of one field.
                let recorded = if movable { path.clone() } else { Vec::new() };
                let sequence = Self::record_read(state, binding, recorded);
                state.field_reads.push(FieldRead {
                    read: expr_id,
                    root: binding,
                    path,
                    sequence,
                    movable,
                });
            }
            Some(Expr::If(branch)) => self.walk_if_liveness(&branch, depth, state),
            // F46: a LOANED place argument — a `&self` / `&mut self` receiver
            // above all — is read for as long as the call runs, not at the
            // moment it is evaluated: the borrow outlives every argument after
            // it. So it is walked LAST, and a by-value argument that hands the
            // same binding on (`source.on_settle(pulling(source, observer))`)
            // is not its last use and copies, where it had moved the binding
            // out from under the live borrow (rustc: E0505, or E0382 behind
            // F35's hoist). Only a bare place is deferred: taking one has no
            // effect of its own, so walking it late changes no evaluation
            // order — a loaned argument that COMPUTES something keeps its
            // place, because its reads really happen first.
            Some(Expr::Call(call_id))
                if let Some(deferred) = self.loaned_place_arguments(call_id)
                    && !deferred.is_empty() =>
            {
                for child in self.children_of(expr_id) {
                    if !deferred.contains(&child) {
                        self.walk_liveness(child, depth, state);
                    }
                }
                for argument in deferred {
                    self.walk_liveness(argument, depth, state);
                }
            }
            Some(Expr::Match(subject, legs)) if legs.iter().all(|leg| leg.guard.is_none()) => {
                self.walk_liveness(subject, depth, state);
                let before = state.clone();
                let mut arms = Vec::new();
                for leg in &legs {
                    let mut arm = before.clone();
                    arm.touched.clear();
                    let mut bound = HashSet::new();
                    collect_pattern_bindings_into(&leg.pattern, &mut bound);
                    for binding in bound {
                        arm.declared_at.insert(binding, depth);
                    }
                    self.walk_liveness(leg.body, depth, &mut arm);
                    arms.push(arm);
                }
                Self::merge_arms(state, arms);
            }
            Some(other) => {
                // The binders a node introduces are declared at the depth its
                // BODY is walked at, which for a loop or a closure is one
                // deeper: a `for` binder is fresh on every iteration.
                let inner = depth + Self::repeats_its_body(&other) as usize;
                match &other {
                    Expr::ForEach(_, item, _) => {
                        for binding in item.iter() {
                            state.declared_at.insert(*binding, inner);
                        }
                    }
                    Expr::Closure(closure_id) => {
                        if let Some(closure) = self.program.closures.get(closure_id) {
                            for parameter in &closure.parameters {
                                state.declared_at.insert(*parameter, inner);
                            }
                        }
                    }
                    Expr::Match(_, legs) => {
                        let mut bound = HashSet::new();
                        for leg in legs {
                            collect_pattern_bindings_into(&leg.pattern, &mut bound);
                        }
                        for binding in bound {
                            state.declared_at.insert(binding, inner);
                        }
                    }
                    Expr::Is(_, pattern) | Expr::Destructure(_, pattern) => {
                        let mut bound = HashSet::new();
                        collect_pattern_bindings_into(pattern, &mut bound);
                        for binding in bound {
                            state.declared_at.insert(binding, inner);
                        }
                    }
                    _ => {}
                }
                // The ITERABLE of a `for .. in` is evaluated once, outside the
                // body — every other child of a repeating node is inside it.
                let iterable = match &other {
                    Expr::ForEach(iterable, _, _) => Some(*iterable),
                    _ => None,
                };
                for child in self.children_of(expr_id) {
                    let child_depth = if Some(child) == iterable {
                        depth
                    } else {
                        inner
                    };
                    self.walk_liveness(child, child_depth, state);
                }
            }
            None => {}
        }
    }

    /// The arguments of a call that the callee LOANS (`&`/`&mut`, a plain
    /// `self` receiver among them) and that are bare places — a binding, a
    /// field spine over one, or a written `&` of either. `None` when the call's
    /// callee is not a declaration this emitter can read conventions off (a
    /// closure value, a variant constructor). See [`Self::walk_liveness`]'s
    /// call arm (F46).
    fn loaned_place_arguments(&self, call_id: Id) -> Option<Vec<Id>> {
        let function_call = self.program.function_calls.get(&call_id)?;
        let Some(Expr::Local(target)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return None;
        };
        let function = self.program.functions.get(target)?;
        let is_a_place = |argument: Id| match self.program.entity_map.get(&argument) {
            Some(Expr::Reference(inner, _)) => self.place_spine(*inner).is_some(),
            _ => self.place_spine(argument).is_some(),
        };
        Some(
            function
                .parameters
                .iter()
                .zip(&function_call.argument_ids)
                .filter(|(parameter_id, argument)| {
                    self.program
                        .parameters
                        .get(*parameter_id)
                        .is_some_and(|parameter| {
                            self.receiving_form(parameter) != Receiving::ByValue
                        })
                        && is_a_place(**argument)
                })
                .map(|(_, argument)| *argument)
                .collect(),
        )
    }

    /// One `if` / `else if` chain, arm by arm (F37). The condition is read on
    /// every path through what follows it, so it is walked in sequence; the
    /// two continuations — this arm's body, and the rest of the chain — are
    /// exclusive, so each is walked from the same state and the two merged.
    fn walk_if_liveness(&self, branch: &ExprIfBranch, depth: usize, state: &mut Liveness) {
        match branch {
            ExprIfBranch::If(condition, (statements, tail), rest) => {
                self.walk_liveness(*condition, depth, state);
                let mut then_arm = state.clone();
                then_arm.touched.clear();
                for statement in statements {
                    self.walk_liveness(*statement, depth, &mut then_arm);
                }
                self.walk_liveness(*tail, depth, &mut then_arm);
                let mut else_arm = state.clone();
                else_arm.touched.clear();
                if let Some(rest) = rest {
                    self.walk_if_liveness(rest, depth, &mut else_arm);
                }
                Self::merge_arms(state, vec![then_arm, else_arm]);
            }
            ExprIfBranch::Else((statements, tail)) => {
                for statement in statements {
                    self.walk_liveness(*statement, depth, state);
                }
                self.walk_liveness(*tail, depth, state);
            }
        }
    }

    /// Joins exclusive arms walked from one state. A binding NO arm read keeps
    /// its candidates from before the fork; one that some arm read gets the
    /// union of the candidates of the arms that read it — each is the last
    /// use on its own path — and loses the ones before the fork, which a
    /// reading arm follows. The field-read log is sequential across arms,
    /// which only ever makes a field read look LESS last.
    fn merge_arms(state: &mut Liveness, arms: Vec<Liveness>) {
        let mut touched: HashSet<Id> = HashSet::new();
        for arm in &arms {
            touched.extend(arm.touched.iter().copied());
        }
        for binding in &touched {
            let mut merged = Vec::new();
            for arm in &arms {
                if arm.touched.contains(binding)
                    && let Some(candidates) = arm.candidate.get(binding)
                {
                    merged.extend(candidates.iter().copied());
                }
            }
            state.candidate.insert(*binding, merged);
        }
        for arm in arms {
            for (binding, declared) in arm.declared_at {
                state.declared_at.entry(binding).or_insert(declared);
            }
            for field_read in arm.field_reads {
                if !state
                    .field_reads
                    .iter()
                    .any(|known| known.read == field_read.read)
                {
                    state.field_reads.push(field_read);
                }
            }
            for (binding, reads) in arm.reads {
                let known = state.reads.entry(binding).or_default();
                for read in reads {
                    if !known.contains(&read) {
                        known.push(read);
                    }
                }
            }
            state.sequence = state.sequence.max(arm.sequence);
        }
        state.touched.extend(touched);
    }

    /// Whether a node's body may run more than once for one entry — a loop, a
    /// closure (called as often as its holder likes), a spawn (which runs after
    /// the statement that made it), or a comprehension.
    fn repeats_its_body(expr: &Expr<'_>) -> bool {
        matches!(
            expr,
            Expr::For(_, _)
                | Expr::ForEach(_, _, _)
                | Expr::Closure(_)
                | Expr::Async(_)
                | Expr::TupleComprehension(_, _)
        )
    }

    /// Every sub-expression of `expr_id`, for the walks that only need to
    /// recurse. Written once rather than per walk: an arm this misses is a
    /// capture the box would not see, so there is exactly one list to keep.
    fn children_of(&self, expr_id: Id) -> Vec<Id> {
        vilan_core::captures::expression_children(self.program, expr_id)
    }

    fn span_of(&self, id: Id) -> Span {
        self.program
            .span_map
            .get(&id)
            .map(|span| **span)
            .unwrap_or(Span::new((), 0..0))
    }

    // ----------------------------------------------- the substitution ---

    /// One entry of the type table: the program's, else one this emitter
    /// minted ([`Self::substituted`]). Every read of a type id's `Type` goes
    /// through here, so a minted id is as good as an interned one inside the
    /// emitter.
    fn type_entry(&self, type_id: &TypeId) -> Option<&Type> {
        self.program
            .type_id_to_type_map
            .get(type_id)
            .or_else(|| self.minted_types.get(type_id))
    }

    /// `type_id` with each of `entries`' parameters replaced by its argument,
    /// STRUCTURALLY — minting the types the program never interned (F82).
    ///
    /// The substitution in force is a map the emitter READS a type through,
    /// and it holds one binding per parameter, so it cannot say "the
    /// method's `V` here, the literal's `V` there": inside `impl Pair<type K,
    /// type V>` a literal of `Pair<V, K>` binds the same two parameters the
    /// other way round, and its field `held: Maybe<V>` means `Maybe<K>` read
    /// in the method. Rebuilding the field's type with the literal's arguments
    /// written IN gives a type that needs no binding to read: the arguments
    /// are already the instance's own (concrete) ids, so the result reads the
    /// same under any substitution. A type no entry reaches is returned as
    /// itself, so nothing is minted for it.
    fn substituted(&mut self, type_id: TypeId, entries: &[(TypeId, TypeId)]) -> TypeId {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return type_id;
        };
        if let Some((_, argument)) = entries.iter().find(|(parameter, _)| *parameter == type_id) {
            return *argument;
        }
        let Some(entry) = self.type_entry(&type_id).cloned() else {
            return type_id;
        };
        let rebuilt = match entry {
            Type::Generic(constraint_id) => {
                return entries
                    .iter()
                    .find(|(parameter, _)| *parameter == constraint_id)
                    .map_or(type_id, |(_, argument)| *argument);
            }
            Type::Struct(id, arguments) => {
                Type::Struct(id, self.substituted_all(&arguments, entries))
            }
            Type::Enum(id, arguments) => Type::Enum(id, self.substituted_all(&arguments, entries)),
            Type::Trait(id, arguments) => {
                Type::Trait(id, self.substituted_all(&arguments, entries))
            }
            Type::Dyn(id, arguments) => Type::Dyn(id, self.substituted_all(&arguments, entries)),
            Type::Tuple(elements, _) => {
                Type::Tuple(self.substituted_all(&elements, entries), TupleLabels::NONE)
            }
            Type::Array(element, length) => Type::Array(
                self.substituted(element, entries),
                self.substituted(length, entries),
            ),
            Type::Closure(parameters, returns, contexts, modes) => Type::Closure(
                self.substituted_all(&parameters, entries),
                self.substituted(returns, entries),
                contexts,
                modes,
            ),
            _ => return type_id,
        };
        if self.type_entry(&type_id) == Some(&rebuilt) {
            return type_id;
        }
        self.mint(rebuilt)
    }

    /// F137: a tuple LITERAL records no type of its own — `match (self,
    /// other)`, the derived `PartialEq` of an enum, is the shape — so its
    /// patterns had no element types to read a variant's arguments off, and
    /// a generic enum's variant pattern fell back to the DECLARATION's own
    /// parameters, which the impl's substitution does not bind (`Slots<any>`,
    /// refused). The tuple of its elements' settled types, minted.
    fn tuple_literal_type(&mut self, id: Id) -> Option<TypeId> {
        let Some(Expr::Tuple(elements)) = self.program.entity_map.get(&id).cloned() else {
            return None;
        };
        let mut types = Vec::with_capacity(elements.len());
        for element in elements {
            types.push(self.settled_value_type(element)?);
        }
        Some(self.mint(Type::Tuple(types, TupleLabels::NONE)))
    }

    /// F101: the element types of a tuple-family type in this instance — a
    /// tuple's own elements, or a mapped tuple's `(U in T: F<U>)` template
    /// with `U` bound to each element of `T` (itself a family, so a mapped
    /// tuple over a mapped tuple expands too). `None` for anything that is
    /// not a tuple family, or whose source is still open.
    fn tuple_elements(&mut self, type_id: TypeId) -> Option<Vec<TypeId>> {
        Some(
            self.tuple_family(type_id)?
                .into_iter()
                .map(|(element, _)| element)
                .collect(),
        )
    }

    /// [`Self::tuple_elements`] with the binder bindings that type each
    /// element — `(U, i32)` for a `(U in T: SignalCell<U>)` slot whose `T`
    /// element is `i32` — the transformer's `tuple_family_elements`: what a
    /// comprehension's body is emitted under, since it may name `U` itself.
    fn tuple_family(&mut self, type_id: TypeId) -> Option<Vec<(TypeId, Vec<(TypeId, TypeId)>)>> {
        let _guard = vilan_core::util::RecursionGuard::enter()?;
        let concrete = self.concrete(type_id);
        match self.type_entry(&concrete).cloned()? {
            Type::Tuple(elements, _) => Some(
                elements
                    .into_iter()
                    .map(|element| (element, Vec::new()))
                    .collect(),
            ),
            Type::Mapped(binder, family, template) => {
                let family = self.tuple_family(family)?;
                Some(
                    family
                        .into_iter()
                        .map(|(element, mut bindings)| {
                            let element = self.deeply_resolved(element);
                            bindings.push((binder, element));
                            let mapped = self.substituted(template, &bindings);
                            (self.deeply_resolved(mapped), bindings)
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }

    /// A type the program's table does not hold, in the minted-type overlay
    /// ([`Self::type_entry`] reads it).
    fn mint(&mut self, rebuilt: Type) -> TypeId {
        let minted = TypeId(u32::MAX - self.minted_types.len() as u32);
        self.minted_types.insert(minted, rebuilt);
        minted
    }

    fn substituted_all(
        &mut self,
        type_ids: &[TypeId],
        entries: &[(TypeId, TypeId)],
    ) -> Vec<TypeId> {
        type_ids
            .iter()
            .map(|type_id| self.substituted(*type_id, entries))
            .collect()
    }

    /// A type id under the active substitution: a bare `Generic` followed to
    /// what it is bound to, anything else left alone. The JS emitter's
    /// `resolve_type_id`, guard included — a substitution that binds a generic
    /// to ITSELF (which reconciling an impl's own parameter records) would
    /// otherwise loop forever.
    ///
    /// Only the HEAD is resolved here. A constructor-headed type is resolved
    /// structurally as it is rendered ([`Self::rust_type`] recurses into the
    /// arguments) and as it is keyed ([`Self::type_key`] does the same), which
    /// is the part the JS emitter has no use for and this one cannot do without.
    fn concrete(&self, type_id: TypeId) -> TypeId {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return type_id;
        };
        // The substitution is keyed by CONSTRAINT id, and a type id is looked up
        // directly before its `Type` is consulted. The direct hop is not an
        // optimisation: a nominal declaration's parameter can arrive as the
        // constraint id ITSELF — `enum Tree<T>`'s `Leaf(T)` records T's
        // constraint id, whose `Type` is `Any`, where `struct Pair<A, B>`'s
        // fields record `Generic(..)` nodes — so a `Generic`-only lookup
        // resolves a generic struct's field and leaves a generic enum's payload
        // abstract. Type ids are deliberately NOT interned
        // (`type_id_for_type`), so a key can only ever be the parameter it was
        // minted for.
        if let Some(bound) = self.current_substitution.get(&type_id) {
            // A binding to ITSELF, which reconciling an impl's own parameter
            // records: following it would loop forever, so it stays abstract.
            if *bound != type_id {
                return self.concrete(*bound);
            }
            return type_id;
        }
        match self.type_entry(&type_id) {
            Some(Type::Generic(constraint_id)) => {
                match self.current_substitution.get(constraint_id) {
                    Some(bound)
                        if !matches!(
                            self.type_entry(bound),
                            Some(Type::Generic(other)) if other == constraint_id
                        ) =>
                    {
                        self.concrete(*bound)
                    }
                    _ => type_id,
                }
            }
            // `Self` inside a trait default, which the analyzer types as the
            // trait itself. Rewritten only to the traits THIS body's `Self`
            // satisfies ([`Self::current_self_traits`]).
            Some(Type::Trait(trait_id, _)) if self.current_self_traits.contains(trait_id) => {
                match self.current_self_type {
                    Some(self_type) if self_type != type_id => self.concrete(self_type),
                    _ => type_id,
                }
            }
            _ => type_id,
        }
    }

    /// The trait declaring `default_id`, closed over its supertraits — the set
    /// a default body's `Self` satisfies.
    fn self_traits_of(&self, default_id: Id) -> HashSet<Id> {
        let mut out = HashSet::new();
        let Some((trait_id, _)) = self
            .program
            .traits
            .iter()
            .find(|(_, trait_)| trait_.declarations.values().any(|id| *id == default_id))
        else {
            return out;
        };
        let mut stack = vec![*trait_id];
        while let Some(id) = stack.pop() {
            if !out.insert(id) {
                continue;
            }
            if let Some(trait_) = self.program.traits.get(&id) {
                for supertrait_type_id in &trait_.supertraits {
                    if let Some(Type::Trait(super_id, _)) = self.type_entry(supertrait_type_id) {
                        stack.push(*super_id);
                    }
                }
            }
        }
        out
    }

    /// A stable key identifying a type under the active substitution — the
    /// instance memo's key, and the discriminator between two Rust types minted
    /// from one declaration.
    ///
    /// STRUCTURAL rather than id-keyed, for the reason `transformer.rs`'s
    /// `type_key` spells out (B95): a nominal `Type` carries its arguments as
    /// raw `TypeId`s, and inference can mint two ids for one type, so a key that
    /// followed the ids would emit one body twice. It is written here rather
    /// than borrowed because it must resolve THROUGH the substitution at every
    /// level — the JS one resolves only where it is asked to.
    ///
    /// It never fails. A type this emitter cannot RENDER still has to be keyed,
    /// or two instances it will refuse would collide and the refusal would name
    /// the wrong one.
    fn type_key(&self, type_id: TypeId) -> String {
        let mut key = String::new();
        self.write_type_key(type_id, &mut key);
        key
    }

    fn write_type_key(&self, type_id: TypeId, out: &mut String) {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            out.push_str("...");
            return;
        };
        let type_id = self.concrete(type_id);
        let Some(type_) = self.type_entry(&type_id) else {
            let _ = write!(out, "?{}", type_id.0);
            return;
        };
        match type_ {
            Type::Struct(id, arguments) => {
                let _ = write!(out, "S{}", id.0);
                self.write_key_arguments(arguments, out);
            }
            Type::Enum(id, arguments) => {
                let _ = write!(out, "E{}", id.0);
                self.write_key_arguments(arguments, out);
            }
            Type::Trait(id, arguments) => {
                let _ = write!(out, "T{}", id.0);
                self.write_key_arguments(arguments, out);
            }
            // A124 R3: a trait OBJECT keys apart from the trait it erases and
            // from every other instantiation of it. The backend refuses to
            // EMIT one (see `rust_type_inner`), but a key is read before a
            // type is rendered, and two keys that collided would make the
            // refusal name the wrong instance.
            Type::Dyn(id, arguments) => {
                let _ = write!(out, "D{}", id.0);
                self.write_key_arguments(arguments, out);
            }
            Type::Tuple(elements, _) => {
                out.push_str("Tup");
                self.write_key_arguments(elements, out);
            }
            Type::Closure(parameters, return_type_id, _, _) => {
                out.push_str("Fn");
                // A view parameter is a different Rust signature, so it keys
                // apart from the same closure type over values (B495: the
                // modes are the type's own).
                let views = self.program.closure_parameter_views(type_);
                if views.iter().any(Option::is_some) {
                    for view in views {
                        out.push_str(match view {
                            Some(true) => "M",
                            Some(false) => "R",
                            None => "V",
                        });
                    }
                }
                self.write_key_arguments(parameters, out);
                out.push_str("->");
                self.write_type_key(*return_type_id, out);
            }
            // The length keys through the same walk (array-lengths.md §8.1):
            // `Arr[i32;3]` for every `[i32; 3]`, whatever spelled the 3.
            Type::Array(element_type_id, length) => {
                out.push_str("Arr[");
                self.write_type_key(*element_type_id, out);
                out.push(';');
                self.write_type_key(*length, out);
                out.push(']');
            }
            Type::Length(length) => {
                let _ = write!(out, "{length}");
            }
            // A generic the substitution did not reach is an ABSTRACT type, and
            // two distinct binders are two distinct abstract types — so this one
            // position stays id-keyed, exactly as the JS emitter's does.
            Type::Generic(constraint_id) => {
                let _ = write!(out, "G{}", constraint_id.0);
            }
            Type::Void => out.push_str("void"),
            // F119: a function item's own type keys by the item — `describe`
            // names every one "a function value", and two items of different
            // signatures are two Rust closure types.
            Type::Function(function_id) => {
                let _ = write!(out, "Item{}", function_id.0);
            }
            other => {
                let _ = write!(out, "X{}", describe(other));
            }
        }
    }

    fn write_key_arguments(&self, arguments: &[TypeId], out: &mut String) {
        out.push('<');
        for argument in arguments {
            self.write_type_key(*argument, out);
            out.push(',');
        }
        out.push('>');
    }

    /// The bindings the active substitution provides for the generics a
    /// callee's signature mentions — for a generic call inside a monomorphized
    /// body whose type arguments come only from the enclosing instantiation, so
    /// the analyzer recorded no substitution of its own. The JS emitter's
    /// `inherited_substitution`.
    fn inherited_substitution(&self, target_id: Id) -> HashMap<TypeId, TypeId> {
        if self.current_substitution.is_empty() {
            return HashMap::default();
        }
        let Some(function) = self.program.functions.get(&target_id) else {
            return HashMap::default();
        };
        let mut generics = mono::signature_generics(self.program, target_id);
        // A generic parameter the SIGNATURE does not mention still has to be
        // bound when the enclosing instantiation can bind it: `fun make<T>():
        // T` is covered by the return type, but `T::describe()` inside a body
        // whose `T` is the caller's own is not reachable from either list.
        for constraint_id in &function.generic_parameter_constraint_ids {
            if !generics.contains(constraint_id) {
                generics.push(*constraint_id);
            }
        }
        generics
            .into_iter()
            .filter_map(|constraint_id| {
                self.current_substitution
                    .get(&constraint_id)
                    .map(|type_id| (constraint_id, *type_id))
            })
            .collect()
    }

    /// The generic binding to monomorphize a call's callee with, from whichever
    /// channel carries it — the written type arguments (`id<i32>`), the
    /// receiver/own-generic substitution the analyzer recorded, or the inherited
    /// slice of the active one. The JS emitter's `call_substitution`, B192's
    /// merge included: a written list is a PREFIX laid OVER the recorded
    /// substitution, never a replacement for it.
    fn call_substitution(
        &self,
        call_id: Id,
        target_id: Id,
        generic_argument_ids: &[TypeId],
    ) -> HashMap<TypeId, TypeId> {
        let function = self.program.functions.get(&target_id);
        let is_generic =
            function.is_some_and(|function| !function.generic_parameter_constraint_ids.is_empty());
        let mut substitution = match self.program.method_call_substitution.get(&call_id) {
            Some(recorded) => recorded.clone(),
            None => self.inherited_substitution(target_id),
        };
        if is_generic && !generic_argument_ids.is_empty() {
            for (constraint_id, argument_id) in function
                .expect("a generic callee is a function")
                .generic_parameter_constraint_ids
                .iter()
                .copied()
                .zip(generic_argument_ids.iter().copied())
            {
                substitution.insert(constraint_id, argument_id);
            }
        }
        // The call's OWN generic values, recorded positionally by the analyzer
        // where the written-argument channel carries nothing (a bound method
        // reached through a trait surface).
        if let Some(values) = self.program.own_generic_call_bindings.get(&call_id)
            && let Some(function) = function
        {
            for (constraint_id, value) in function
                .generic_parameter_constraint_ids
                .iter()
                .zip(values.iter())
            {
                substitution.insert(*constraint_id, *value);
            }
        }
        substitution
    }

    /// Closes a call's OPEN bindings from the position the call fills (B370's
    /// law, on the generic-call path — the rule [`Emitter::variant_arguments`]
    /// and [`Emitter::struct_arguments_at`] already apply to a constructor).
    ///
    /// `let cell: SignalCell<List<i32>> = SignalCell::new([])` records `T` as
    /// `List<?>` at the call — the empty literal says nothing, and the
    /// annotation is what closes it — and `Signal::new(Map::new())` leaves both
    /// of `Map`'s arguments open the same way. JavaScript has one array and
    /// never had to ask; natively an open binding is a refusal (or, minted, a
    /// second Rust type). So a binding that is not GROUNDED, or a generic
    /// parameter the call left unbound, is bound by matching the callee's
    /// declared return type against the position's type — only when the
    /// position is itself grounded, and never over a binding that already is.
    fn close_open_bindings_from_position(
        &self,
        substitution: &mut HashMap<TypeId, TypeId>,
        target: Id,
    ) {
        let Some(expected) = self
            .expected_type
            .filter(|type_id| self.is_grounded(*type_id))
        else {
            return;
        };
        let Some(function) = self.program.functions.get(&target) else {
            return;
        };
        let Some(returns) = function.return_type_id else {
            return;
        };
        let mut open: Vec<TypeId> = substitution
            .iter()
            .filter(|(_, bound)| !self.is_grounded(**bound))
            .map(|(constraint_id, _)| *constraint_id)
            .collect();
        // The callee's own parameters AND the ones its signature mentions from
        // an enclosing declaration — `Map::new`'s `K` and `V` are the impl's,
        // not the function's.
        let mut unbound = function.generic_parameter_constraint_ids.clone();
        unbound.extend(mono::signature_generics(self.program, target));
        for constraint_id in unbound {
            if !substitution.contains_key(&constraint_id) && !open.contains(&constraint_id) {
                open.push(constraint_id);
            }
        }
        if open.is_empty() {
            return;
        }
        let mut bound: HashMap<TypeId, TypeId> = HashMap::default();
        self.bind_parameters(&open, returns, self.concrete(expected), &mut bound);
        for (constraint_id, type_id) in bound {
            if self.is_grounded(type_id) {
                substitution.insert(constraint_id, type_id);
            }
        }
    }

    /// Closes a call's still-OPEN own generic parameters from the ARGUMENTS it
    /// is handed (F38) — the channel [`Self::close_open_bindings_from_position`]
    /// is the return-side twin of.
    ///
    /// `ok.and_then(|n| Ok(n * 2))`: the analyzer records `T` and `E` (the
    /// receiver's) and nothing for `and_then<U>`'s own `U`, because no written
    /// argument names it and the position — a receiver of `.unwrap_or(0)` — has
    /// no type of its own to close it from. The closure's recorded type
    /// (`|i32| Result<i32, ?>`) against the declared `|T| Result<U, E>` does.
    /// Only a parameter the substitution leaves unbound or ungrounded is
    /// touched, and only with a grounded answer — the rule the position channel
    /// keeps.
    fn close_open_bindings_from_arguments(
        &mut self,
        substitution: &mut HashMap<TypeId, TypeId>,
        target: Id,
        argument_ids: &[Id],
    ) {
        let Some(function) = self.program.functions.get(&target).cloned() else {
            return;
        };
        let open: Vec<TypeId> = function
            .generic_parameter_constraint_ids
            .iter()
            .copied()
            .filter(|constraint_id| {
                substitution
                    .get(constraint_id)
                    .is_none_or(|bound| !self.is_grounded(*bound))
            })
            .collect();
        if open.is_empty() {
            return;
        }
        let mut bound: HashMap<TypeId, TypeId> = HashMap::default();
        // The call's own bindings are in force while the arguments are read, so
        // a closure parameter typed at the receiver's `T` reads as what `T` is
        // here.
        let saved = self.enter_substitution(substitution.clone().into_iter().collect());
        for (parameter_id, argument) in function.parameters.iter().zip(argument_ids) {
            let Some(parameter) = self.program.parameters.get(parameter_id) else {
                continue;
            };
            // A closure LITERAL carries no type of its own: its parts do. The
            // declared closure type's return binds against the body's tail,
            // and its parameters against the literal's parameters.
            if let Some(Expr::Closure(closure_id)) = self.program.entity_map.get(argument)
                && let Some(closure) = self.program.closures.get(closure_id)
                && let Some(Type::Closure(declared_parameters, declared_return, _, _)) =
                    self.type_entry(&parameter.type_id)
            {
                for (declared, literal) in declared_parameters.iter().zip(&closure.parameters) {
                    if let Some(literal) = self.program.parameters.get(literal) {
                        self.bind_parameters(
                            &open,
                            *declared,
                            self.concrete(literal.type_id),
                            &mut bound,
                        );
                    }
                }
                let (declared_return, tail) = (*declared_return, closure.return_);
                match closure.return_type_id.or_else(|| self.type_of(tail)) {
                    Some(tail_type) => {
                        self.bind_parameters(
                            &open,
                            declared_return,
                            self.concrete(tail_type),
                            &mut bound,
                        );
                    }
                    // A tail the analyzer typed nowhere — a variant
                    // constructor, `Ok(n * 2)` — is read through the
                    // constructor's own arguments, which is the answer
                    // [`Self::variant_arguments`] already gives its emission.
                    None => {
                        self.bind_through_a_constructor(&open, declared_return, tail, &mut bound)
                    }
                }
                continue;
            }
            let Some(actual) = self.type_of(*argument) else {
                continue;
            };
            self.bind_parameters(&open, parameter.type_id, self.concrete(actual), &mut bound);
        }
        self.current_substitution = saved;
        for (constraint_id, type_id) in bound {
            if self.is_grounded(type_id) {
                substitution.insert(constraint_id, type_id);
            }
        }
    }

    /// Binds `open` against a variant-constructor CALL whose enum `pattern`
    /// names, through the arguments the constructor instantiates its enum at.
    fn bind_through_a_constructor(
        &mut self,
        open: &[TypeId],
        pattern: TypeId,
        constructed: Id,
        out: &mut HashMap<TypeId, TypeId>,
    ) {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&constructed) else {
            return;
        };
        let Some(call) = self.program.function_calls.get(call_id) else {
            return;
        };
        let argument_ids = call.argument_ids.clone();
        let variant = match self.program.entity_map.get(&call.subject_id) {
            Some(&Expr::EnumVariant(enum_id, index)) => Some((enum_id, index)),
            Some(Expr::Local(declaration)) => match self.program.entity_map.get(declaration) {
                Some(&Expr::EnumVariant(enum_id, index)) => Some((enum_id, index)),
                _ => None,
            },
            _ => None,
        };
        let Some((enum_id, index)) = variant else {
            return;
        };
        let Some(Type::Enum(pattern_enum, pattern_arguments)) = self.type_entry(&pattern).cloned()
        else {
            return;
        };
        if pattern_enum != enum_id {
            return;
        }
        let Some(declaration) = self.program.enums.get(&enum_id).cloned() else {
            return;
        };
        let Some(variant) = declaration.variants.get(index) else {
            return;
        };
        // The enum's own parameters from the constructor's arguments, as
        // [`Self::variant_arguments`] binds them — and then each one the
        // pattern names at the same position.
        let parameters = &declaration.generic_parameter_constraint_ids;
        let mut enum_bound: HashMap<TypeId, TypeId> = HashMap::default();
        for (data_type_id, argument) in variant.data_type_ids.iter().zip(&argument_ids) {
            if let Some(argument_type) = self.operand_type(*argument) {
                let concrete = self.concrete(argument_type);
                self.bind_parameters(parameters, *data_type_id, concrete, &mut enum_bound);
            }
        }
        for (parameter, inner_pattern) in parameters.iter().zip(&pattern_arguments) {
            if let Some(argument) = enum_bound.get(parameter) {
                self.bind_parameters(open, *inner_pattern, *argument, out);
            }
        }
    }

    /// An operand's type where the analyzer banked none for the expression
    /// itself: an ARITHMETIC binary expression is its LEFT operand's type
    /// (vilan has no implicit widening — both sides are one type, and a literal
    /// takes its partner's), so `n * 2` is `n`'s. Only the left is read, and
    /// never through a `+` that touches a string: `"" + "text " + n` is an
    /// i-string's concatenation and a `str`, which reading an operand would
    /// get wrong — so that answers nothing and the parameter stays unbound
    /// (a refusal by name, never a guess).
    fn operand_type(&self, id: Id) -> Option<TypeId> {
        if let Some(recorded) = self.type_of(id) {
            return Some(recorded);
        }
        match self.program.entity_map.get(&id)? {
            Expr::Binary(
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem,
                left,
                _,
            ) if !self.concatenates_a_string(id) => self.operand_type(*left),
            // A concatenation IS a `str` — the one answer the operands cannot
            // be trusted for, so it is read off the type table instead.
            Expr::Binary(BinaryOp::Add, _, _) => self.str_type(),
            _ => None,
        }
    }

    /// The type table's `str`, if the program interned one (every program
    /// that concatenates did).
    fn str_type(&self) -> Option<TypeId> {
        self.program
            .type_id_to_type_map
            .iter()
            .filter(|(_, resolved)| {
                matches!(resolved, Type::Struct(struct_id, arguments)
                    if arguments.is_empty()
                        && self.program.structs.get(struct_id).is_some_and(|declaration| declaration.name == "str"))
            })
            .map(|(type_id, _)| type_id)
            .min_by_key(|type_id| type_id.0)
    }

    /// Whether a `+` chain has a string literal or a `str`-typed operand
    /// anywhere in it.
    fn concatenates_a_string(&self, id: Id) -> bool {
        match self.program.entity_map.get(&id) {
            Some(Expr::String(_) | Expr::MultilineString(_)) => true,
            Some(Expr::Binary(BinaryOp::Add, left, right)) => {
                self.concatenates_a_string(*left) || self.concatenates_a_string(*right)
            }
            _ => self.is_str(id),
        }
    }

    /// The substitution a trait DEFAULT body is specialized under: the trait's
    /// own generic parameters bound to the arguments `type_id` implements the
    /// trait at, plus the providing impl's binders bound from the concrete
    /// receiver. The JS emitter's `trait_parameter_substitution` (B58).
    ///
    /// F75: plus the binders of the impl that PROVIDES a blanket's bound, as
    /// [`Self::dispatch_to_member`] adds them for a member (F58). A default
    /// reached through `impl type S: Source<type T> with Flow<T>` at `S =
    /// W<str>` binds `T` from `impl W<type P> with Source<Option<P>>` — as
    /// `Option<P>`, in the provider's binder — and without `P = str` beside it
    /// `w.effect(..)` was refused as an unbound parameter of `W`. The JS
    /// emitter needs no concrete type, so its half stays as it is.
    fn trait_parameter_substitution(
        &self,
        default_id: Id,
        type_id: TypeId,
    ) -> HashMap<TypeId, TypeId> {
        let mut substitution =
            mono::trait_parameter_substitution(self.program, None, default_id, type_id);
        let declaring_trait = self
            .program
            .traits
            .iter()
            .find(|(_, trait_)| trait_.declarations.values().any(|id| *id == default_id))
            .map(|(trait_id, _)| *trait_id);
        if let Some(trait_id) = declaring_trait
            && let Some(implementation) =
                impl_select::select_implementation(self.program, None, type_id, trait_id)
        {
            impl_select::bind_provider_binders(
                self.program,
                implementation.subject,
                &mut substitution,
            );
        }
        substitution
    }

    /// Composes `entries` onto the substitution in force and installs the
    /// result, answering the old one for the caller to restore.
    ///
    /// COMPOSES rather than replaces, for B244's reason: a bound type that is
    /// constructor-headed with a generic inside (`Option<T>`) cannot be grounded
    /// at the point of binding, so dropping the outer entries strands that inner
    /// `T`. Keeping the ones the inner entries do not shadow leaves the chain
    /// walkable, and [`Self::concrete`] already follows a binding to a binding.
    fn enter_substitution(&mut self, entries: Vec<(TypeId, TypeId)>) -> HashMap<TypeId, TypeId> {
        let mut composed = self.current_substitution.clone();
        composed.extend(entries);
        std::mem::replace(&mut self.current_substitution, composed)
    }

    /// `substitution`'s entries with every bound type resolved under the
    /// substitution in force, ordered by constraint id — the memo key's input,
    /// and the composition's.
    fn resolved_entries(&self, substitution: &HashMap<TypeId, TypeId>) -> Vec<(TypeId, TypeId)> {
        let mut entries: Vec<(TypeId, TypeId)> = substitution
            .iter()
            .map(|(constraint_id, type_id)| (*constraint_id, self.concrete(*type_id)))
            .collect();
        entries.sort_by_key(|(constraint_id, _)| constraint_id.0);
        entries
    }

    // ------------------------------------------------------------- names ---

    fn binding_name(&self, id: Id) -> String {
        // J6: a context-threaded hidden parameter has no `parameters` record to
        // take a name from — it is not source. Its name says what it is, so an
        // emitted signature carrying one reads honestly.
        // F168: and naming one is what makes an instance declare it — every
        // text that reads the parameter is written through here, so the set
        // this records is the body's own (`Self::function_body`).
        if self.program.context_hidden_parameters.contains_key(&id) {
            self.referenced_hidden.borrow_mut().insert(id);
            return format!("context_{}", id.0);
        }
        let name = self
            .program
            .variables
            .get(&id)
            .map(|variable| variable.name)
            .or_else(|| {
                self.program
                    .parameters
                    .get(&id)
                    .map(|parameter| parameter.name)
            })
            .unwrap_or("x");
        if name == "self" {
            return "this".to_string();
        }
        format!("{}_{}", sanitize(name), id.0)
    }

    // ------------------------------------------------------------- types ---

    /// What a type IS, under the substitution in force. Every "what shape is
    /// this" question in the walk goes through here, so a generic parameter is
    /// followed to its binding in ONE place — a second spelling that forgot to
    /// is how a monomorphized body comes to ask about `T` instead of `i32`.
    fn resolve(&self, type_id: TypeId) -> Option<&Type> {
        self.type_entry(&self.concrete(type_id))
    }

    fn rust_type(&mut self, type_id: TypeId, span: Span) -> Result<String, Error> {
        let rendered = self.rust_type_inner(type_id, span);
        match rendered {
            Err(error) if self.census => {
                self.host_gaps.insert(census_entry(&error));
                Ok("()".to_string())
            }
            other => other,
        }
    }

    fn rust_type_inner(&mut self, type_id: TypeId, span: Span) -> Result<String, Error> {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return Err(unsupported("a type nested past the recursion guard", span));
        };
        let type_id = self.concrete(type_id);
        let Some(resolved) = self.resolve(type_id).cloned() else {
            return Err(unsupported("a value whose type did not resolve", span));
        };
        match resolved {
            Type::Void => Ok("()".to_string()),
            // F101: a mapped tuple `(U in T: F<U>)` is a tuple per
            // instantiation — `T = (i32, str)` gives `(F<i32>, F<str>)` — so
            // it renders as the tuple its family expands to here.
            Type::Mapped(..) => {
                let Some(elements) = self.tuple_elements(type_id) else {
                    return Err(unsupported(
                        "a mapped tuple whose source tuple did not resolve",
                        span,
                    ));
                };
                let tuple = self.mint(Type::Tuple(elements, TupleLabels::NONE));
                self.rust_type(tuple, span)
            }
            Type::Tuple(elements, _) => {
                let mut parts = Vec::new();
                for element in &elements {
                    parts.push(self.rust_type(*element, span)?);
                }
                // F94: a ONE-element tuple — the pack `count(1)` collects — is
                // `(T,)`; `(T)` is only a parenthesised `T`.
                if parts.len() == 1 {
                    return Ok(format!("({},)", parts[0]));
                }
                Ok(format!("({})", parts.join(", ")))
            }
            Type::Array(element, length) => {
                let on_the_heap = self.array_lives_on_the_heap(element, length);
                let length = self.array_length_at(length, span)?;
                let element = self.rust_type(element, span)?;
                if on_the_heap {
                    return Ok(format!("vilan_rt::HeapArray<{element}, {length}>"));
                }
                Ok(format!("[{element}; {length}]"))
            }
            Type::Closure(parameters, return_type, contexts, modes) => {
                // Read and CLEAR: the flag belongs to this position's outermost
                // closure, not to a closure nested inside its own signature.
                let is_async = std::mem::take(&mut self.expects_async);
                // A view parameter (`|&mut T| void`) is a reference in the
                // signature, as the closure literal that lands here binds it
                // (`move |list: &mut Vec<i32>|`) — the type's own modes say
                // which (B495), on every route the type took to get here.
                let views: Vec<Option<bool>> = modes
                    .iter()
                    .map(|mode| self.program.parameter_mode(*mode).view())
                    .collect();
                let mut parts = Vec::new();
                for (index, parameter) in parameters.iter().enumerate() {
                    let rendered = self.rust_type(*parameter, span)?;
                    parts.push(match views.get(index).copied().flatten() {
                        Some(true) => format!("&mut {rendered}"),
                        Some(false) => format!("&{rendered}"),
                        None => rendered,
                    });
                }
                // B309: the `context` clause is part of the TYPE, and
                // `context::thread_contexts` appends one hidden parameter per
                // clause entry to every closure that lands in this position —
                // so the type has to name them or the emitted `Fn` has the
                // wrong arity. The value type is the context binding's, under
                // an `Option` for the safe flavour, and the flavour is the one
                // the closures themselves settled.
                //
                // F61: in the PASS's order — by declaration (`Plan::contexts`,
                // sorted by id), which is how it appends a literal's hidden
                // parameters and a call's hidden arguments — and never the
                // clause as written: `context (second, first)` typed the
                // slots `(str, i32)` while the literal landing there took
                // `(i32, str)`, and rustc refused it.
                let mut contexts = contexts;
                contexts.sort_by_key(|context| context.0);
                for context in &contexts {
                    parts.push(self.context_clause_type(*context, type_id, span)?);
                }
                let returned = self.rust_type(return_type, span)?;
                // F16, applied as ruled: a closure VALUE that can reach a
                // storing position is counted. A closure TYPE written in a
                // signature or a field is exactly such a position — the only
                // closure that is provably call-only is a parameter this
                // emitter can see the body of, and `parameter_type` decides
                // that one. Everything else is `Rc<dyn Fn>`.
                // An `async |T| U` answers a FUTURE, and the call site awaits
                // it — which is what `Boxed<U>` is for. `std::http`'s
                // `Server.request_handler` is the shape, and without this the
                // emitted `.await` met a plain `Response`.
                let returned = if is_async {
                    format!("vilan_rt::executor::Boxed<{returned}>")
                } else {
                    returned
                };
                Ok(format!(
                    "std::rc::Rc<dyn Fn({}) -> {}>",
                    parts.join(", "),
                    returned
                ))
            }
            Type::Struct(id, arguments) => self.nominal_struct(id, &arguments, span),
            Type::Enum(id, arguments) => self.nominal_enum(id, &arguments, span),
            // F119: a function ITEM's own type — `let f = nothing;` binds it
            // without an annotation, and a blanket over `T` instantiated there
            // names it. Its value is the counted closure [`Self::function_value`]
            // builds, so the type is that closure's.
            Type::Function(function_id) => self.function_item_type(function_id, span),
            // F18 slice 2: `any`. It exists for `std::db`'s bind list, and
            // `vilan_rt::Any` says what its scope is — not a dynamic type
            // system, just the value type a heterogeneous list needs where the
            // JS backend has a bare array.
            Type::Any => Ok("vilan_rt::Any".to_string()),
            // A124 R3 / F1: a `dyn` lowers natively to a FAT POINTER —
            // `vilan_rt::Dyn<dyn ObjectX>`, the counted value pointer beside
            // Rust's own vtable for the per-object trait this emitter writes,
            // the shape a closure already takes (`Rc<dyn Fn(..)>`).
            Type::Dyn(trait_id, arguments) => {
                let object = self.ensure_object_trait(trait_id, &arguments, span)?;
                Ok(format!("vilan_rt::Dyn<dyn {}>", object.name))
            }
            // A generic the substitution did not reach. The refusal names the
            // PARAMETER, because which one went unbound is the whole diagnosis
            // when it happens.
            Type::Generic(constraint_id) => Err(unsupported(
                &format!(
                    "a value of an unbound generic type parameter ({})",
                    self.generic_name(constraint_id)
                ),
                span,
            )),
            other => Err(unsupported(
                &format!("a value of type `{}`", describe(&other)),
                span,
            )),
        }
    }

    /// Which generic parameter went unbound, for a refusal whose whole
    /// diagnosis is that. Only a `trait` records its parameters' written NAMES,
    /// so everything else is named by its declaration and position — which is
    /// what a reader needs either way.
    fn generic_name(&self, constraint_id: TypeId) -> String {
        for trait_ in self.program.traits.values() {
            if let Some(position) = trait_
                .generic_parameter_constraint_ids
                .iter()
                .position(|id| *id == constraint_id)
            {
                return match trait_.generic_parameter_names.get(position) {
                    Some(name) => format!("`{name}` of trait `{}`", trait_.name),
                    None => format!("parameter {} of trait `{}`", position + 1, trait_.name),
                };
            }
        }
        let position_in = |constraints: &[TypeId]| {
            constraints
                .iter()
                .position(|id| *id == constraint_id)
                .map(|position| position + 1)
        };
        for function in self.program.functions.values() {
            if let Some(position) = position_in(&function.generic_parameter_constraint_ids) {
                return format!("parameter {position} of `{}`", function.name);
            }
        }
        for declaration in self.program.structs.values() {
            if let Some(position) = position_in(&declaration.generic_parameter_constraint_ids) {
                return format!("parameter {position} of struct `{}`", declaration.name);
            }
        }
        for declaration in self.program.enums.values() {
            if let Some(position) = position_in(&declaration.generic_parameter_constraint_ids) {
                return format!("parameter {position} of enum `{}`", declaration.name);
            }
        }
        format!("#{}", constraint_id.0)
    }

    /// Whether `any` appears ANYWHERE inside a type.
    ///
    /// Nested, because the openness that mints a second Rust type need not be
    /// at the top: `delta-law.vl` instantiates `SeqOp<List<any>>` beside
    /// `SeqOp<List<i32>>`, and a check that looked only at the outermost
    /// argument saw a grounded `List` and minted both.
    fn mentions_any(&self, type_id: TypeId) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        match self.resolve(type_id) {
            Some(Type::Any) => true,
            Some(
                Type::Struct(_, arguments) | Type::Enum(_, arguments) | Type::Tuple(arguments, _),
            ) => arguments
                .clone()
                .iter()
                .any(|inner| self.mentions_any(*inner)),
            Some(Type::Array(element, _)) => {
                let element = *element;
                self.mentions_any(element)
            }
            Some(Type::Closure(parameters, returns, _, _)) => {
                let (parameters, returns) = (parameters.clone(), *returns);
                parameters.iter().any(|inner| self.mentions_any(*inner))
                    || self.mentions_any(returns)
            }
            _ => false,
        }
    }

    /// A nominal type instantiated at `any` is REFUSED, even though `any`
    /// itself now renders (F18 slice 2).
    ///
    /// `Type::Any` is the analyzer's "open at this position", and a generic
    /// whose argument is open is the B357 shape: the site records `SeqOp<any>`
    /// while the binding beside it is `SeqOp<i32>`, and grounding the open one
    /// mints a SECOND Rust type where the JS backend has one array. That is
    /// exactly what `delta-law.vl` and `generic-adapter-dispatch.vl` did the
    /// moment `any` stopped being a refusal — `Reset(Vec<vilan_rt::Any>)`
    /// handed a `Vec<i32>`.
    ///
    /// The check sits at the two MINT points themselves (`ensure_struct` and
    /// `ensure_enum`) rather than at `nominal_struct`/`nominal_enum`, because
    /// a variant CONSTRUCTOR reaches the mint through `variant_path` and would
    /// otherwise walk past it — which is exactly the site `delta-law.vl`
    /// failed at.
    ///
    /// Asking only where a type is about to be minted is what
    /// is what makes `List<any>` — the whole reason `any` renders — untouched:
    /// `List`, `Option` and `Result` are answered by name as `Vec<_>`,
    /// `Option<_>` and `Result<_, _>` and mint nothing, so `std::db`'s bind
    /// list works while a user aggregate at an open argument keeps the refusal
    /// it had.
    fn refuse_an_any_argument(&self, arguments: &[TypeId], span: Span) -> Result<(), Error> {
        if arguments
            .iter()
            .any(|argument| self.mentions_any(*argument))
        {
            return Err(unsupported(
                "a generic type instantiated at `any` (the site's argument is still open)",
                span,
            ));
        }
        Ok(())
    }

    fn nominal_struct(
        &mut self,
        id: Id,
        arguments: &[TypeId],
        span: Span,
    ) -> Result<String, Error> {
        let Some(declaration) = self.program.structs.get(&id) else {
            return Err(unsupported("an unresolved struct", span));
        };
        let name = declaration.name;
        if let Some(scalar) = scalar_type(name) {
            return Ok(scalar.to_string());
        }
        let external = declaration.external;
        let mut rendered = Vec::new();
        for argument in arguments {
            // A LENGTH argument (`struct Ring<T, const N>` at `Ring<i32, 3>`,
            // array-lengths.md S3) is no Rust type: the instance minted below
            // is keyed by it and renders its fields' `[T; 3]` from it.
            if matches!(self.resolve(*argument), Some(Type::Length(_))) {
                continue;
            }
            rendered.push(self.rust_type(*argument, span)?);
        }
        // A name is only a RUNTIME type when std declared it `external`. The
        // shortcuts below used to be keyed on the name alone, which quietly
        // claimed three vilan STRUCTS that merely share a name with a runtime
        // one: `Map<K, V>` and `Set<T>` are I1's wrappers over the raw
        // `NativeMap` (they hold the original key beside the value so `keys()`
        // answers real `K`s), and `SignalCell<T>` is a pair of `Shared`s with
        // its own `subscribers` list. Emitting `vilan_rt::Map` for the wrapper
        // dropped the wrapper's field and its methods' bodies then read a field
        // of a type that has none. No program reached it because every one of
        // the three needs `Hash` first, which was refused above — F20's whole
        // subject.
        if !external {
            return Ok(self.ensure_struct(id, arguments, span)?.name);
        }
        match name {
            "List" => Ok(format!(
                "Vec<{}>",
                rendered
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "()".to_string())
            )),
            // The raw one-parameter JS `Map` (`hash_table.vl`), whose key type
            // is FIXED as `Hash` rather than generic, so its one written
            // argument is the VALUE: a `HashTable<V>` is a
            // `vilan_rt::Map<Hash, V>`.
            "HashTable" => Ok(format!(
                "vilan_rt::Map<vilan_rt::Hash, {}>",
                rendered
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "()".to_string())
            )),
            // M191: the keyed table under `HashMap`/`HashSet` (`native_map.vl`)
            // — keyed by `Hash`, the original key beside an `Option<V>` slot.
            "NativeMap" => Ok(format!(
                "vilan_rt::NativeMap<{}, {}>",
                rendered
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "()".to_string()),
                rendered.get(1).cloned().unwrap_or_else(|| "()".to_string())
            )),
            // F20: the opaque canonical key (`hash.vl`'s `external struct
            // Hash`). `vilan_rt::Hash` documents why it has four arms.
            "Hash" => Ok("vilan_rt::Hash".to_string()),
            // F118: `std::tuple`'s key — the position alone at run time.
            "TupleKey" => Ok("vilan_rt::TupleKey".to_string()),
            "Shared" => Ok(format!(
                "vilan_rt::Shared<{}>",
                rendered
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "()".to_string())
            )),
            // C14's back edge (`shared.vl`): `Weak<T>` names a cell without
            // keeping it alive. On JS it is the identity because nothing
            // counts; natively the count is real, which is the whole reason the
            // std surface answers an `Option`.
            "Weak" => Ok(format!(
                "vilan_rt::Weak<{}>",
                rendered
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "()".to_string())
            )),
            // J6: the four host types the executor IS.
            "Task" => Ok(format!(
                "vilan_rt::executor::Task<{}>",
                rendered
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "()".to_string())
            )),
            "Nursery" => Ok("vilan_rt::executor::Nursery".to_string()),
            "CancelSignal" => Ok("vilan_rt::executor::CancelSignal".to_string()),
            "TimerHandle" => Ok("vilan_rt::executor::TimerHandle".to_string()),
            // F18: the host types `vilan_rt::http` IS. `std::http` declares its
            // node handles as `external struct`s, exactly as `std::task`
            // declares `Task`, so they arrive here for the same reason and are
            // answered the same way. The `external` gate is above, so this arm
            // cannot claim a vilan struct that merely shares one of the names.
            _ if let Some(native) = http_host_type(name) => Ok(native.to_string()),
            // F18 slice 2: `std::db`'s three host types, which are
            // `vilan-rt-sqlite`'s — a SEPARATE crate (Order 39's R1), linked
            // only when a program reaches one of them. Naming one is what
            // records that reach: see [`Emitter::reaches_sqlite`].
            "Database" | "Statement" | "Row" => {
                self.reaches_sqlite = true;
                Ok(format!("vilan_rt_sqlite::{name}"))
            }
            // F32 (RULED (b), Order 40): `BigInt` is an `i128` natively — the
            // documented LIMIT. `vilan_rt::BigInt` says what that buys and
            // what it costs; it is a newtype and not a bare `i128` because
            // node prints a `BigInt` with its `n`.
            "BigInt" => Ok("vilan_rt::BigInt".to_string()),
            // debugging.md S0: `std::debug::Location`, a call site.
            "Location" => Ok("vilan_rt::Location".to_string()),
            // F18 slice 2: `std::json`'s opaque host value. It stands apart
            // from the HTTP table because it is a different module's host
            // surface and because two of the HTTP bindings (`headers`,
            // `remoteAddress`) ANSWER one — the dependency runs this way and
            // not the other.
            "JsonValue" => Ok("vilan_rt::json::JsonValue".to_string()),
            // F18 slice 3: node:crypto's `Hash`, which `std::rpc::server`'s
            // WebSocket handshake chains through (`create_hash` → `update` →
            // `digest`). std names it `NodeHash` so it cannot be read as
            // `std::hash::Hash`, the `"Hash"` arm above.
            "NodeHash" => Ok("vilan_rt::crypto::NodeHash".to_string()),
            // `std::fs`'s `fs.Stats`, which `stat` copies three fields out of.
            "RawStat" => Ok("vilan_rt::fs::RawStat".to_string()),
            // F156: `std::fs`'s options object and its `Dirent`, and the
            // `Date` `std::time` renders an `Instant` through.
            "FsOptions" => Ok("vilan_rt::fs::FsOptions".to_string()),
            "RawEntry" => Ok("vilan_rt::fs::RawEntry".to_string()),
            "HostDate" => Ok("vilan_rt::time::HostDate".to_string()),
            // F1 S1b: `std::rpc`'s WebSocket CLIENT — the host class, its
            // message event and the dial's abort listener — and the
            // `ArrayBuffer` a binary message's `data` is, which natively is
            // the same shared buffer `Bytes` is. Gated on std's declaration,
            // because all four are common enough names for an app's own
            // `external struct` to carry one.
            _ if let Some(native) = self.std_declared(id).then(|| ws_host_type(name)).flatten() => {
                Ok(native.to_string())
            }
            // F40: node's `Buffer`, under whatever name the program gave it —
            // recognized by the binding that answers it, not by the name.
            _ if self.node_buffer_struct(id) => {
                self.reaches_crypto = true;
                Ok("vilan_rt_crypto::NodeBuffer".to_string())
            }
            // M185: `std::image::Image`, recognized by the helper that reads
            // it (see [`Emitter::image_struct`]) — `Image` is too common a
            // name for the name to be evidence.
            _ if self.image_struct(id) => {
                self.reaches_image = true;
                Ok("vilan_rt_image::Image".to_string())
            }
            // native-ui.md P1: `std::gfx`'s two host values, recognized the
            // same way, by the helper that reads each.
            _ if self.struct_read_by(id, "__gfx_layout_number") => {
                self.reaches_gfx = true;
                Ok("vilan_rt_gfx::TextLayout".to_string())
            }
            _ if self.struct_read_by(id, "__gfx_texture_size") => {
                self.reaches_gfx = true;
                Ok("vilan_rt_gfx::Image".to_string())
            }
            // gfx-path.md S2: `Path` and `PathBuilder`, by their readers too.
            _ if self.struct_read_by(id, "__gfx_path_number") => {
                self.reaches_gfx = true;
                Ok("vilan_rt_gfx::Path".to_string())
            }
            _ if self.struct_read_by(id, "__gfx_path_segment") => {
                self.reaches_gfx = true;
                Ok("vilan_rt_gfx::host::PathBuilder".to_string())
            }
            // native-ui.md P2: `std::ui`'s element handle, read by its box
            // reader the same way.
            _ if self.struct_read_by(id, "__ui_node_number") => {
                self.reaches_gfx = true;
                Ok("vilan_rt_gfx::host::ui::Node".to_string())
            }
            _ => {
                let what = format!("the host type `{name}`");
                self.host_gap(what, span).map(|_| "()".to_string())
            }
        }
    }

    fn nominal_enum(&mut self, id: Id, arguments: &[TypeId], span: Span) -> Result<String, Error> {
        let Some(declaration) = self.program.enums.get(&id) else {
            return Err(unsupported("an unresolved enum", span));
        };
        let name = declaration.name;
        let mut rendered = Vec::new();
        for argument in arguments {
            // A LENGTH argument keys the minted instance; it is no Rust type
            // (see `nominal_struct`).
            if matches!(self.resolve(*argument), Some(Type::Length(_))) {
                continue;
            }
            rendered.push(self.rust_type(*argument, span)?);
        }
        // F20: a BACKED enum IS its backing value at runtime — a number or a
        // string, on both backends (`backed-enums.md` §3.5). So the TYPE is that
        // scalar, a variant is its literal, and a pattern is the same literal;
        // there is no Rust `enum` to declare, which is also why exhaustiveness
        // lands on the catch-all arm `match_expr` already writes (the JS side's
        // `__enum_trap`).
        if let Some(backing) = declaration.backing {
            return Ok(match backing {
                Backing::Int => "i32".to_string(),
                Backing::Str => "vilan_rt::Str".to_string(),
            });
        }
        match name {
            "bool" => Ok("bool".to_string()),
            "Option" => {
                // F21: a VIEW inside the payload. Rust's own `Option` takes a
                // reference payload without a declaration of its own, and the
                // lifetime a signature needs is elided from the single input
                // loan the projection came through — which is why this reaches
                // `Option` and not the minted enums, whose payload would need a
                // lifetime parameter written on the declaration.
                let view = match self.expects_payload_view.take() {
                    Some(true) => "&mut ",
                    Some(false) => "&",
                    None => "",
                };
                Ok(format!(
                    "Option<{view}{}>",
                    rendered
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "()".to_string())
                ))
            }
            // B720: an ERASED `Result` (see [`Self::is_grounded`]) that no
            // position or argument closed is refused by name rather than
            // written as the `Result<>` rustc refuses (E0107).
            "Result" if rendered.len() != 2 => Err(unsupported(
                "a `Result` whose type arguments the analysis left open",
                span,
            )),
            "Result" => Ok(format!("Result<{}>", rendered.join(", "))),
            _ => Ok(self.ensure_enum(id, arguments, span)?.name),
        }
    }

    /// The substitution a nominal declaration's own body is written under: its
    /// generic parameters bound to the arguments this instantiation supplies.
    ///
    /// The arguments are resolved through the substitution in force FIRST, so a
    /// `Pair<T>` reached from inside a `T = i32` instance instantiates
    /// `Pair<i32>` rather than re-binding `T` to itself — and resolved WHOLE
    /// ([`Self::deeply_resolved`]), not only at the head: inside `impl
    /// Maybe<type T>`'s `nest(self): Maybe<Maybe<T>>` the return's argument is
    /// `Maybe<T>`, and an entry `T -> Maybe<T>` re-bound `T` to a type that
    /// names it, so rendering the payload recursed until the guard gave up and
    /// the instance was refused as "an unbound generic type parameter" (F86).
    fn nominal_entries(
        &mut self,
        parameters: &[TypeId],
        arguments: &[TypeId],
    ) -> Vec<(TypeId, TypeId)> {
        parameters
            .iter()
            .zip(arguments.iter())
            .map(|(parameter, argument)| (*parameter, self.deeply_resolved(*argument)))
            .collect()
    }

    /// A type under the substitution in force at EVERY level: the head through
    /// [`Self::concrete`], then each argument, element, parameter and return
    /// the same way, rebuilt in the minted-type overlay where anything moved.
    fn deeply_resolved(&mut self, type_id: TypeId) -> TypeId {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return type_id;
        };
        let head = self.concrete(type_id);
        let Some(entry) = self.type_entry(&head).cloned() else {
            return head;
        };
        let rebuilt = match entry {
            Type::Struct(id, ref arguments) => {
                Type::Struct(id, self.deeply_resolved_all(arguments))
            }
            Type::Enum(id, ref arguments) => Type::Enum(id, self.deeply_resolved_all(arguments)),
            Type::Trait(id, ref arguments) => Type::Trait(id, self.deeply_resolved_all(arguments)),
            Type::Dyn(id, ref arguments) => Type::Dyn(id, self.deeply_resolved_all(arguments)),
            Type::Tuple(ref elements, _) => {
                Type::Tuple(self.deeply_resolved_all(elements), TupleLabels::NONE)
            }
            Type::Array(element, length) => {
                Type::Array(self.deeply_resolved(element), self.deeply_resolved(length))
            }
            Type::Closure(ref parameters, returns, ref contexts, ref modes) => Type::Closure(
                self.deeply_resolved_all(parameters),
                self.deeply_resolved(returns),
                contexts.clone(),
                modes.clone(),
            ),
            _ => return head,
        };
        if rebuilt == entry {
            return head;
        }
        self.mint(rebuilt)
    }

    fn deeply_resolved_all(&mut self, type_ids: &[TypeId]) -> Vec<TypeId> {
        type_ids
            .iter()
            .map(|type_id| self.deeply_resolved(*type_id))
            .collect()
    }

    /// Emits (or reuses) the Rust `struct` for one instantiation of `id`.
    ///
    /// `Pair<i32>` and `Pair<str>` are TWO Rust structs, so the memo is keyed by
    /// the concrete arguments and each instantiation carries its own name and
    /// its own `impl Js`. A non-generic declaration keys on an empty argument
    /// list and keeps its plain `{Name}_{id}`, which is what leaves every
    /// program S1a already emitted byte-identical.
    fn ensure_struct(
        &mut self,
        id: Id,
        arguments: &[TypeId],
        span: Span,
    ) -> Result<Reserved, Error> {
        let declaration = self.program.structs.get(&id).cloned().unwrap();
        self.refuse_an_any_argument(arguments, span)?;
        // The refusal comes BEFORE the once-only mark, or a first call that
        // swallowed the error would let a second one through on the mark alone
        // and emit a reference to a type nothing declared.
        // F56: a Drop-less resource (A142's pipe nodes) is move-only and
        // nothing more — the analyzer's move checker enforces that on both
        // backends — so it is an ordinary struct. F97: one WITH a `Drop` impl
        // is a Rust `Drop` impl calling it (below); F116: a generic one calls
        // the `drop` instance its own arguments bind.
        let entries =
            self.nominal_entries(&declaration.generic_parameter_constraint_ids, arguments);
        let key: Vec<String> = entries
            .iter()
            .map(|(_, type_id)| self.type_key(*type_id))
            .collect();
        if let Some(reserved) = self.type_instances.get(&(id, key.clone())) {
            return Ok(Reserved {
                name: reserved.name.clone(),
                slot: reserved.slot,
            });
        }
        let type_name = self.mint_type_name(declaration.name, id, &key);
        let slot = self.next_type_slot;
        self.next_type_slot += 1;
        self.type_instances.insert(
            (id, key),
            Reserved {
                name: type_name.clone(),
                slot,
            },
        );

        let saved = self.enter_substitution(entries.clone());
        let rendered_types: Result<Vec<String>, Error> = declaration
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                // A field declared `async |T| U` (J2's `async_fields`).
                self.expects_async = self.program.async_fields.contains(&(id, index));
                let rendered = self.rust_type(field.type_id, span);
                self.expects_async = false;
                rendered
            })
            .collect();
        // F97: a value's resource fields drop in REVERSE declaration order
        // (destruction.md §5/§7), after its `Drop` body; Rust drops fields in
        // the order the struct declares them, so a struct with two or more
        // fields whose teardown is visible declares its fields reversed.
        // Construction and access are by name, and the printed and JSON
        // renderings below keep the source order.
        let teardown_fields = declaration
            .fields
            .iter()
            .filter(|field| self.owes_a_teardown(field.type_id, &mut HashSet::new()))
            .count();
        let holds_a_resource = teardown_fields > 1;
        // B711 S1b (R11): std's `Key<S, F>` carries its ACCESS natively, beside
        // the `erased` path that is its identity on both backends — see
        // [`vilan_rt::KeyAccess`]. It is no declared field, so the renderings
        // below (`Js`, `Json`) and every field walk leave it out, and its
        // `PartialEq` answers `true`, so the derived one compares the paths.
        let key_access = if self.program.key_struct_id == Some(id) {
            Some(self.key_access_type(&entries, false, span))
        } else if self.program.maybe_key_struct_id == Some(id) {
            // S3a: a `MaybeKey`'s access answers `Option`.
            Some(self.key_access_type(&entries, true, span))
        } else {
            None
        };
        self.current_substitution = saved;
        let rendered_types = rendered_types?;
        let key_access = key_access.transpose()?;
        // Two questions, not one. `PartialEq` needs to know which FIELDS are
        // themselves closures (those compare by `ptr_eq`); `Js` and `Json` need
        // to know whether a closure is reachable at all, since a container of
        // them has no rendering either.
        // The question `PartialEq` asks is whether a closure is reachable in a
        // field AT ALL, not whether the field IS one: `Rc<dyn Fn>` implements no
        // `PartialEq` at any depth, so `Option<|| void>` — `std::http`'s
        // `Server.upgrade_handler` — defeats the derive exactly as a bare
        // closure field does. `Js` and `Json` ask the same question, for the
        // same reason.
        let reaches_a_closure = rendered_types
            .iter()
            .any(|rendered| mentions_a_closure(rendered));
        for rendered in &rendered_types {
            Self::check_reference_equality(rendered, declaration.name, span)?;
        }

        let mut out = String::new();
        // A CLOSURE field is why `PartialEq` cannot simply be derived:
        // `Rc<dyn Fn>` does not implement it. The answer is not to drop
        // equality — a struct holding a callback is compared in real reactive
        // code — but to write the impl JavaScript's `===` already gives, which
        // for a function value is REFERENCE equality and for an `Rc` is
        // `ptr_eq`.
        if reaches_a_closure {
            let _ = writeln!(out, "#[derive(Clone)]");
        } else {
            let _ = writeln!(out, "#[derive(Clone, PartialEq)]");
        }
        let _ = writeln!(out, "struct {type_name} {{");
        let mut declared: Vec<(&str, &String)> = declaration
            .fields
            .iter()
            .zip(rendered_types.iter())
            .map(|(field, rendered)| (field.name, rendered))
            .collect();
        if holds_a_resource {
            declared.reverse();
        }
        for (name, rendered) in declared {
            let _ = writeln!(out, "    {}: {rendered},", sanitize(name));
        }
        if let Some(access) = &key_access {
            let _ = writeln!(out, "    {KEY_ACCESS}: {access},");
        }
        let _ = writeln!(out, "}}");
        // F97: the `Drop` impl's body runs first, then the fields drop.
        out.push_str(&self.drop_impl(id, &type_name, &entries)?);
        if reaches_a_closure {
            let comparisons: Vec<String> = declaration
                .fields
                .iter()
                .zip(rendered_types.iter())
                .map(|(field, rendered)| {
                    let name = sanitize(field.name);
                    Self::compare_fields(
                        rendered,
                        &format!("self.{name}"),
                        &format!("other.{name}"),
                    )
                })
                .collect();
            let body = if comparisons.is_empty() {
                "true".to_string()
            } else {
                comparisons.join(" && ")
            };
            let _ = writeln!(out, "impl PartialEq for {type_name} {{");
            let _ = writeln!(out, "    fn eq(&self, other: &Self) -> bool {{");
            let _ = writeln!(out, "        {body}");
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "}}");
        }
        // `print(value)` is `console.log`, and on the JS backend a struct value
        // IS its flat field array — so a struct prints as `[ a, b ]`. The
        // rendering is emitted beside the declaration rather than derived,
        // because `vilan_rt` cannot name a type the emitter just invented.
        let _ = writeln!(out, "impl vilan_rt::Js for {type_name} {{");
        let _ = writeln!(out, "    fn js(&self) -> String {{");
        if reaches_a_closure {
            // Node prints a function value as `[Function (anonymous)]` or
            // `[Function: <name>]` depending on how it was WRITTEN, and the
            // emitted name of a gensym'd JS function is not a thing this
            // backend can reproduce. So printing such a value is refused — at
            // run time, loudly, by name, rather than by guessing a string the
            // differential would then disagree about. No corpus program does
            // it; a program that starts to gets this message.
            let _ = writeln!(
                out,
                "        vilan_rt::panic_with(\"the rust backend cannot print a value holding \\
                 a function\")"
            );
        } else {
            let parts: Vec<String> = declaration
                .fields
                .iter()
                .map(|field| format!("&self.{} as &dyn vilan_rt::Js", sanitize(field.name)))
                .collect();
            let _ = writeln!(out, "        vilan_rt::js_items(&[{}])", parts.join(", "));
        }
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}");
        // F20: `JSON.stringify` is a SECOND rendering, not `Js` with different
        // spacing, and the canonical hash of an aggregate IS its
        // `JSON.stringify` text — so `[derive(Hashable)]` on a struct needs it.
        // It is written beside `impl Js` for the same reason `impl Js` is
        // written here at all: `vilan_rt` cannot name a type the emitter just
        // invented.
        let field_json: Vec<String> = declaration
            .fields
            .iter()
            .map(|field| format!("self.{}.json()", sanitize(field.name)))
            .collect();
        out.push_str(&Self::json_impl(
            &type_name,
            reaches_a_closure,
            &format!("vilan_rt::json_array(&[{}])", field_json.join(", ")),
        ));
        self.types.insert(slot, out);
        Ok(Reserved {
            name: type_name,
            slot,
        })
    }

    /// Whether `type_id` (resolved) is a struct or an enum with a `Drop` impl.
    fn has_a_drop_impl(&self, type_id: Option<TypeId>) -> bool {
        type_id
            .and_then(|type_id| self.resolve(self.concrete(type_id)))
            .is_some_and(|resolved| {
                matches!(resolved, Type::Struct(id, _) | Type::Enum(id, _)
                    if self.drop_nominals.contains_key(id))
            })
    }

    /// F97/F116: the Rust `Drop` impl of one instantiation of a nominal with
    /// a `Drop` impl — empty for one without. The body calls the `drop`
    /// instance the instantiation binds: the impl's subject (`Guard<T>`, in
    /// the impl's own binders) is matched against the declaration's
    /// arguments (`entries`, the declaration's parameters bound for this
    /// instance), so `impl Guard<type T> with Drop` reaches `drop` at `T =
    /// str` for a `Guard<str>`.
    fn drop_impl(
        &mut self,
        id: Id,
        type_name: &str,
        entries: &[(TypeId, TypeId)],
    ) -> Result<String, Error> {
        let Some(drop_impl) = self.drop_nominals.get(&id).copied() else {
            return Ok(String::new());
        };
        let mut substitution = HashMap::default();
        if let Some(Type::Struct(_, pattern) | Type::Enum(_, pattern)) =
            self.program.type_id_to_type_map.get(&drop_impl.subject)
        {
            for (pattern_argument, (_, concrete)) in pattern.iter().zip(entries) {
                impl_select::bind_subject(
                    self.program,
                    *pattern_argument,
                    self.concrete(*concrete),
                    &mut substitution,
                );
            }
        }
        let drop_name = self
            .ensure_function(drop_impl.function, &substitution)?
            .name;
        let mut out = String::new();
        let _ = writeln!(out, "impl Drop for {type_name} {{");
        let _ = writeln!(out, "    fn drop(&mut self) {{");
        let _ = writeln!(out, "        {drop_name}(self);");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}");
        Ok(out)
    }

    fn ensure_enum(&mut self, id: Id, arguments: &[TypeId], span: Span) -> Result<Reserved, Error> {
        let declaration = self.program.enums.get(&id).cloned().unwrap();
        self.refuse_an_any_argument(arguments, span)?;
        // F56: as `ensure_struct` — only a `Drop` impl owes a teardown. F116:
        // an enum's `Drop` impl is a Rust one calling the body, which runs
        // before the payloads drop (the variant's ORDER is the aggregate
        // rule's, see [`Self::refuse_an_unordered_drop`]).
        let entries =
            self.nominal_entries(&declaration.generic_parameter_constraint_ids, arguments);
        let key: Vec<String> = entries
            .iter()
            .map(|(_, type_id)| self.type_key(*type_id))
            .collect();
        if let Some(reserved) = self.type_instances.get(&(id, key.clone())) {
            return Ok(Reserved {
                name: reserved.name.clone(),
                slot: reserved.slot,
            });
        }
        let type_name = self.mint_type_name(declaration.name, id, &key);
        let slot = self.next_type_slot;
        self.next_type_slot += 1;
        self.type_instances.insert(
            (id, key),
            Reserved {
                name: type_name.clone(),
                slot,
            },
        );

        let saved = self.enter_substitution(entries.clone());
        let mut rendered: Result<Vec<String>, Error> = Ok(Vec::new());
        // The payload types per variant, kept beside the rendered declaration
        // because `PartialEq`, `Js` and `Json` all have to ask the same question
        // of them that a struct asks of its fields: is a closure reachable?
        let mut payload_types: Vec<Vec<String>> = Vec::new();
        for variant in &declaration.variants {
            let mut payload = Vec::new();
            for data_type_id in &variant.data_type_ids {
                match self.rust_type(*data_type_id, span) {
                    Ok(one) => payload.push(one),
                    Err(error) => {
                        rendered = Err(error);
                        break;
                    }
                }
            }
            match &mut rendered {
                Ok(variants) if payload.is_empty() => {
                    variants.push(format!("    {},", sanitize(variant.name)));
                    payload_types.push(payload);
                }
                Ok(variants) => {
                    variants.push(format!(
                        "    {}({}),",
                        sanitize(variant.name),
                        payload.join(", ")
                    ));
                    payload_types.push(payload);
                }
                Err(_) => break,
            }
        }
        self.current_substitution = saved;
        let variants = rendered?;
        // A closure in a PAYLOAD is the struct's closure-holding field, one
        // level along: `std::http`'s `ResponseBody::Stream(|| Bytes)` defeats
        // the derive and has no rendering, and `ensure_struct` has guarded both
        // since S1a while this one guarded neither.
        let reaches_a_closure = payload_types
            .iter()
            .flatten()
            .any(|rendered| mentions_a_closure(rendered));
        for rendered in payload_types.iter().flatten() {
            Self::check_reference_equality(rendered, declaration.name, span)?;
        }

        let mut out = String::new();
        if reaches_a_closure {
            let _ = writeln!(out, "#[derive(Clone)]");
        } else {
            let _ = writeln!(out, "#[derive(Clone, PartialEq)]");
        }
        let _ = writeln!(out, "enum {type_name} {{");
        for variant in variants {
            let _ = writeln!(out, "{variant}");
        }
        let _ = writeln!(out, "}}");
        out.push_str(&self.drop_impl(id, &type_name, &entries)?);
        if reaches_a_closure {
            let mut legs = String::new();
            for (index, variant) in declaration.variants.iter().enumerate() {
                let name = sanitize(variant.name);
                let slots = payload_types.get(index).map(Vec::len).unwrap_or(0);
                if slots == 0 {
                    let _ = writeln!(
                        legs,
                        "            ({type_name}::{name}, {type_name}::{name}) => true,"
                    );
                    continue;
                }
                let left: Vec<String> = (0..slots).map(|slot| format!("a{slot}")).collect();
                let right: Vec<String> = (0..slots).map(|slot| format!("b{slot}")).collect();
                // The legs bind each payload slot by REFERENCE (the match is
                // over `(self, other)`), so a slot is compared through its
                // `*`: `reference_eq(&a0, &b0)` asked for an impl over `&Option<
                // ..>`, and an enum with an `Option` or array of closures in
                // a payload did not build (F133).
                let comparisons: Vec<String> = (0..slots)
                    .map(|slot| {
                        Self::compare_fields(
                            &payload_types[index][slot],
                            &format!("(*{})", left[slot]),
                            &format!("(*{})", right[slot]),
                        )
                    })
                    .collect();
                let _ = writeln!(
                    legs,
                    "            ({type_name}::{name}({}), {type_name}::{name}({})) => {},",
                    left.join(", "),
                    right.join(", "),
                    comparisons.join(" && ")
                );
            }
            let _ = writeln!(out, "impl PartialEq for {type_name} {{");
            let _ = writeln!(out, "    fn eq(&self, other: &Self) -> bool {{");
            let _ = writeln!(out, "        match (self, other) {{");
            out.push_str(&legs);
            let _ = writeln!(out, "            _ => false,");
            let _ = writeln!(out, "        }}");
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "}}");
        }
        let _ = writeln!(out, "impl vilan_rt::Js for {type_name} {{");
        let _ = writeln!(out, "    fn js(&self) -> String {{");
        if reaches_a_closure {
            // A struct holding a callback refuses to PRINT for the reason
            // written at `ensure_struct`: node prints a function value off a
            // name this backend cannot reproduce. An enum payload is the same
            // value in a different place.
            let _ = writeln!(
                out,
                "        vilan_rt::panic_with(\"the rust backend cannot print a value holding \\
                 a function\")"
            );
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "}}");
            out.push_str(&Self::json_impl(&type_name, true, ""));
            self.types.insert(slot, out);
            return Ok(Reserved {
                name: type_name,
                slot,
            });
        }
        let _ = writeln!(out, "        match self {{");
        for (index, variant) in declaration.variants.iter().enumerate() {
            let name = sanitize(variant.name);
            if variant.data_type_ids.is_empty() {
                let _ = writeln!(
                    out,
                    "            {type_name}::{name} => vilan_rt::js_items(&[&{index}i32]),"
                );
            } else {
                let binders: Vec<String> = (0..variant.data_type_ids.len())
                    .map(|slot| format!("p{slot}"))
                    .collect();
                let mut parts = vec![format!("&{index}i32 as &dyn vilan_rt::Js")];
                parts.extend(
                    binders
                        .iter()
                        .map(|binder| format!("{binder} as &dyn vilan_rt::Js")),
                );
                let _ = writeln!(
                    out,
                    "            {type_name}::{name}({}) => vilan_rt::js_items(&[{}]),",
                    binders.join(", "),
                    parts.join(", ")
                );
            }
        }
        let _ = writeln!(out, "        }}");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}");
        // F20, the enum half: an enum's JS value is `[index, ...data]`, so its
        // `JSON.stringify` text is that array's — `[0,7]` for `Leaf(7)`.
        let mut body = String::from("match self {\n");
        for (index, variant) in declaration.variants.iter().enumerate() {
            let name = sanitize(variant.name);
            let binders: Vec<String> = (0..variant.data_type_ids.len())
                .map(|slot| format!("p{slot}"))
                .collect();
            let mut parts = vec![format!("\"{index}\".to_string()")];
            parts.extend(binders.iter().map(|binder| format!("{binder}.json()")));
            let pattern = if binders.is_empty() {
                format!("{type_name}::{name}")
            } else {
                format!("{type_name}::{name}({})", binders.join(", "))
            };
            let _ = writeln!(
                &mut body,
                "            {pattern} => vilan_rt::json_array(&[{}]),",
                parts.join(", ")
            );
        }
        body.push_str("        }");
        out.push_str(&Self::json_impl(&type_name, false, &body));
        self.types.insert(slot, out);
        Ok(Reserved {
            name: type_name,
            slot,
        })
    }

    /// How one field or payload slot of a closure-reaching aggregate compares.
    ///
    /// A field that IS a closure is `Rc::ptr_eq` — JavaScript's `===` on a
    /// function value. A field that merely CONTAINS one goes through
    /// `vilan_rt::reference_eq`, which is the same answer through an `Option` or
    /// a `Vec`. Everything else is ordinary equality, because a struct holding
    /// one callback still compares its other fields by value.
    fn compare_fields(rendered: &str, left: &str, right: &str) -> String {
        if is_closure_type(rendered) {
            return format!("std::rc::Rc::ptr_eq(&{left}, &{right})");
        }
        if mentions_a_closure(rendered) && !compares_by_cell_identity(rendered) {
            return format!("vilan_rt::reference_eq(&{left}, &{right})");
        }
        format!("{left} == {right}")
    }

    /// Refuses a closure-reaching field whose shape `vilan_rt::ReferenceEq` has
    /// no impl for, BY NAME, rather than emitting Rust that rustc will refuse.
    ///
    /// The trait covers an `Rc` at any depth under an `Option`, a `Vec`, a
    /// fixed array (F133) and a map's values (F136), which is every shape std
    /// writes. A tuple of three holding one is not among them and says so
    /// here.
    fn check_reference_equality(rendered: &str, owner: &str, span: Span) -> Result<(), Error> {
        if !mentions_a_closure(rendered)
            || compares_by_cell_identity(rendered)
            || Self::reference_equality_reaches(rendered)
        {
            return Ok(());
        }
        Err(unsupported(
            &format!(
                "a closure held inside `{rendered}` (in `{owner}`), which has no reference \
                 equality — `Option`, `List`, a fixed array, a map and a key-closure pair of \
                 one do"
            ),
            span,
        ))
    }

    fn reference_equality_reaches(rendered: &str) -> bool {
        // A counted closure compares by pointer, and so does a CELL, whatever
        // it holds (`vilan_rt::ReferenceEq` for `Shared`/`Weak`).
        if rendered.starts_with("std::rc::Rc<") || compares_by_cell_identity(rendered) {
            return true;
        }
        for wrapper in ["Option<", "Vec<"] {
            if let Some(inner) = rendered.strip_prefix(wrapper)
                && let Some(inner) = inner.strip_suffix('>')
            {
                return Self::reference_equality_reaches(inner);
            }
        }
        // F133: a fixed array — `[T; N]` inline, `vilan_rt::HeapArray<T, N>`
        // past the threshold (F122) — compares element by element. The
        // length is the last separator's right side, whatever `T` holds.
        let array_element = rendered
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .and_then(|inner| inner.rsplit_once("; "))
            .or_else(|| {
                rendered
                    .strip_prefix("vilan_rt::HeapArray<")
                    .and_then(|inner| inner.strip_suffix('>'))
                    .and_then(|inner| inner.rsplit_once(", "))
            });
        if array_element.is_some_and(|(element, _)| Self::reference_equality_reaches(element)) {
            return true;
        }
        // F136: a map of closures (`vilan_rt::Map<K, V>`, std's `NativeMap`)
        // compares its values by reference, and a value that is the map's
        // `(key, value)` entry compares its key by value — a key holds no
        // closure (it is hashable).
        if let Some((key, value)) = rendered
            .strip_prefix("vilan_rt::Map<")
            .or_else(|| rendered.strip_prefix("vilan_rt::NativeMap<"))
            .and_then(|inner| inner.strip_suffix('>'))
            .and_then(split_at_the_top_level_comma)
        {
            return !mentions_a_closure(key) && Self::reference_equality_reaches(value);
        }
        rendered
            .strip_prefix('(')
            .and_then(|inner| inner.strip_suffix(')'))
            .and_then(split_at_the_top_level_comma)
            .is_some_and(|(key, value)| {
                !mentions_a_closure(key) && Self::reference_equality_reaches(value)
            })
    }

    /// One emitted aggregate's `impl vilan_rt::Json`.
    ///
    /// `holds_a_closure` is the same refusal `impl Js` takes for the same
    /// reason: `JSON.stringify` of a function is `undefined` in a field position
    /// and OMITS the key, which is not a shape this backend reproduces by
    /// guessing. A program that hashes a value holding a callback says so at run
    /// time rather than keying on a string the differential would then disagree
    /// about. No corpus program does it.
    fn json_impl(type_name: &str, holds_a_closure: bool, body: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "impl vilan_rt::Json for {type_name} {{");
        let _ = writeln!(out, "    fn json(&self) -> String {{");
        if holds_a_closure {
            let _ = writeln!(
                out,
                "        vilan_rt::panic_with(\"the rust backend cannot hash or serialize a \\
                 value holding a function\")"
            );
        } else {
            let _ = writeln!(out, "        {body}");
        }
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}");
        out
    }

    /// The Rust name for one instantiation of a nominal declaration.
    ///
    /// A non-generic one is `{Name}_{id}` — unchanged from S1a, so every
    /// program the previous slice emitted still emits the same bytes. An
    /// instantiation appends a per-emitter sequence number rather than the
    /// structural key, because the key is long, contains `<`/`,` and would make
    /// rustc's own messages unreadable.
    fn mint_type_name(&self, name: &str, id: Id, key: &[String]) -> String {
        if key.is_empty() {
            return format!("{}_{}", sanitize(name), id.0);
        }
        let mut sequence = 0;
        for (existing, _) in self.type_instances.keys() {
            if *existing == id {
                sequence += 1;
            }
        }
        format!("{}_{}_{}", sanitize(name), id.0, sequence)
    }

    fn type_of(&self, expr_id: Id) -> Option<TypeId> {
        if let Some(type_id) = self.program.expr_type_ids.get(&expr_id) {
            return Some(*type_id);
        }
        match self.program.entity_map.get(&expr_id)? {
            Expr::Local(binding) | Expr::Variable(binding) => self
                .program
                .variables
                .get(binding)
                .map(|variable| variable.type_id)
                .or_else(|| {
                    self.program
                        .parameters
                        .get(binding)
                        .map(|parameter| parameter.type_id)
                })
                // F92: a `?` lift's BINDER is an entity of its own, typed by
                // the analyzer as the subject's payload, and no `let` — so
                // `find("hit")?.title` read its subject's type as nothing.
                .or_else(|| self.program.expr_type_ids.get(binding).copied()),
            Expr::Parameter(binding) => self
                .program
                .parameters
                .get(binding)
                .map(|parameter| parameter.type_id),
            // N170: `inferred_return_types` is keyed by FUNCTION, so a call's
            // id never hit it; the callee's inferred return is read where it
            // lives, by [`Self::declared_return_type`]'s signature walk.
            Expr::Call(call_id) => self
                .shared_view_type(*call_id)
                .or_else(|| self.declared_return_type(*call_id)),
            Expr::Await(awaited) => self.awaited_type(*awaited),
            _ => None,
        }
    }

    /// The element type a `Shared` cell's view answers — `read()` or
    /// `write()`, the cell's own argument. The intrinsic call records no type
    /// of its own, so a field read off it (`(followed.read().pull)()`, A142's
    /// `Switch` node calling its current inner instance) had no struct to name
    /// the field from — and `cell.write().n`, read or written, was refused by
    /// name (F62).
    ///
    /// A field READ through either view is a scoped borrow
    /// ([`Self::shared_view_field_read`]); a field of `write()` used as a
    /// PLACE is a place behind the cell's `borrow_mut`, and every site that
    /// takes one hoists what it reads first ([`Self::place_lives_in_a_cell`]).
    fn shared_view_type(&self, call_id: Id) -> Option<TypeId> {
        let (cell, _) = self.shared_view_of_call(call_id)?;
        let cell = self.type_of(cell)?;
        match self.resolve(cell)? {
            Type::Struct(id, arguments)
                if self.program.structs.get(id).is_some_and(|declaration| {
                    declaration.external && declaration.name == "Shared"
                }) =>
            {
                arguments.first().copied()
            }
            _ => None,
        }
    }

    /// The Rust path of one positional tuple access — `.1.0` for `nested.1.0`
    /// (F70).
    ///
    /// The analyzer FOLDS a chained access onto its root and records the JS
    /// layout's answer: tuples are stored FLAT there (a tuple element splices
    /// its slots in), so `nested.1.0` over `(i32, (i32, str))` is
    /// `TupleIndex(nested, 1, 1)` — slot 1 of three. Rust tuples nest, and
    /// rendering the flat offset wrote `nested.1`, a different element
    /// (rustc refused the assignment; a read of a same-typed neighbour would
    /// have been a wrong answer). The analyzer also records the access in
    /// layout-free terms — the root's tuple type and the chain of element
    /// indices (`tuple_index_paths`, B310's record) — and that chain IS the
    /// Rust path, in every instance. An access with no record is walked back
    /// from its subject's tuple type under the instance: the element whose
    /// flat span starts at `offset` and is `width` wide, descending into a
    /// nested tuple that contains it. `None` when the type does not say.
    fn tuple_slot_path(&self, id: Id, offset: usize, width: usize) -> Option<String> {
        if let Some((_, path)) = self.program.tuple_index_paths.get(&id) {
            return Some(path.iter().map(|index| format!(".{index}")).collect());
        }
        let Some(Expr::TupleIndex(subject, _, _)) = self.program.entity_map.get(&id) else {
            return None;
        };
        let mut type_id = self.type_of(*subject)?;
        let mut remaining = offset;
        let mut path = String::new();
        loop {
            let Some(Type::Tuple(elements, _)) = self.resolve(type_id) else {
                return None;
            };
            let elements = elements.clone();
            let mut start = 0;
            let (index, element) = elements.iter().enumerate().find_map(|(index, element)| {
                let span = self.flat_width(*element);
                let found = remaining < start + span;
                let at = start;
                start += span;
                found.then_some((index, (*element, at)))
            })?;
            let (element, at) = element;
            let _ = write!(path, ".{index}");
            remaining -= at;
            if remaining == 0 && self.flat_width(element) == width {
                return Some(path);
            }
            type_id = element;
        }
    }

    /// The number of flat slots a value of `type_id` occupies in the JS
    /// layout, under the substitution in force: a tuple is the sum of its
    /// elements', anything else one (the transformer's `flat_width`).
    fn flat_width(&self, type_id: TypeId) -> usize {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return 1;
        };
        match self.resolve(type_id) {
            Some(Type::Tuple(elements, _)) => elements
                .clone()
                .iter()
                .map(|element| self.flat_width(*element))
                .sum(),
            _ => 1,
        }
    }

    /// Whether `id` is a spine of fields, tuple slots and subscripts read
    /// through a `Shared` view or over a boxed binding (F103) — what
    /// [`Self::shared_view_field_read`] renders, a copy out of the cell.
    fn reads_through_a_shared_view(&self, id: Id) -> bool {
        self.cell_spine(id)
            .is_some_and(|(_, steps)| !steps.is_empty())
    }

    /// The BOXED binding `id` names, when it is a bare read of one (R3's
    /// capture cell) — the root a field spine reads through by a scoped
    /// borrow rather than a whole-value copy (F103).
    fn boxed_root(&self, id: Id) -> Option<Id> {
        match self.program.entity_map.get(&id)? {
            Expr::Local(binding) | Expr::Parameter(binding) if self.boxed.contains(binding) => {
                Some(*binding)
            }
            _ => None,
        }
    }

    /// The CELL a `Shared` view call reaches — `cell.read()`'s or
    /// `cell.write()`'s receiver — and whether the view is the WRITE one.
    fn shared_view_of_call(&self, call_id: Id) -> Option<(Id, bool)> {
        let call = self.program.function_calls.get(&call_id)?;
        let Some(Expr::Local(subject)) = self.program.entity_map.get(&call.subject_id) else {
            return None;
        };
        let writes = match self.program.intrinsics.get(subject)? {
            Intrinsic::SharedValue => false,
            Intrinsic::SharedWrite => true,
            _ => return None,
        };
        Some((*call.argument_ids.first()?, writes))
    }

    /// [`Self::shared_view_of_call`] for an expression.
    fn shared_view_of(&self, id: Id) -> Option<(Id, bool)> {
        match self.program.entity_map.get(&id)? {
            Expr::Call(call_id) => self.shared_view_of_call(*call_id),
            _ => None,
        }
    }

    /// A field, tuple slot or subscript READ through a `Shared` view, as a
    /// scoped borrow (F62): `cell.write().inner.depth` is `(cell).read_with(
    /// |view| view.inner.depth)`, copied out of the borrow when it is not
    /// `Copy`. `None` when `id` is not such a spine over a view call.
    ///
    /// F90: a SUBSCRIPT is a link of the same spine. `cell.write()[i]` read as
    /// a value had rendered `(cell).borrow_mut()[i]` — the place's borrow, held
    /// as a temporary to the end of the statement — so the re-read half of
    /// `counts.write()[0] += 1` was still borrowing when the write took its
    /// own, and any other touch of the cell in the statement died with
    /// `REENTRANT_READ`; `cell.read()[i]` copied the whole list (`get()`) to
    /// read one element. Each subscript is settled in a `let` ahead of the
    /// borrow, root first, which is the order the source evaluates them in and
    /// keeps the borrow to the element read alone.
    ///
    /// The whole spine is one borrow, so a nested field copies only itself —
    /// not the struct above it. Both views read this way: on the JS backend
    /// `read()` and `write()` are the same property access, and natively the
    /// `read()` spelling had copied the whole value (`get()`) to read one
    /// field, while the `write()` one had none. The borrow ends with the read,
    /// so a write of the same cell later in the statement —
    /// `a.write().n = a.write().n + 1` — finds no live borrow to collide with.
    ///
    /// F103: a spine over a BOXED binding (R3's capture cell) is read the same
    /// way — `log.lines` had been `log.get().lines`, a copy of the whole value,
    /// every list in it, to read one field.
    fn shared_view_field_read(&mut self, id: Id, depth: usize) -> Result<Option<String>, Error> {
        let Some((root, steps)) = self.cell_spine(id) else {
            return Ok(None);
        };
        if steps.is_empty() {
            return Ok(None);
        }
        let mut subscripts = String::new();
        let mut settled = 0;
        let path = self.spine_path(
            "view".to_string(),
            &steps,
            id,
            (depth, "__index"),
            &mut subscripts,
            &mut settled,
        )?;
        let cell_text = match root {
            CellRoot::View(cell) => {
                self.expecting_nothing(|emitter| emitter.expression(cell, depth))?
            }
            CellRoot::Boxed(binding) => self.binding_name(binding),
        };
        let copied = if self.is_natively_copy(id) {
            ""
        } else {
            ".clone()"
        };
        let read = format!("({cell_text}).read_with(|view| {path}{copied})");
        if subscripts.is_empty() {
            return Ok(Some(read));
        }
        Ok(Some(format!("{{ {subscripts}{read} }}")))
    }

    /// A spine of fields, tuple slots and subscripts over a CELL — a `Shared`
    /// view call (`cell.read().a[i]`, F62/F90) or a boxed binding (`log.a[i]`,
    /// F103) — as its root and its steps, outermost last. A bare boxed
    /// binding is a spine with no steps; a bare view call is none.
    fn cell_spine(&self, id: Id) -> Option<(CellRoot, Vec<Step>)> {
        let mut steps = Vec::new();
        let mut current = id;
        loop {
            match *self.program.entity_map.get(&current)? {
                Expr::Field(subject, _, index) => {
                    steps.push(Step::Field(subject, index));
                    current = subject;
                }
                Expr::TupleIndex(subject, offset, width) => {
                    steps.push(Step::Slot(self.tuple_slot_path(current, offset, width)?));
                    current = subject;
                }
                Expr::Index(subject, index) if self.program.key_subscripts.contains(&current) => {
                    match self.key_literal_steps(index) {
                        Some(key_steps) => {
                            steps.push(Step::Slot(
                                self.key_field_chain(&key_steps, self.span_of(current))
                                    .ok()?,
                            ));
                        }
                        None => steps.push(Step::Key(index)),
                    }
                    current = subject;
                }
                Expr::Index(subject, index) => {
                    steps.push(Step::Index(current, index));
                    current = subject;
                }
                _ => {
                    if let Some(binding) = self.boxed_root(current) {
                        return Some((CellRoot::Boxed(binding), steps));
                    }
                    let (cell, _) = self.shared_view_of(current)?;
                    return (!steps.is_empty()).then_some((CellRoot::View(cell), steps));
                }
            }
        }
    }

    /// A spine's steps rendered over `root` (the view's name inside the
    /// borrow), each subscript's index settled in a `let` written to
    /// `subscripts`, root first — the order the source evaluates them in — so
    /// the borrow covers the element read alone.
    fn spine_path(
        &mut self,
        root: String,
        steps: &[Step],
        id: Id,
        (depth, prefix): (usize, &str),
        subscripts: &mut String,
        settled: &mut usize,
    ) -> Result<String, Error> {
        let mut path = root;
        for step in steps.iter().rev() {
            match *step {
                Step::Field(subject, index) => {
                    let field = self.field_name(subject, index, self.span_of(id))?;
                    let _ = write!(path, ".{field}");
                }
                Step::Slot(ref slot) => path.push_str(slot),
                Step::Index(node, index) => {
                    let index_text =
                        self.expecting_nothing(|emitter| emitter.expression(index, depth))?;
                    let name = format!("{prefix}{settled}");
                    *settled += 1;
                    let _ = write!(subscripts, "let {name} = {index_text}; ");
                    // The checked read (debugging.md S0), as the plain
                    // subscript arm writes it: an out-of-bounds index through
                    // a cell panics in vilan's words at its vilan site.
                    let location = self.subscript_location(node, depth)?;
                    path = format!("(*({path}).vilan_at(({name}) as usize, {location}))");
                }
                // B711 S1b: a held key's access, settled with the subscripts.
                Step::Key(index) => {
                    let access = self.held_key_access(index, depth, true)?;
                    let name = format!("{prefix}{settled}");
                    *settled += 1;
                    if let Some(element) = self.tuple_key_element(index) {
                        let _ = write!(subscripts, "let {name} = {access}; ");
                        path = format!("(*({path}).tuple_ref{element}({name}))");
                        continue;
                    }
                    let _ = write!(subscripts, "let {name} = &{access}; ");
                    path = format!("(*vilan_rt::key_ref({name}, &{path}))");
                }
            }
        }
        Ok(path)
    }

    /// A place over a BOXED binding taken as a VIEW for one call (F49): the
    /// cell's shared borrow, held by a `let` the call's block drops when the
    /// call returns, and the place read through it — `writer.result()` is `{
    /// let __view0 = (writer).borrow(); result_N(&(*__view0)) }` where it had
    /// been `result_N(&writer.get())`, a copy of the whole value (the JSON
    /// codec's writer, buffer included, once per frame).
    ///
    /// The subscripts are settled into `settled_lets` and the borrow into
    /// `borrows`, which the caller writes AFTER every by-value argument has
    /// been hoisted: the view is taken last, once nothing but the call itself
    /// is left to run. That is the evaluation order spec §6.9's native note
    /// states. `None` for a place that does not live in a boxed cell.
    ///
    /// `through_shared_views` admits a spine over a `Shared` VIEW call as well
    /// (F114: `cell.read().items.len()`), for a position that runs no user
    /// code under the view — a reading intrinsic. The cell's handle is
    /// settled with the subscripts, so the receiver is still evaluated before
    /// the arguments; only the borrow waits for the call. A user call cannot
    /// take one: a callee reaching the same cell through another handle (F39's
    /// runtime half) would meet the borrow.
    fn cell_view_place(
        &mut self,
        id: Id,
        depth: usize,
        settled_lets: &mut String,
        borrows: &mut String,
        views: &mut usize,
        through_shared_views: bool,
    ) -> Result<Option<String>, Error> {
        let place = match self.program.entity_map.get(&id) {
            Some(&Expr::Reference(operand, false)) => operand,
            _ => id,
        };
        let (cell_text, steps) = match self.cell_spine(place) {
            Some((CellRoot::Boxed(binding), steps)) => (self.binding_name(binding), steps),
            Some((CellRoot::View(cell), steps)) if through_shared_views => {
                let handle = self.expecting_nothing(|emitter| emitter.expression(cell, depth))?;
                let name = format!("__cell{views}");
                let _ = write!(settled_lets, "let {name} = &({handle}); ");
                (name, steps)
            }
            _ => return Ok(None),
        };
        let view = format!("__view{views}");
        *views += 1;
        let path = self.spine_path(
            format!("(*{view})"),
            &steps,
            place,
            (depth, &format!("{view}_index")),
            settled_lets,
            &mut 0,
        )?;
        let _ = write!(borrows, "let {view} = ({cell_text}).borrow(); ");
        Ok(Some(path))
    }

    /// F101: a tuple comprehension `(value in values => body)` — zipped over
    /// several sources alike — UNROLLED, one body per slot. A tuple is
    /// heterogeneous, so each slot's body is emitted under the binder bound
    /// to that slot's own type (`value: i32` in one, `value: str` in the
    /// next), which is the instance a monomorphising backend owes; the JS
    /// backend's `source.map(..)` is the same walk over one array. Each
    /// source is evaluated once, in order, before any body runs, and each
    /// binder is a copy of its slot (rule 1).
    fn tuple_comprehension(
        &mut self,
        bindings: &[(Id, Id)],
        body: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let mut prelude = String::new();
        let mut families = Vec::new();
        for (index, (_, source)) in bindings.iter().enumerate() {
            let value = self.consumed_value_of(*source, depth)?;
            let _ = write!(prelude, "let __source{index} = {value}; ");
            let elements = self
                .settled_value_type(*source)
                .and_then(|type_id| self.tuple_family(type_id))
                .or_else(|| self.tuple_reader_family(*source))
                .ok_or_else(|| {
                    unsupported(
                        "a tuple comprehension over a source of unresolved arity",
                        span,
                    )
                })?;
            families.push(elements);
        }
        let arity = families.first().map_or(0, Vec::len);
        if families.iter().any(|family| family.len() != arity) {
            return Err(unsupported(
                "a zipped tuple comprehension over sources of different arities",
                span,
            ));
        }
        // One column per slot: each source's element there, with the binder
        // bindings that type it.
        let columns: Vec<Vec<(TypeId, Vec<(TypeId, TypeId)>)>> = (0..arity)
            .map(|slot| families.iter().map(|family| family[slot].clone()).collect())
            .collect();
        let mut slots = Vec::new();
        for (slot, column) in columns.into_iter().enumerate() {
            let mut entries = Vec::new();
            let mut binds = String::new();
            for (index, ((binder, _), (element, family_bindings))) in
                bindings.iter().zip(column).enumerate()
            {
                entries.extend(family_bindings);
                // The binder's own declared type may name a generic of its
                // own (`source: SignalCell<U'>` over a `(U in T:
                // SignalCell<U>)` slot), which the slot's type binds.
                if let Some(binder_type) = self
                    .program
                    .variables
                    .get(binder)
                    .map(|variable| variable.type_id)
                {
                    entries.push((binder_type, element));
                    self.bind_generics_against(binder_type, element, &mut entries);
                }
                let _ = write!(
                    binds,
                    "let {} = __source{index}.{slot}; ",
                    self.binding_name(*binder)
                );
            }
            let saved = self.enter_substitution(entries);
            let value = self.consumed_value_of(body, depth);
            self.current_substitution = saved;
            slots.push(format!("{{ {binds}{} }}", value?));
        }
        let tuple = match slots.len() {
            0 => "()".to_string(),
            _ => format!("({},)", slots.join(", ")),
        };
        Ok(format!("{{ {prelude}{tuple} }}"))
    }

    /// F101: every generic a declared type names, bound to the matching part
    /// of a concrete one — `SignalCell<U>` against `SignalCell<i32>` binds
    /// `U` to `i32` — walked structurally, keyed both ways a substitution is
    /// read ([`Self::concrete`]).
    fn bind_generics_against(
        &self,
        declared: TypeId,
        concrete: TypeId,
        entries: &mut Vec<(TypeId, TypeId)>,
    ) {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return;
        };
        // The DECLARED side is read as written, not through the substitution
        // in force: an unrolled walk nested in another (F118: a tuple
        // blanket's instance reached from inside an outer walk's slot) runs
        // under the outer slot's binding of the same binder, and reading
        // through it found no generic left to rebind.
        match (self.type_entry(&declared), self.resolve(concrete)) {
            (Some(Type::Generic(constraint_id)), _) => {
                entries.push((declared, concrete));
                entries.push((*constraint_id, concrete));
            }
            (
                Some(Type::Struct(left_id, left) | Type::Enum(left_id, left)),
                Some(Type::Struct(right_id, right) | Type::Enum(right_id, right)),
            ) if left_id == right_id && left.len() == right.len() => {
                for (declared, concrete) in left.clone().into_iter().zip(right.clone()) {
                    self.bind_generics_against(declared, concrete, entries);
                }
            }
            (Some(Type::Tuple(left, _)), Some(Type::Tuple(right, _)))
                if left.len() == right.len() =>
            {
                for (declared, concrete) in left.clone().into_iter().zip(right.clone()) {
                    self.bind_generics_against(declared, concrete, entries);
                }
            }
            _ => {}
        }
    }

    /// F94: a tuple literal with SPREAD elements — `(..pair, 3)`, and the
    /// pack a call collects for a spread parameter (`width(..items)`,
    /// `need2(..pair, 7)`) — is the CONCATENATION of its parts, one level
    /// deep (variadic-generics.md §T): each element is evaluated once, in
    /// order, and a spread one contributes its own slots.
    fn spread_tuple(
        &mut self,
        id: Id,
        elements: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        // F127: the pack's own slot types, which a spread tuple LITERAL's
        // parts take (`draw(..(3, 4))` into `(f64, f64)` writes `3f64`).
        let slot_types: Vec<TypeId> = match self
            .type_of(id)
            .or(self.expected_type)
            .map(|type_id| self.concrete(type_id))
            .and_then(|type_id| self.resolve(type_id))
        {
            Some(Type::Tuple(parts, _)) => parts.clone(),
            _ => Vec::new(),
        };
        let mut prelude = String::new();
        let mut slots = Vec::new();
        let mut parts = 0;
        self.spread_parts(
            elements,
            false,
            &slot_types,
            (&mut prelude, &mut slots, &mut parts),
            depth,
            span,
        )?;
        let tuple = if slots.is_empty() {
            "()".to_string()
        } else {
            format!("({},)", slots.join(", "))
        };
        Ok(format!("{{ {prelude}{tuple} }}"))
    }

    /// [`Self::spread_tuple`]'s walk: each element evaluated once, in order,
    /// into a `__part` binding, a spread one contributing its slots. A
    /// spread of a tuple LITERAL (F127: `..(3, 4)`, labelled or holding
    /// spreads of its own) is its parts, each written at the slot it lands
    /// in — the literal has no settled type of its own to read an arity off.
    fn spread_parts(
        &mut self,
        elements: &[Id],
        inside_a_literal: bool,
        slot_types: &[TypeId],
        (prelude, slots, parts): (&mut String, &mut Vec<String>, &mut usize),
        depth: usize,
        span: Span,
    ) -> Result<(), Error> {
        for element in elements {
            let spread = self.program.spread_elements.contains(element);
            if spread
                && let Some(Expr::Tuple(inner)) = self.program.entity_map.get(element).cloned()
            {
                self.spread_parts(
                    &inner,
                    true,
                    slot_types,
                    (prelude, slots, parts),
                    depth,
                    span,
                )?;
                continue;
            }
            let value = match slot_types.get(slots.len()) {
                Some(expected) if inside_a_literal && !spread => {
                    self.consumed_value_of_expecting(*element, Some(*expected), depth)?
                }
                _ => self.consumed_value_of(*element, depth)?,
            };
            let name = format!("__part{parts}");
            *parts += 1;
            let _ = write!(prelude, "let {name} = {value}; ");
            if !spread {
                slots.push(name);
                continue;
            }
            let arity = match self
                .settled_value_type(*element)
                .map(|type_id| self.concrete(type_id))
                .and_then(|type_id| self.resolve(type_id))
            {
                Some(Type::Tuple(parts, _)) => parts.len(),
                _ => {
                    return Err(unsupported(
                        "a spread element whose tuple type did not resolve",
                        span,
                    ));
                }
            };
            for slot in 0..arity {
                slots.push(format!("{name}.{slot}"));
            }
        }
        Ok(())
    }

    /// The type an `await` produces (J6): a `Task<T>`'s payload.
    ///
    /// `(await pending).id` reads a field off the await, and the await
    /// expression carries no type of its own — `pending` carries `Task<Row>`
    /// and the field is `Row`'s. An operand that is already the payload (an
    /// implicitly-awaited call, whose recorded type is its declared return
    /// type) passes through unchanged.
    fn awaited_type(&self, awaited: Id) -> Option<TypeId> {
        let type_id = self.type_of(awaited)?;
        match self.resolve(type_id)? {
            Type::Struct(struct_id, arguments)
                if self
                    .program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| declaration.name == "Task") =>
            {
                arguments.first().copied()
            }
            _ => Some(type_id),
        }
    }

    /// The return type of a call's callee — what [`Emitter::type_of`] answers
    /// for a call that is not a `Shared` view.
    ///
    /// A field read straight off a call (`fetch_row().id`) had no subject type
    /// at all and was refused. The callee's signature is the answer: its
    /// written return, or the one inference banked for an unannotated callee
    /// (`inferred_return_types`, keyed by function — N170).
    ///
    /// F107: a function WRITTEN `async` whose return is itself a `Task`
    /// answers the task's payload ([`Self::assimilated_return`]).
    fn declared_return_type(&self, call_id: Id) -> Option<TypeId> {
        let returned = self.signature_return_type(call_id)?;
        Some(self.assimilated_return(call_id, returned).0)
    }

    /// The callee's return as its SIGNATURE says it — what
    /// [`Self::declared_return_type`] reads before B149's assimilation.
    fn signature_return_type(&self, call_id: Id) -> Option<TypeId> {
        let call = self.program.function_calls.get(&call_id)?;
        let target = match self.program.entity_map.get(&call.subject_id) {
            Some(Expr::Local(target)) | Some(Expr::Parameter(target)) => *target,
            _ => return None,
        };
        // F59: the callee's return as its signature is EMITTED — written, or
        // the analyzer's inference for an unannotated one (`fun make() { Square
        // { .. } }`, and B460's checked returns). A field read off the call
        // (`make(2).side`) had no struct to find its field in.
        if let Some(function) = self.program.functions.get(&target) {
            return self.return_type_of(function);
        }
        // B718: an EXTERN callee (a host-bound method such as `str::parse_f64`
        // or `List::get`) has no body but always a written return - and the
        // analyzer records no type on the call itself, so a `!` on its result,
        // and a `+` of two of them, found nothing to dispatch on.
        if let Some(function) = self.program.external_functions.get(&target) {
            return Some(function.return_type_id);
        }
        // F53: a call through a CLOSURE-typed binding answers the closure
        // type's return — `erase(r).get()` with `erase: |Root| dyn Src` is a
        // slot call whose receiver is that call, and it had no type to
        // dispatch on.
        let binding_type = self
            .program
            .variables
            .get(&target)
            .map(|variable| variable.type_id)
            .or_else(|| {
                self.program
                    .parameters
                    .get(&target)
                    .map(|parameter| parameter.type_id)
            })?;
        match self.resolve(binding_type)? {
            Type::Closure(_, return_type_id, _, _) => Some(*return_type_id),
            _ => None,
        }
    }

    // --------------------------------------------------------- functions ---

    /// Emits (or reuses) ONE instance of `id`, specialized by `substitution`.
    ///
    /// This is the single monomorphisation path — a free function, an impl
    /// member, an operator's method, a nested generic call all come through
    /// here, because a binding recorded in one channel and read in another is
    /// how the two halves of a monomorphisation come to disagree. The memo key
    /// is (function, the structural keys of the bound types); the reservation is
    /// made BEFORE the body is walked, so a recursive body can call itself.
    ///
    /// A non-generic function reached with an empty substitution keys on an
    /// empty list and keeps its plain `{name}_{id}`, which is what leaves S1a's
    /// emitted programs byte-identical.
    fn ensure_function(
        &mut self,
        id: Id,
        substitution: &HashMap<TypeId, TypeId>,
    ) -> Result<Reserved, Error> {
        self.ensure_function_with_bits(id, substitution, &[])
    }

    /// [`Self::ensure_function`] for an ADAPTED instance (F22): the same
    /// monomorphisation path, keyed on the async bits as well as the types.
    ///
    /// The bits join the type key rather than sitting beside it, so one lookup
    /// still answers "have I emitted this instance", and a function reached
    /// with no bits keys exactly as it did before — which is what leaves every
    /// program that writes no async closure byte-identical.
    fn ensure_function_with_bits(
        &mut self,
        id: Id,
        substitution: &HashMap<TypeId, TypeId>,
        bits: &[Id],
    ) -> Result<Reserved, Error> {
        let function =
            self.program.functions.get(&id).cloned().ok_or_else(|| {
                unsupported("a call to a function with no body", self.span_of(id))
            })?;
        let span = function.name_span;
        // Every entry of the binding THIS call carries belongs in the key — the
        // function's own parameters and the impl binders the analyzer recorded
        // beside them, both of which the body can read. The caller's unrelated
        // bindings are not in it: composition keeps them REACHABLE
        // ([`Self::enter_substitution`]) without keying on them, which is what
        // stops one body per caller.
        let entries: Vec<(TypeId, TypeId)> = self.resolved_entries(substitution);
        let mut key: Vec<String> = entries
            .iter()
            .map(|(_, type_id)| self.type_key(*type_id))
            .collect();
        if !bits.is_empty() {
            key.push(format!(
                "async({})",
                bits.iter()
                    .map(|bit| bit.0.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        if let Some(reserved) = self.instances.get(&(id, key.clone())) {
            return Ok(Reserved {
                name: reserved.name.clone(),
                slot: reserved.slot,
            });
        }

        if !function.has_body {
            return Err(unsupported(
                &format!("the body-less function `{}`", function.name),
                span,
            ));
        }

        let is_main = self
            .program
            .scopes
            .get(&self.program.global_scope_id)
            .and_then(|scope| scope.name_to_id_map.get("main"))
            == Some(&id);

        let name = if is_main {
            "main".to_string()
        } else {
            self.mint_function_name(function.name, id, &key)
        };
        let slot = self.next_function_slot;
        self.next_function_slot += 1;
        self.reserve_instance_contexts(&name, format!("{}:{}", id.0, key.join("\u{1f}")));
        self.instances.insert(
            (id, key),
            Reserved {
                name: name.clone(),
                slot,
            },
        );

        let saved = self.enter_substitution(entries);
        let saved_instance = self.enter_instance(id, bits.to_vec());
        // F117: a member of a bare-trait impl reads its `Self` — typed as the
        // trait, in a type id of its own beside the subject's — as the
        // receiver the subject is bound to, the rewrite a trait default's
        // `Self` takes ([`Self::default_instance`]).
        let bare_trait_self = self.bare_trait_members.get(&id).and_then(|subject| {
            let bound = self.current_substitution.get(subject).copied()?;
            match self.type_entry(subject) {
                Some(Type::Trait(trait_id, _)) => Some((*trait_id, self.concrete(bound))),
                _ => None,
            }
        });
        let saved_self = bare_trait_self.map(|(trait_id, receiver)| {
            (
                self.current_self_type.replace(receiver),
                std::mem::replace(&mut self.current_self_traits, HashSet::from([trait_id])),
            )
        });
        let saved_function = self.current_function.replace(id);
        let emitted = self
            .function_body(&function, span, is_main, &name)
            .map_err(|error| self.locate_refusal(error, function.id));
        self.current_function = saved_function;
        if let Some((self_type, self_traits)) = saved_self {
            self.current_self_type = self_type;
            self.current_self_traits = self_traits;
        }
        self.restore_instance(saved_instance);
        self.current_substitution = saved;
        let out = emitted?;
        self.functions.insert(slot, out);
        Ok(Reserved { name, slot })
    }

    /// F22: swaps in the adapted-instance context a body is about to be
    /// emitted under, and answers the one it displaced.
    fn enter_instance(
        &mut self,
        function_id: Id,
        bits: Vec<Id>,
    ) -> (Vec<Id>, Option<AdaptedInstance>) {
        let info = self
            .program
            .adapted_instances
            .get(&(function_id, bits.clone()))
            .cloned();
        (
            std::mem::replace(&mut self.current_adapted_bits, bits),
            std::mem::replace(&mut self.current_instance, info),
        )
    }

    fn restore_instance(&mut self, saved: (Vec<Id>, Option<AdaptedInstance>)) {
        self.current_adapted_bits = saved.0;
        self.current_instance = saved.1;
    }

    /// F22: the async bits the CALLEE of `call_expr_id` must be emitted at, as
    /// this instance recorded them.
    /// F168: opens `name`'s record in [`Self::instance_contexts`], unanswered
    /// until its body is walked.
    fn reserve_instance_contexts(&mut self, name: &str, key: String) {
        self.instance_contexts.insert(
            name.to_string(),
            InstanceContexts {
                key,
                declared: None,
            },
        );
    }

    /// F168: whether the instance named `instance` takes an argument at
    /// `parameter` — every written parameter, and a hidden context parameter
    /// when the instance declares it.
    ///
    /// An instance still being walked has no answer yet, so the round's seed
    /// gives one and the assumption is recorded ([`emit`] repeats the round
    /// when it fails). A call that names no instance (`None`: a call through a
    /// `dyn` slot's declaration, positioned against the declaration's own
    /// parameters) passes every parameter, as before F168.
    fn instance_declares(&mut self, instance: Option<&str>, parameter: Id) -> bool {
        if !self
            .program
            .context_hidden_parameters
            .contains_key(&parameter)
        {
            return true;
        }
        let Some(record) = instance.and_then(|name| self.instance_contexts.get(name)) else {
            return true;
        };
        match &record.declared {
            Some(declared) => declared.contains(&parameter),
            None => {
                let assumed = self
                    .context_seed
                    .get(&record.key)
                    .is_some_and(|seeded| seeded.contains(&parameter));
                let key = record.key.clone();
                self.context_assumptions.push((key, parameter, assumed));
                assumed
            }
        }
    }

    fn callee_bits(&self, call_expr_id: Id) -> Vec<Id> {
        self.current_instance
            .as_ref()
            .and_then(|instance| instance.callee_bits.get(&call_expr_id))
            .cloned()
            .unwrap_or_default()
    }

    /// F21: whether this function returns a view inside an enum PAYLOAD, and
    /// whether that view is writable — the `Option<&mut T>` shape a
    /// view-returning `Arena::get` needs.
    ///
    /// Two records answer the first half between them, and neither alone.
    /// `borrows` is the projected parameter set — non-empty exactly when what
    /// comes back ALIASES a parameter — and `returns_view` is the signature's
    /// own statement that the RETURN TYPE is a view. A function with a
    /// projection and no view return type is projecting through something else,
    /// and the payload is the only thing it can be: `fun get_mut(&mut self):
    /// Option<&mut i32>` records `borrows = {0}` with both view flags false,
    /// where `fun same(x: &mut i32): &mut i32 borrows x` records `borrows = {0}`
    /// with both true.
    ///
    /// The second half — `&` or `&mut` — is read off the CONSTRUCTION, because
    /// nothing in the signature's records distinguishes `Option<&i32>` from
    /// `Option<&mut i32>` (`get` and `get_mut` have identical flags) and the
    /// receiver's own convention is the wrong answer for a `&mut self` method
    /// that hands back a read-only projection. A body constructs its return
    /// type's payload at one permission, since it has one return type.
    fn payload_view_of(&self, function: &vilan_core::analyzer::Function<'src>) -> Option<bool> {
        if function.borrows.is_empty() || function.returns_view || function.returns_mut_view {
            return None;
        }
        let mut found = None;
        let mut visited = HashSet::new();
        for statement in function
            .body
            .0
            .iter()
            .copied()
            .chain(std::iter::once(function.body.1))
        {
            self.find_payload_view(statement, &mut found, &mut visited);
        }
        found
    }

    /// The first variant construction in a body whose payload is a `&`/`&mut`,
    /// and which of the two it is.
    fn find_payload_view(&self, expr_id: Id, found: &mut Option<bool>, visited: &mut HashSet<Id>) {
        if found.is_some() || !visited.insert(expr_id) {
            return;
        }
        // The subject of a variant construction is a LOCAL that resolves to the
        // variant, not the variant itself — the same two hops
        // [`Emitter::call_expression`] takes.
        if let Some(Expr::Call(call_id)) = self.program.entity_map.get(&expr_id)
            && let Some(call) = self.program.function_calls.get(call_id)
            && let Some(Expr::Local(target)) = self.program.entity_map.get(&call.subject_id)
            && let Some(Expr::EnumVariant(_, _)) = self.program.entity_map.get(target)
        {
            for argument in &call.argument_ids {
                if let Some(Expr::Reference(_, mutable)) = self.program.entity_map.get(argument) {
                    *found = Some(*mutable);
                    return;
                }
            }
        }
        for child in self.children_of(expr_id) {
            self.find_payload_view(child, found, visited);
        }
    }

    /// One instance's signature and body, under the substitution already
    /// installed. Split out so `ensure_function` restores the substitution on
    /// the refusal path as well as the success one.
    fn function_body(
        &mut self,
        function: &vilan_core::analyzer::Function<'src>,
        span: Span,
        is_main: bool,
        name: &str,
    ) -> Result<String, Error> {
        // J6: asyncness is the INFERRED set, not the declared keyword — a
        // function whose body awaits is async whether or not it says so, and
        // `async_functions` is what the JS emitter reads for the same reason.
        // F22: an ADAPTED instance is async because an async closure reached
        // it, whether or not the declaration says so — the same question the
        // JS emitter asks of `AdaptedInstance::is_async`.
        let is_async = self.program.async_functions.contains(&function.id)
            || self
                .current_instance
                .as_ref()
                .is_some_and(|instance| instance.is_async);
        let mut parameters = Vec::new();
        for parameter_id in &function.parameters {
            parameters.push((
                *parameter_id,
                self.parameter_declaration(*parameter_id, span)?,
            ));
        }
        let returned = match self.return_type_of(function) {
            Some(type_id) => {
                // A function whose DECLARED return type is `async |T| U`
                // (J2's `async_returning`).
                self.expects_async = self.program.async_returning.contains(&function.id);
                // F21: a view inside the returned PAYLOAD (`Option<&mut T>`),
                // which `returns_view` does not cover — see
                // [`Emitter::payload_view_of`].
                self.expects_payload_view = self.payload_view_of(function);
                let rendered = self.rust_type(type_id, span);
                self.expects_async = false;
                self.expects_payload_view = None;
                let rendered = rendered?;
                // The type system has no reference form — a `borrows` function's
                // return type IS its pointee's, and whether a view comes back is
                // recorded beside it. Without this the signature says `i32`
                // where the body hands back `&mut i32`.
                if function.returns_mut_view {
                    format!("&mut {rendered}")
                } else if function.returns_view {
                    format!("&{rendered}")
                } else {
                    rendered
                }
            }
            None => "()".to_string(),
        };

        // F31: the body's liveness, computed before it is walked and once per
        // function however many instantiations it is emitted at.
        self.compute_liveness(function.id, &function.body.0, function.body.1);
        let mut body = String::new();
        let saved_view = std::mem::replace(
            &mut self.current_returns_view,
            function.returns_view || function.returns_mut_view,
        );
        let saved_returns_async = std::mem::replace(
            &mut self.returns_an_async_closure,
            self.program.async_returning.contains(&function.id),
        );
        let declared_return = self
            .return_type_of(function)
            .map(|type_id| self.concrete(type_id));
        let saved_return_type = std::mem::replace(&mut self.current_return_type, declared_return);
        let saved_origin = self.current_origin.replace(function.name);
        // F168: the hidden context parameters THIS body names, and so the ones
        // its signature declares — scoped to the instance, since a nested
        // walk (a callee, or this function at another binding) names its own.
        let saved_referenced = self.referenced_hidden.take();
        let boxed = self.boxed_parameter_prologue(&function.parameters);
        if !boxed.is_empty() {
            let _ = writeln!(body, "    {}", boxed.trim_end());
        }
        let walked = self.emit_block(&function.body.0, function.body.1, &mut body, 1);
        let referenced = self.referenced_hidden.replace(saved_referenced);
        self.current_origin = saved_origin;
        self.current_return_type = saved_return_type;
        self.returns_an_async_closure = saved_returns_async;
        self.current_returns_view = saved_view;
        walked?;
        let declared: HashSet<Id> = function
            .parameters
            .iter()
            .copied()
            .filter(|parameter| {
                self.program
                    .context_hidden_parameters
                    .contains_key(parameter)
                    && referenced.contains(parameter)
            })
            .collect();
        let parameters: Vec<(Id, String)> = parameters
            .into_iter()
            .filter(|(parameter, _)| {
                !self
                    .program
                    .context_hidden_parameters
                    .contains_key(parameter)
                    || declared.contains(parameter)
            })
            .collect();
        if let Some(record) = self.instance_contexts.get_mut(name) {
            record.declared = Some(declared);
        }
        let (parameters, returned, lifetimes) =
            Self::name_the_borrowed_lifetime(function, parameters, returned);

        let mut out = String::new();
        // F25: whether `main`'s body was opened inside a `main_guard` closure
        // that has to be closed after it.
        let mut closes_a_guard = false;
        let answers_an_exit_code = is_main && returned != "()";
        if answers_an_exit_code && (is_async || returned != "i32") {
            return Err(unsupported(
                &format!(
                    "a{} `main` answering a `{returned}` exit code",
                    if is_async { "n async" } else { "" }
                ),
                span,
            ));
        }
        if is_main {
            if is_async {
                // `async fun main` — `main` itself cannot be async, so the real
                // body is its own `async fn` and `main` is the one call into the
                // executor. `block_on` drives the loop until both the microtask
                // queue and the deadline list are empty, which is where node
                // exits too.
                // F25: `main_guard` is what makes an uncaught failure answer
                // node's shape — the message alone on stderr, exit code 1 —
                // rather than Rust's panic banner and 101.
                let _ = writeln!(out, "fn main() {{");
                let _ = writeln!(
                    out,
                    "    vilan_rt::main_guard(|| vilan_rt::executor::block_on({ASYNC_MAIN_BODY}()));"
                );
                let _ = writeln!(out, "}}");
                let _ = writeln!(out, "async fn {ASYNC_MAIN_BODY}() {{");
            } else if answers_an_exit_code {
                // A `main` answering its exit code (`fun main(): i32`): the
                // JS backend writes `process.exit(main())`. The body is the
                // closure's value, so its frame — and every teardown in it —
                // has ended before the code is handed to the process.
                let _ = writeln!(out, "fn main() {{");
                let _ = writeln!(out, "    vilan_rt::main_guard_exiting(|| -> i32 {{");
                closes_a_guard = true;
            } else {
                let _ = writeln!(out, "fn main() {{");
                let _ = writeln!(out, "    vilan_rt::main_guard(|| {{");
                closes_a_guard = true;
            }
        } else {
            let _ = writeln!(
                out,
                "{}fn {name}{lifetimes}({}) -> {returned} {{",
                if is_async { "async " } else { "" },
                parameters.join(", ")
            );
        }
        // std-54's B?1 (its native half): a void `main` whose tail is a call
        // written without its `;` (`print("x")`) left that call as the
        // closure's tail expression, and the `run_pending()` appended below
        // followed it with no `;` between — rustc refused the build. The tail
        // is `()` (the checker holds a void `main` to it), so ending it as a
        // statement changes nothing else.
        if is_main && !is_async && !answers_an_exit_code {
            let end = body.trim_end().len();
            if !body[..end].ends_with([';', '}', '{']) && end > 0 {
                body.insert(end, ';');
            }
        }
        out.push_str(&body);
        // F20: node runs its event loop AFTER the module's top level returns, so
        // a synchronous `main` that left a microtask behind — which
        // `std::reactive`'s late-write path does — must still let it run. The
        // async `main` above reaches the same loop through `block_on`, and a
        // program that queued nothing pays one empty loop turn.
        //
        // It runs INSIDE F25's `main_guard`, and that is the point of the
        // order: a panic raised by a microtask this turn is the program
        // failing, and it owes node's exit code and node's stderr like any
        // other.
        if is_main && !is_async && !answers_an_exit_code {
            let _ = writeln!(out, "    vilan_rt::executor::run_pending();");
        }
        if closes_a_guard {
            let _ = writeln!(out, "    }});");
        }
        let _ = writeln!(out, "}}");
        Ok(out)
    }

    /// What a function hands back — the DECLARED return type where one was
    /// written, else the type of its body's tail, else its first `ret`'s.
    ///
    /// The fallback is not a nicety. `impl Id with Default { fun default() {
    /// Id::new(0) } }` writes no return type because the trait declared
    /// `Self`, and reading only the declaration emitted `-> ()` for a body that
    /// hands back an `Id` — rustc's `expected Id_8605, found ()`. JavaScript
    /// never had to ask, which is why the gap survived S1a.
    /// B760: a view return over two or more reference parameters names its
    /// lifetime. Rust elides an output lifetime only from a lone reference
    /// input, so `fun from_left(left: &mut T, right: &T): &mut F borrows left`
    /// was rustc's E0106. The parameters the return BORROWS (its `borrows`
    /// positions) and the return share one named lifetime, `'v`; every other
    /// reference keeps its own elided one, which is what the `borrows` clause
    /// says (the view does not outlive `right`'s loan only if it borrows it).
    /// A view inside a returned payload (`Option<&mut T>`) is not covered.
    fn name_the_borrowed_lifetime(
        function: &vilan_core::analyzer::Function<'src>,
        parameters: Vec<(Id, String)>,
        returned: String,
    ) -> (Vec<String>, String, &'static str) {
        let reference_of = |rendered: &str| rendered.find(": &").map(|at| at + 2);
        let references = parameters
            .iter()
            .filter(|(_, rendered)| reference_of(rendered).is_some())
            .count();
        let returns_a_reference = returned.starts_with('&');
        if !(function.returns_view || function.returns_mut_view)
            || !returns_a_reference
            || references < 2
            || function.borrows.is_empty()
        {
            return (
                parameters
                    .into_iter()
                    .map(|(_, rendered)| rendered)
                    .collect(),
                returned,
                "",
            );
        }
        let parameters = parameters
            .into_iter()
            .map(|(parameter, mut rendered)| {
                let borrowed = function
                    .parameters
                    .iter()
                    .position(|declared| *declared == parameter)
                    .is_some_and(|position| function.borrows.contains(&(position as u32)));
                if borrowed && let Some(at) = reference_of(&rendered) {
                    rendered.insert_str(at + 1, "'v ");
                }
                rendered
            })
            .collect();
        (parameters, format!("&'v {}", &returned[1..]), "<'v>")
    }

    fn return_type_of(&self, function: &vilan_core::analyzer::Function<'src>) -> Option<TypeId> {
        if let Some(type_id) = function.return_type_id {
            return Some(type_id);
        }
        // The analyzer's own answer for an unannotated function, where it
        // reached an exact one. A tail the walk below cannot type — a bare
        // `true`, which carries no expression type — emitted `-> ()` for
        // kolt's `is_fingerprinted`, and every `ret false` in it was refused.
        if let Some(type_id) = self.program.inferred_return_types.get(&function.id) {
            return Some(*type_id);
        }
        let from_tail = self.value_type_of(function.body.1);
        if from_tail.is_some() {
            return from_tail;
        }
        function
            .rets
            .iter()
            .find_map(|(_, value)| value.and_then(|value| self.value_type_of(value)))
    }

    /// The type an expression EVALUATES to, for the return-type inference above
    /// — `type_of`, and, where that is silent about a call, the callee's own
    /// answer.
    ///
    /// The recursion is what `default.vl` needs: the impl's `fun default() {
    /// Id::new(0) }` writes no return type and its tail is a call to
    /// `Id::new`, which writes none either, so one hop of inference answers
    /// `()` for a chain the analyzer had fully typed.
    fn value_type_of(&self, expr_id: Id) -> Option<TypeId> {
        let _guard = vilan_core::util::RecursionGuard::enter()?;
        if let Some(type_id) = self
            .type_of(expr_id)
            .filter(|type_id| !matches!(self.resolve(*type_id), Some(Type::Void) | None))
        {
            return Some(type_id);
        }
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&expr_id) else {
            return None;
        };
        let subject_id = self.program.function_calls.get(call_id)?.subject_id;
        match self.program.entity_map.get(&subject_id) {
            Some(Expr::Local(target)) => {
                let callee = self.program.functions.get(target)?;
                self.return_type_of(callee)
            }
            // A VALUE call — `(self.fn)()`. The subject's own type is a
            // closure, and a closure type carries its return type: `fun
            // next(self): T { (self.fn)() }` writes no return type (the trait
            // declared one), and without this hop the instance was emitted
            // `-> ()` over a body handing back an `i32`.
            _ => match self.resolve(self.type_of(subject_id)?)? {
                Type::Closure(_, return_type_id, _, _) => Some(*return_type_id),
                _ => None,
            },
        }
    }

    /// The Rust name for one instance. `{name}_{id}` for the non-generic case
    /// (S1a's spelling, kept so its output does not move) and a per-function
    /// sequence number after it for an instantiation.
    fn mint_function_name(&self, name: &str, id: Id, key: &[String]) -> String {
        if key.is_empty() {
            return format!("{}_{}", sanitize(name), id.0);
        }
        let mut sequence = 0;
        for (existing, _) in self.instances.keys() {
            if *existing == id {
                sequence += 1;
            }
        }
        format!("{}_{}_{}", sanitize(name), id.0, sequence)
    }

    fn parameter_declaration(&mut self, id: Id, span: Span) -> Result<String, Error> {
        let (binder, rendered) = self.parameter_parts(id, span)?;
        Ok(format!("{binder}: {rendered}"))
    }

    /// A parameter's declaration in its two halves: the BINDER (`mut name`)
    /// and the Rust TYPE it is received at. The type alone is what a closure's
    /// `dyn Fn(..)` signature is written from (F44), so it is rendered once, by
    /// the same rules the declaration uses, and the two cannot disagree.
    fn parameter_parts(&mut self, id: Id, span: Span) -> Result<(String, String), Error> {
        self.parameter_parts_at(id, None, span)
    }

    /// [`Self::parameter_parts`], with the parameter's type taken from
    /// `positioned` where the analyzer recorded none — a closure literal's
    /// parameter that only its POSITION types (F74).
    fn parameter_parts_at(
        &mut self,
        id: Id,
        positioned: Option<TypeId>,
        span: Span,
    ) -> Result<(String, String), Error> {
        if self.program.context_hidden_parameters.contains_key(&id) {
            return self.context_parameter_parts(id, span);
        }
        let mut parameter = self
            .program
            .parameters
            .get(&id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved parameter", span))?;
        if let Some(positioned) = positioned
            && matches!(
                self.resolve(parameter.type_id),
                None | Some(Type::Unresolved | Type::Unknown)
            )
        {
            parameter.type_id = positioned;
        }
        // F20: a `lazy` parameter carries the memo cell, by value — one handle
        // per call, and a FORWARD passes the same cell on so a chain memoizes
        // once. M81's eager set is the exception: a parameter every call site
        // filled inertly holds the plain value and its reads do not force, so it
        // is an ordinary parameter here too.
        if parameter.lazy && !self.program.lazy_eager_parameters.contains(&id) {
            let rendered = self.rust_type(parameter.type_id, span)?;
            return Ok((self.binding_name(id), format!("vilan_rt::Lazy<{rendered}>")));
        }
        // A parameter declared `async |T| U` (J2's `async_values`, which the
        // inference also fills for an unannotated binding that holds one) —
        // or, F22, one THIS INSTANCE adapts: `fun run(f: || i32)` is declared
        // synchronous and its adapted instance takes a future-answering
        // closure, which is the whole of what an adapted instance is.
        self.expects_async =
            self.program.async_values.contains(&id) || self.current_adapted_bits.contains(&id);
        let rendered = self.rust_type(parameter.type_id, span);
        self.expects_async = false;
        let rendered = rendered?;
        let form = self.receiving_form(&parameter);
        let declaration = match form {
            Receiving::ByValue => rendered,
            Receiving::Ref => format!("&{rendered}"),
            Receiving::RefMut => format!("&mut {rendered}"),
        };
        // H9 (`mut-parameters.md`): `mut x` is BINDER mutability of the
        // callee's by-value copy, which is exactly Rust's `mut x: T`. Written
        // on every by-value parameter rather than only the `mut` ones, because
        // a by-value parameter IS a local copy and a `mut` binder on one
        // changes nothing a caller can observe — while getting the set wrong
        // is a rustc refusal (`cannot assign to immutable argument`). A
        // reference parameter keeps no `mut`: there the binder's mutability
        // would be the POINTER's, which is a different claim.
        let binder = match form {
            Receiving::ByValue => "mut ",
            _ => "",
        };
        Ok((format!("{binder}{}", self.binding_name(id)), declaration))
    }

    /// A HIDDEN CONTEXT parameter's declaration (J6), in
    /// [`Self::parameter_parts`]' two halves.
    ///
    /// `context::thread_contexts` rewrites every ambient read into a parameter
    /// and every call into one that passes the value — so by the time a program
    /// reaches a backend, a `context` clause is ordinary plumbing. What it is
    /// NOT is an ordinary `parameters` record: the pass keeps those out of the
    /// map deliberately (editing-dx.md §19.3 — a fabricated entry would dress
    /// compiler plumbing as source in completion and every other consumer), and
    /// leaves a marker naming the context binding the parameter threads.
    ///
    /// So the type comes from that binding: it is declared `Context<T>`, and
    /// the value threaded through is its `T` — under an `Option` for the SAFE
    /// flavour (`ambient-owner.md` §2.1), which is what
    /// [`Emitter::context_parameter_type`] decides. The binder is `mut` because
    /// nothing in the IR says whether the plumbing writes it, and an unused
    /// `mut` is in `PRELUDE`'s allow list.
    fn context_parameter_parts(&mut self, id: Id, span: Span) -> Result<(String, String), Error> {
        let rendered = self.context_parameter_type(id, span)?;
        Ok((format!("mut {}", self.binding_name(id)), rendered))
    }

    /// The native type a context-threaded hidden parameter carries — the
    /// context's value type, under an `Option` for the safe flavour.
    fn context_parameter_type(&mut self, id: Id, span: Span) -> Result<String, Error> {
        let Some(context) = self.program.context_hidden_parameters.get(&id).copied() else {
            return Err(unsupported(
                "a parameter that is not context-threaded",
                span,
            ));
        };
        // F23: a LOOKUP, not an inference. `context.rs` knows the flavour where
        // it mints the parameter (the node's provider settles it) and records
        // it; the emitter used to re-derive it from the arguments the call
        // sites pass, which needed a worklist, could not see through a
        // clause-typed parameter without first connecting it to every closure
        // literal that can land there, and defaulted to the strict reading when
        // nothing settled — a guess that showed up as a rustc type error.
        let optional = self
            .program
            .context_optional_hidden_parameters
            .contains(&id);
        let value = self.context_value_type(context, span)?;
        Ok(if optional {
            format!("Option<{value}>")
        } else {
            value
        })
    }

    /// How a parameter is RECEIVED natively.
    ///
    /// The three conventions map straight across, with one synthesis: a BARE
    /// `self` is a loan (spec §6.8 R3 — the receiver is not consumed), so it
    /// arrives as `&T` even though nothing in the source wrote an `&`. Every
    /// other bare parameter is a by-value copy, which rule 1 already paid for
    /// at the call site.
    ///
    /// `mut self` is NOT that loan: H9 makes it the callee's own by-value copy,
    /// and `mut-parameters.vl` is the pin — `original.with_x(9)` leaves
    /// `original.x` at 0, so the receiver was copied. Reading it as a loan
    /// emitted `&Point` where the body assigns a field, which rustc refuses.
    /// Whether a parameter is a VALUE in vilan that this backend receives by
    /// reference — a bare, non-`mut` `self`, which nothing can write through,
    /// so a `&T` is a copy nobody can tell apart from one.
    fn is_a_value_received_by_reference(
        &self,
        parameter: &vilan_core::analyzer::Parameter<'_>,
    ) -> bool {
        parameter.convention == Convention::Bare && self.receiving_form(parameter) == Receiving::Ref
    }

    fn receiving_form(&self, parameter: &vilan_core::analyzer::Parameter<'_>) -> Receiving {
        match parameter.convention {
            Convention::Ref => Receiving::Ref,
            Convention::RefMut => Receiving::RefMut,
            Convention::Bare if parameter.name == "self" && !parameter.mutable => Receiving::Ref,
            Convention::Bare
                if !parameter.mutable
                    && !parameter.lazy
                    && self.door_keys.contains(&parameter.id) =>
            {
                Receiving::Ref
            }
            Convention::Bare | Convention::Own => Receiving::ByValue,
        }
    }

    // ---------------------------------------------------------- the walk ---

    fn indent(depth: usize) -> String {
        "    ".repeat(depth)
    }

    fn emit_block(
        &mut self,
        statements: &[Id],
        tail: Id,
        out: &mut String,
        depth: usize,
    ) -> Result<(), Error> {
        let pad = Self::indent(depth);
        let early_drops = self.early_drops(statements);
        for statement in statements {
            for binding in teardown::statement_teardown(self.program, *statement) {
                if let Some(type_id) = self
                    .program
                    .variables
                    .get(&binding)
                    .map(|variable| variable.type_id)
                {
                    let span = self.span_of(*statement);
                    self.refuse_an_unordered_drop(type_id, span, &mut HashSet::new())?;
                }
            }
        }
        for (index, statement) in statements.iter().enumerate() {
            let rendered = self.statement(*statement, depth)?;
            if !rendered.is_empty() {
                let _ = writeln!(out, "{pad}{rendered}");
            }
            for binding in early_drops.get(&index).into_iter().flatten() {
                let _ = writeln!(out, "{pad}std::mem::drop({});", self.binding_name(*binding));
            }
        }
        if !matches!(self.program.entity_map.get(&tail), Some(Expr::Void) | None) {
            // A block's trailing expression is a VALUE position — it is what the
            // block evaluates to — so rule 1's copy is owed here exactly as it
            // is at an argument. `fun to_string(self): str { self }` is the
            // shape: the tail reads a loan and the signature hands back a value.
            //
            // UNLESS this is the body tail of a `borrows` function, whose
            // return type IS a reference: `fun same(x: &mut i32): &mut i32 { x }`
            // passes the loan on, and copying out of it answers `i32` where the
            // signature promised `&mut i32`.
            let returns_the_loan = depth == 1 && self.current_returns_view;
            // The body TAIL of a function declared `-> async |T| U` is a
            // return position, so a closure literal landing there answers a
            // future. See [`Emitter::returns_an_async_closure`].
            self.expects_async_value = depth == 1 && self.returns_an_async_closure;
            let saved_expected = if depth == 1 {
                std::mem::replace(&mut self.expected_type, self.current_return_type)
            } else {
                self.expected_type
            };
            let rendered = if returns_the_loan {
                self.expression(tail, depth)
            } else {
                let expecting = self.expected_type;
                self.consumed_value_of_expecting(tail, expecting, depth)
            };
            self.expected_type = saved_expected;
            self.expects_async_value = false;
            let rendered = rendered?;
            let _ = writeln!(out, "{pad}{rendered}");
        }
        Ok(())
    }

    // ------------------------------------------------------- teardown ----

    /// F97: the resource bindings a block destroys BEFORE its end, keyed by
    /// the index of the statement they drop after, each list in drop order.
    ///
    /// destruction.md §5/§7 as amended by `lifetimes.md` §6: an owned
    /// resource drops after the statement holding its LAST read, not at its
    /// scope's end. Rust drops a binding at its scope's end, in reverse
    /// declaration order — which is the law at every extent that reaches the
    /// block's end, a `ret`, a `jump` and a panic included — so only an
    /// extent short of the end owes an explicit `std::mem::drop`, written
    /// after the statement the analyzer's [`vilan_core::analyzer::DropExtent`] names.
    ///
    /// The extents are the JS transformer's, from the one resolution both
    /// emitters call (N154: [`vilan_core::teardown::region_end`]): a region is
    /// widened over the last reads of the names declared inside it, and a
    /// region nested in another is cut at the outer one's end, inner drops
    /// first. The two backends print their teardowns in one order only if
    /// they agree on where each region ends.
    fn early_drops(&self, statements: &[Id]) -> HashMap<usize, Vec<Id>> {
        let mut plan: HashMap<usize, Vec<Id>> = HashMap::default();
        if statements
            .iter()
            .all(|statement| teardown::statement_teardown(self.program, *statement).is_empty())
        {
            return plan;
        }
        self.plan_teardowns(statements, 0, statements.len(), &mut plan);
        plan
    }

    /// One range of [`Self::early_drops`]: `walk_scope_body`'s recursion.
    fn plan_teardowns(
        &self,
        statements: &[Id],
        start: usize,
        end: usize,
        plan: &mut HashMap<usize, Vec<Id>>,
    ) {
        let mut index = start;
        while index < end {
            let bindings = teardown::statement_teardown(self.program, statements[index]);
            if bindings.is_empty() {
                index += 1;
                continue;
            }
            let extent = teardown::region_end(self.program, &bindings, statements, index + 1, end);
            self.plan_teardowns(statements, index + 1, extent, plan);
            // A binding the program hands to the `drop` sink itself (B150)
            // keeps its region — it shapes the regions nested in it exactly
            // as on JS — but owes no second drop: the sink moved it.
            if extent < statements.len() {
                plan.entry(extent - 1).or_default().extend(
                    bindings
                        .into_iter()
                        .rev()
                        .filter(|binding| !self.program.explicit_drop_bindings.contains(binding)),
                );
            }
            index = extent;
        }
    }

    /// Refuses, by name, a binding this block DROPS WHOLE (it owes a
    /// teardown at its scope's end or its last use) whose type holds an
    /// aggregate whose members' teardown ORDER is visible and that this
    /// backend cannot declare reversed: two or more members that owe a
    /// teardown in a tuple, a fixed array or one enum variant's payloads, at
    /// any depth. vilan drops an aggregate's members in REVERSE
    /// (destruction.md §5), Rust drops a tuple's, an array's and a variant's
    /// in declaration order, and only a struct's fields can be declared the
    /// other way round ([`Self::ensure_struct`]) — so the base printed the
    /// teardowns in the opposite order to the JS backend, silently. A value
    /// CONSUMED instead (a `match` moving its payloads out, resource_take.vl's
    /// `Couple::Two`) never runs Rust's glue over the aggregate, and builds.
    fn refuse_an_unordered_drop(
        &mut self,
        type_id: TypeId,
        span: Span,
        visiting: &mut HashSet<Id>,
    ) -> Result<(), Error> {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return Ok(());
        };
        let concrete = self.concrete(type_id);
        match self.resolve(concrete).cloned() {
            Some(Type::Tuple(elements, _)) => {
                self.refuse_an_unordered_teardown(&elements, "a tuple", span)?;
                for element in elements {
                    self.refuse_an_unordered_drop(element, span, visiting)?;
                }
            }
            Some(Type::Array(element, length)) => {
                if self.array_length(length).is_none_or(|length| length > 1) {
                    self.refuse_an_unordered_teardown(&[element, element], "a fixed array", span)?;
                }
                self.refuse_an_unordered_drop(element, span, visiting)?;
            }
            Some(Type::Struct(id, arguments)) => {
                let Some(declaration) = self.program.structs.get(&id).cloned() else {
                    return Ok(());
                };
                if declaration.external || !visiting.insert(id) {
                    return Ok(());
                }
                let entries =
                    self.nominal_entries(&declaration.generic_parameter_constraint_ids, &arguments);
                let saved = self.enter_substitution(entries);
                let checked = declaration.fields.iter().try_for_each(|field| {
                    self.refuse_an_unordered_drop(field.type_id, span, visiting)
                });
                self.current_substitution = saved;
                checked?;
            }
            Some(Type::Enum(id, arguments)) => {
                let Some(declaration) = self.program.enums.get(&id).cloned() else {
                    return Ok(());
                };
                if !visiting.insert(id) {
                    return Ok(());
                }
                let entries =
                    self.nominal_entries(&declaration.generic_parameter_constraint_ids, &arguments);
                let saved = self.enter_substitution(entries);
                let checked = declaration.variants.iter().try_for_each(|variant| {
                    self.refuse_an_unordered_teardown(
                        &variant.data_type_ids,
                        &format!("the variant `{}::{}`", declaration.name, variant.name),
                        span,
                    )?;
                    variant.data_type_ids.iter().try_for_each(|payload| {
                        self.refuse_an_unordered_drop(*payload, span, visiting)
                    })
                });
                self.current_substitution = saved;
                checked?;
            }
            _ => {}
        }
        Ok(())
    }

    /// One aggregate's members: two or more that owe a teardown are refused
    /// ([`Self::refuse_an_unordered_drop`]).
    fn refuse_an_unordered_teardown(
        &self,
        members: &[TypeId],
        what: &str,
        span: Span,
    ) -> Result<(), Error> {
        let owing = members
            .iter()
            .filter(|member| self.owes_a_teardown(**member, &mut HashSet::new()))
            .count();
        if owing > 1 {
            return Err(unsupported(
                &format!(
                    "{what} holding two or more values that owe a teardown (vilan drops them \
                     in reverse, Rust in declaration order; hold them in a struct's fields)"
                ),
                span,
            ));
        }
        Ok(())
    }

    /// F97: whether dropping a value of `type_id` runs a `Drop` body
    /// somewhere inside it — its own nominal's, a field's or a payload's, an
    /// element's. Only such fields' order is visible, so only a struct with
    /// two of them declares its fields reversed. `visiting` cuts recursion.
    fn owes_a_teardown(&self, type_id: TypeId, visiting: &mut HashSet<Id>) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        let concrete = self.concrete(type_id);
        match self.resolve(concrete).cloned() {
            Some(Type::Struct(struct_id, arguments)) => {
                if self.drop_nominals.contains_key(&struct_id) {
                    return true;
                }
                if arguments
                    .iter()
                    .any(|argument| self.owes_a_teardown(*argument, visiting))
                {
                    return true;
                }
                if !visiting.insert(struct_id) {
                    return false;
                }
                self.program
                    .structs
                    .get(&struct_id)
                    .is_some_and(|declaration| {
                        declaration
                            .fields
                            .iter()
                            .any(|field| self.owes_a_teardown(field.type_id, visiting))
                    })
            }
            Some(Type::Enum(enum_id, arguments)) => {
                if self.drop_nominals.contains_key(&enum_id) {
                    return true;
                }
                if arguments
                    .iter()
                    .any(|argument| self.owes_a_teardown(*argument, visiting))
                {
                    return true;
                }
                if !visiting.insert(enum_id) {
                    return false;
                }
                self.program.enums.get(&enum_id).is_some_and(|declaration| {
                    declaration.variants.iter().any(|variant| {
                        variant
                            .data_type_ids
                            .iter()
                            .any(|payload| self.owes_a_teardown(*payload, visiting))
                    })
                })
            }
            Some(Type::Tuple(elements, _)) => elements
                .iter()
                .any(|element| self.owes_a_teardown(*element, visiting)),
            Some(Type::Array(element, _)) => self.owes_a_teardown(element, visiting),
            _ => false,
        }
    }

    /// One statement, which is an expression plus a `;` for every form that
    /// needs one. `if`, `match` and the loops are statements in Rust already.
    /// A STATEMENT is rendered with no expected type: its value is discarded,
    /// so the expectation of the block around it (a function's return type,
    /// an arm's) is not its to meet. Before this, a loop inside an `if` arm of
    /// a function answering `i32` emitted its condition's literal at that
    /// width — `while (index > (0i32))` over a `usize` counter, which rustc
    /// refused — because the position's expectation outranks a literal's own
    /// record in [`Self::number_literal`]. Each statement that has a position
    /// of its own (a `let`'s annotation, an assignment's place, an argument)
    /// sets that expectation itself.
    fn statement(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        self.expecting_nothing(|emitter| match emitter.program.entity_map.get(&id) {
            Some(Expr::Void) | None => Ok(String::new()),
            Some(Expr::If(_)) if emitter.program.guard_continuations.contains_key(&id) => {
                emitter.guard_clause(id, depth)
            }
            Some(Expr::If(_)) | Some(Expr::For(_, _)) | Some(Expr::ForEach(_, _, _)) => {
                emitter.expression(id, depth)
            }
            _ => Ok(format!("{};", emitter.expression(id, depth)?)),
        })
    }

    fn expression(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        let rendered = self.expression_inner(id, depth);
        // The census (see [`Emitted::host_gaps`]) records a refusal and carries
        // on, so ONE emit answers "what does this program still need" instead
        // of answering with its first sentence. Only here: an expression
        // position accepts `unimplemented!()`, which types as anything.
        match rendered {
            Err(error) if self.census => {
                self.host_gaps.insert(census_entry(&error));
                Ok("unimplemented!()".to_string())
            }
            other => other,
        }
    }

    fn expression_inner(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        // B105's hoist: this expression was evaluated once into a temp ahead of
        // the write, and both walks of the place name that temp.
        if let Some(name) = self.hoisted.get(&id) {
            return Ok(name.clone());
        }
        let span = self.span_of(id);
        // A `const` expression's COMPUTED value replaces the whole subtree
        // (const-eval.md §1), exactly as the JS emitter serializes it in place:
        // `const asset::read("server-head.html")` is the file's text at build
        // time, and the call itself — a compile-time-only channel — has no
        // runtime body on either backend.
        if let Some(value) = self.program.const_results.get(&id).cloned() {
            // The const expression's own type where it records one, else the
            // POSITION's (`let folded = const 1 + 2 * 3;` records nothing on
            // the `const` node, and the binding's `i32` is the answer).
            let type_id = self.type_of(id).or(self.expected_type);
            return self.const_value(&value, type_id, span);
        }
        let Some(expr) = self.program.entity_map.get(&id).cloned() else {
            return Ok("()".to_string());
        };
        let rendered = match expr {
            Expr::Bool(value) => value.to_string(),
            Expr::Void | Expr::Null => "()".to_string(),
            Expr::Number(whole, fraction, suffix) => {
                self.number_literal(id, whole, fraction, suffix, span)?
            }
            Expr::String(text) => format!("vilan_rt::str_new({})", rust_string(text)),
            Expr::Key(steps) => self.key_literal(id, &steps, depth, span)?,
            // debugging.md S0: a `[track_caller]` call's location argument, a
            // `Copy` handle over a `&'static str`.
            Expr::CallerLocation(anchor) => format!(
                "vilan_rt::Location({})",
                rust_literal(&self.program.site_location(anchor))
            ),
            // F100: a triple-quoted string is RAW (no escape is interpreted)
            // and trimmed to its content by spec §2's rule — the value the JS
            // emitter writes, written here as a Rust literal of that value.
            Expr::MultilineString(text) => format!(
                "vilan_rt::str_new({})",
                rust_literal(&vilan_core::util::trim_multiline_string(text).unwrap_or_default())
            ),
            Expr::TupleComprehension(bindings, body) => {
                self.tuple_comprehension(&bindings, body, depth, span)?
            }
            // F100: `arr.len()` of a fixed array is its type's length. The
            // JS backend folds a pure subject to the constant and reads a
            // call's or a subscript's `.length` in place, so the subject is
            // evaluated exactly when it is written; natively `len()` of the
            // `[T; n]` it renders as is both, the subject read in place.
            Expr::ArrayLen(subject, _) => {
                let subject =
                    self.expecting_nothing(|emitter| emitter.expression(subject, depth))?;
                format!("({subject}).len()")
            }
            // array-lengths.md §5.3: a length parameter read as a value is the
            // number this instance binds it to, a `usize`.
            Expr::LengthValue(length) => format!("{}usize", self.array_length_at(length, span)?),
            // F100: `[value; n]` evaluates the value ONCE and copies it into
            // each slot — the JS backend's `__repeat`, which fills a scalar and
            // clones an aggregate per slot.
            Expr::Repeat(value, length) => {
                let element = self
                    .type_of(id)
                    .or(self.expected_type)
                    .and_then(|type_id| self.resolve(type_id))
                    .and_then(|resolved| match resolved {
                        Type::Array(element, _) => Some(*element),
                        _ => None,
                    });
                let value = self.consumed_value_of_expecting(value, element, depth)?;
                let length_id = length;
                let length = self.array_length_at(length_id, span)?;
                // F122: past the threshold the slots are filled on the heap.
                if element.is_some_and(|element| self.array_lives_on_the_heap(element, length_id)) {
                    format!("vilan_rt::heap_repeat::<_, {length}>({value})")
                } else {
                    format!(
                        "{{ let __repeated = {value}; \
                         std::array::from_fn::<_, {length}, _>(|_| __repeated.clone()) }}"
                    )
                }
            }
            // B462: a tuple variant standing for a closure is its
            // eta-expansion, one per instantiation (the closure type the
            // analyzer recorded at the site).
            Expr::Local(_) if self.program.variant_coercions.contains_key(&id) => {
                self.variant_closure(id, span)?
            }
            // A bare variant — `None`, `Maybe::Nothing`, or one the context
            // pass synthesized as an argument (J6) — names the VARIANT, not a
            // place: `Expr::Local` of the variant's own declaration id. It is a
            // constructor with no payload, and takes its enum's arguments by
            // the constructor's rule (F76): the type recorded at THIS site,
            // else the position's. It passed none, so a generic user enum's
            // bare variant was refused as unbound under its own annotation.
            Expr::Local(binding)
                if matches!(
                    self.program.entity_map.get(&binding),
                    Some(Expr::EnumVariant(_, _))
                ) =>
            {
                let Some(Expr::EnumVariant(enum_id, index)) =
                    self.program.entity_map.get(&binding).cloned()
                else {
                    unreachable!("the guard just matched an enum variant");
                };
                let arguments = self.variant_arguments(id, enum_id, index, &[]);
                self.variant_path(enum_id, index, &arguments, span)?
            }
            // F35: a named FUNCTION in a value position — `map_each(source,
            // counted)` hands `counted` itself where a closure could stand.
            Expr::Local(binding) if self.program.functions.contains_key(&binding) => {
                self.function_value(binding, span)?
            }
            // B740: a read of an `Option`-flavoured hidden context parameter
            // where the bare value is wanted. The context pass records one only
            // where every entry handed `Some`, so the unwrap never panics.
            Expr::Local(binding) if self.program.context_unwrapped_reads.contains(&id) => {
                let name = self.binding_name(binding);
                format!("{name}.clone().expect(\"a covered context holds its value\")")
            }
            Expr::Local(binding) => self.read_module_binding_or_local(binding, span)?,
            Expr::Parameter(binding) => self.binding_name(binding),
            Expr::Variable(binding) => self.declaration(binding, depth)?,
            Expr::Block((statements, tail)) => {
                let mut body = String::new();
                self.emit_block(&statements, tail, &mut body, depth + 1)?;
                format!("{{\n{body}{}}}", Self::indent(depth))
            }
            Expr::Binary(op, left, right) => self.binary(id, op, left, right, depth, span)?,
            Expr::Unary(op, operand) => match op {
                '!' => format!("!({})", self.condition_value(operand, depth)?),
                '-' => format!("-({})", self.condition_value(operand, depth)?),
                other => {
                    return Err(unsupported(&format!("the unary operator `{other}`"), span));
                }
            },
            Expr::If(branch) => self.if_branch(&branch, depth)?,
            Expr::Match(subject, legs) => self.match_expr(subject, &legs, depth, span)?,
            Expr::For(condition, (statements, tail)) => {
                // B719: the head is rendered BEFORE the body, because a
                // condition that captures (`for next() is Some(let found)`)
                // is a `while let` whose bindings the body reads - the
                // `matches!` it had been bound nothing, and every read of
                // `found` below named a binding rustc had never seen (E0425).
                let (head, captured) = match condition {
                    Some(condition) => match self.capturing_condition(condition, depth)? {
                        Some((parts, captured)) => (format!("while {parts}"), captured),
                        None => (
                            format!("while {}", self.condition_value(condition, depth)?),
                            Vec::new(),
                        ),
                    },
                    None => ("loop".to_string(), Vec::new()),
                };
                let mut body = String::new();
                self.loop_jumps.push(None);
                let emitted = self.emit_block(&statements, tail, &mut body, depth + 1);
                self.loop_jumps.pop();
                self.release_captures(&captured);
                emitted?;
                let pad = Self::indent(depth);
                format!("{head} {{\n{body}{pad}}}")
            }
            Expr::ForEach(iterable, item, (statements, tail)) => {
                // F118: a tuple is walked unrolled, and its jumps are labelled.
                let family = self
                    .settled_value_type(iterable)
                    .and_then(|type_id| self.tuple_family(type_id))
                    .or_else(|| self.tuple_reader_family(iterable));
                match family {
                    Some(family) => {
                        self.for_each_tuple(iterable, family, item, &statements, tail, depth)?
                    }
                    None => {
                        self.loop_jumps.push(None);
                        let emitted =
                            self.for_each(id, iterable, item, &statements, tail, depth, span);
                        self.loop_jumps.pop();
                        emitted?
                    }
                }
            }
            Expr::Jump(keyword) => match (keyword, self.loop_jumps.last()) {
                ("break", Some(Some((walk, _)))) => format!("break {walk}"),
                ("continue", Some(Some((_, slot)))) => format!("break {slot}"),
                ("break", _) => "break".to_string(),
                ("continue", _) => "continue".to_string(),
                (other, _) => return Err(unsupported(&format!("`jump {other}`"), span)),
            },
            Expr::FunctionReturn(value) => match value {
                Some(value) if self.current_returns_view => {
                    format!("return {}", self.expression(value, depth)?)
                }
                Some(value) => {
                    self.expects_async_value = self.returns_an_async_closure;
                    let saved_expected =
                        std::mem::replace(&mut self.expected_type, self.current_return_type);
                    let expecting = self.expected_type;
                    let rendered = self.consumed_value_of_expecting(value, expecting, depth);
                    self.expected_type = saved_expected;
                    self.expects_async_value = false;
                    format!("return {}", rendered?)
                }
                None => "return".to_string(),
            },
            Expr::Assignment(target, value) => self.assignment(target, value, depth, span)?,
            Expr::Field(subject, _, index) => {
                if let Some(read) = self.shared_view_field_read(id, depth)? {
                    return Ok(read);
                }
                let subject_text = self.expression(subject, depth)?;
                let field = self.field_name(subject, index, span)?;
                format!("{subject_text}.{field}")
            }
            // B711 S1b: `s[k]` — the field chain through a literal, the field
            // borrowed through a held key's access (R11).
            Expr::Index(subject, index) if self.program.key_subscripts.contains(&id) => {
                if let Some(read) = self.shared_view_field_read(id, depth)? {
                    return Ok(read);
                }
                let subject_text = self.expression(subject, depth)?;
                self.key_subscript_read(&subject_text, index, depth, span)?
            }
            Expr::Index(subject, index) => {
                if let Some(read) = self.shared_view_field_read(id, depth)? {
                    return Ok(read);
                }
                let subject_text = self.expression(subject, depth)?;
                // An index is an index, whatever the surrounding position
                // expects: `xs[1] = xs[1] + 2` on a `List<u53>` expects `u53`
                // of the VALUE, and a literal subscript that inherited it came
                // out `1u64`.
                let index_text =
                    self.expecting_nothing(|emitter| emitter.expression(index, depth))?;
                // debugging.md S0: the checked read, so an out-of-bounds
                // subscript panics in vilan's words at its vilan site.
                let location = self.subscript_location(id, depth)?;
                format!("(*({subject_text}).vilan_at(({index_text}) as usize, {location}))")
            }
            Expr::List(elements) => {
                // An element's position declares the list's ELEMENT type, not
                // the list's — `mut xs: List<u32> = [0]` needs `0u32`.
                let element_type = self
                    .type_of(id)
                    .or(self.expected_type)
                    .and_then(|type_id| self.resolve(type_id))
                    .and_then(|resolved| match resolved {
                        Type::Struct(_, arguments) => arguments.first().copied(),
                        Type::Array(element, _) => Some(*element),
                        _ => None,
                    });
                let mut parts = Vec::new();
                for element in &elements {
                    parts.push(self.consumed_value_of_expecting(*element, element_type, depth)?);
                }
                // A literal a fixed-array position directs (`mut buf: [i32; 3] =
                // [1, 2, 3]`) is the `[T; n]` that position renders as.
                let fixed = self
                    .type_of(id)
                    .or(self.expected_type)
                    .and_then(|type_id| self.resolve(type_id))
                    .and_then(|resolved| match resolved {
                        Type::Array(element, length) => Some((*element, *length)),
                        _ => None,
                    });
                if let Some((element, _)) = fixed {
                    // A literal's length is its count — also where the position's
                    // length is a parameter this instance reads through another
                    // call's signature (`fixed == [1, 2, 3]` lowers to an `eq`
                    // whose `b: [T; N]` is the impl's).
                    let length = elements.len();
                    // F122: a literal past the threshold is built on the heap.
                    if self.heap_array_at(element, length) {
                        format!(
                            "vilan_rt::HeapArray::<_, {length}>::from_vec(vec![{}])",
                            parts.join(", ")
                        )
                    } else {
                        format!("[{}]", parts.join(", "))
                    }
                } else {
                    format!("vec![{}]", parts.join(", "))
                }
            }
            Expr::Tuple(elements) => {
                if elements
                    .iter()
                    .any(|element| self.program.spread_elements.contains(element))
                {
                    return self.spread_tuple(id, &elements, depth, span);
                }
                // F132: each element's position is its SLOT's type — `([5, 6,
                // 7], true)` against `([i32; 3], bool)` builds the array its
                // first slot declares. The whole tuple's type had been handed
                // to every element, so a fixed-array slot met a literal that
                // rendered `vec![..]`. A literal matched by name (B569 §4.1)
                // stores written element `layout[slot]` at `slot`.
                let layout = self
                    .program
                    .tuple_literal_layouts
                    .get(&id)
                    .filter(|layout| layout.len() == elements.len())
                    .cloned();
                let slot_types = self
                    .type_of(id)
                    .or(self.expected_type)
                    .and_then(|type_id| self.resolve(type_id))
                    .and_then(|resolved| match resolved {
                        Type::Tuple(slots, _) if slots.len() == elements.len() => {
                            Some(slots.clone())
                        }
                        _ => None,
                    });
                let mut parts = Vec::new();
                for (written, element) in elements.iter().enumerate() {
                    let slot = layout.as_ref().map_or(Some(written), |layout| {
                        layout.iter().position(|stored| *stored == written)
                    });
                    let expecting = match &slot_types {
                        Some(slots) => slot.and_then(|slot| slots.get(slot).copied()),
                        None => self.expected_type,
                    };
                    parts.push(self.consumed_value_of_expecting(*element, expecting, depth)?);
                }
                // B569 §4.1: a literal matched by name stores its entries in
                // its type's order and evaluates them as WRITTEN — each bound
                // in written order, the tuple built from the bindings.
                if let Some(layout) = layout {
                    let mut block = String::from("{ ");
                    for (index, part) in parts.iter().enumerate() {
                        let _ = write!(block, "let __entry{index} = {part}; ");
                    }
                    let stored: Vec<String> = layout
                        .iter()
                        .map(|index| format!("__entry{index}"))
                        .collect();
                    let _ = write!(block, "({},) }}", stored.join(", "));
                    return Ok(block);
                }
                // F94: the EMPTY pack — `pack()` against a spread parameter —
                // is the unit, which `(,)` does not spell.
                if parts.is_empty() {
                    "()".to_string()
                } else {
                    format!("({},)", parts.join(", "))
                }
            }
            Expr::TupleIndex(subject, offset, width) => {
                let Some(path) = self.tuple_slot_path(id, offset, width) else {
                    return Err(unsupported("a multi-slot tuple element", span));
                };
                if let Some(read) = self.shared_view_field_read(id, depth)? {
                    return Ok(read);
                }
                format!("{}{path}", self.expression(subject, depth)?)
            }
            Expr::StructInitializer(named, fields) => {
                let pairs: Vec<(usize, Id)> = fields
                    .iter()
                    .map(|(index, value)| (*index, *value))
                    .collect();
                // The initializer's own id carries the STRUCT it builds AND the
                // arguments it builds it at; the id in the node is the name it
                // was written under, which the JS emitter ignores because an
                // array needs no declaration. Here it is the declaration or
                // nothing, so the type is the answer and the written name is the
                // fallback.
                let struct_id = self
                    .type_of(id)
                    .or(self.expected_type)
                    .and_then(|type_id| self.resolve(type_id))
                    .and_then(|resolved| match resolved {
                        Type::Struct(struct_id, _) => Some(*struct_id),
                        _ => None,
                    })
                    .filter(|struct_id| self.program.structs.contains_key(struct_id))
                    .unwrap_or(named);
                let arguments = self.struct_arguments_at(id, struct_id);
                self.struct_literal(struct_id, &arguments, &pairs, depth, span)?
            }
            Expr::Reference(operand, mutable) => {
                if mutable && self.names_a_mutable_loan(operand) {
                    // F35: a `&mut` the source wrote over a binding that is
                    // ALREADY a `&mut` loan — `fill(&mut list)` inside
                    // `edit(|&mut list| ..)` — reborrows it, as an argument the
                    // source did not spell does (`&mut &mut T` is a type rustc
                    // takes only from a `mut` binding, and it is not the
                    // parameter's type either way).
                    format!("&mut *{}", self.mutable_place(operand, depth)?)
                } else if mutable {
                    // A `&mut` the source wrote names a place the holder will
                    // WRITE, so a cell-resident binding reaches its cell — see
                    // [`Emitter::mutable_place`].
                    format!("&mut {}", self.mutable_place(operand, depth)?)
                } else {
                    format!("&{}", self.expression(operand, depth)?)
                }
            }
            // F81: `*if c { &a } else { &b }` — the spelled copy of a view a
            // branch chooses. The branches' tails are value positions here, so
            // each leaf is already its copy, and the `*` has nothing to cross.
            // F88: a block's tail is the same position (`*{ &m }`).
            Expr::Dereference(operand) if self.yields_through_value_tails(operand) => {
                self.expression(operand, depth)?
            }
            // F128: `*length` over a binding that is a VALUE natively — a
            // by-value parameter (`filter`'s `|T| bool` hands the element
            // over by value), a local initialized with a value — reads the
            // value: the JS backend's `*` on a value is the value itself, and
            // `(*length)` was rustc's E0614.
            Expr::Dereference(operand) if self.dereferences_a_value(operand) => {
                self.expression(operand, depth)?
            }
            Expr::Dereference(operand) => format!("(*{})", self.expression(operand, depth)?),
            Expr::Call(call_id) => self.call(id, call_id, depth, span)?,
            Expr::Async(spawned) => self.async_spawn(id, spawned, depth, span)?,
            Expr::Await(awaited) => self.await_of(awaited, depth)?,
            // An ascription (B571) is its value: the type was checked, and a
            // coercion it asked for is recorded at the value's own id.
            Expr::Ascribe(inner) => {
                let value = self.expression(inner, depth)?;
                self.ascription(id, inner, value, span)?
            }
            Expr::Closure(closure_id) => self.closure(closure_id, depth, span)?,
            Expr::Is(subject, pattern) => self.is_test(subject, &pattern, depth, span)?,
            // A destructuring `let` — `let (name, value) = pair;`. The pattern
            // renderer is `match`'s: a destructure's pattern is IRREFUTABLE by
            // construction (spec §3.10 — a refutable one is a `match` or an
            // `is` test), so there is nothing to test and nothing to fall
            // through to, which is exactly what makes a `let` pattern legal
            // Rust too. `std::http`'s response loop is the customer:
            // `for header in response.headers { let (name, value) = header; .. }`.
            Expr::Destructure(subject, pattern) => {
                let subject_type = self.settled_value_type(subject);
                let bound = self.pattern(&pattern, subject_type, span)?;
                // A destructure CONSUMES what it binds, so a destructure of a
                // PLACE is a copy by rule 1 and has to be written as one:
                // `clone_sites` does not mark the read (on the JS backend the
                // pattern reads the elements out of the array and moves
                // nothing), and two destructures of the same binding were a
                // use-after-move. `copy_a_consumed_place_read` is the rule a
                // by-value ARGUMENT takes, so there is one of it — and it knows
                // not to copy a binding that holds a view.
                let value = self.expression(subject, depth)?;
                let value = if self.is_a_view_call(subject) {
                    // F113: a `borrows` call's value is a reference, and the
                    // pattern binds out of its pointee.
                    self.copy_a_pattern_subject(subject, value)
                } else {
                    self.copy_a_consumed_place_read(subject, value)
                };
                format!("let {bound} = {value}")
            }
            // The variant's declaration itself: the constructor's rule, as
            // for the bare variant above.
            Expr::EnumVariant(enum_id, index) => {
                let arguments = self.variant_arguments(id, enum_id, index, &[]);
                self.variant_path(enum_id, index, &arguments, span)?
            }
            Expr::TryAssert(receiver) => self.try_assert(id, receiver, depth, span)?,
            // F34: `a?.b` and an expression-lifting region over `Option` and
            // `Result` (`proposal/try-and-lift.md` §3, `expression-lifting.md`
            // §4). A user `Lift` container's trait path stays refused by name.
            Expr::Lift(subject, binder, continuation) => {
                self.std_lift(id, subject, binder, continuation, depth, span)?
            }
            Expr::LiftRegion(steps, body) => self.std_lift_region(id, &steps, body, depth, span)?,
            Expr::Function(_)
            | Expr::Struct(_)
            | Expr::Enum(_)
            | Expr::Trait(_)
            | Expr::Impl(_)
            | Expr::Module(_)
            | Expr::ExternalFunction(_) => String::new(),
            Expr::Error => return Err(unsupported("an expression that did not analyze", span)),
            other => {
                return Err(unsupported(
                    &format!("the expression form {}", form_name(&other)),
                    span,
                ));
            }
        };
        Ok(rendered)
    }

    /// [`Self::value_of`] under a declared expectation — the type the position
    /// being filled asks for, which is how a generic constructor whose own site
    /// records an open type finds its arguments.
    fn value_of_expecting(
        &mut self,
        id: Id,
        expecting: Option<TypeId>,
        depth: usize,
    ) -> Result<String, Error> {
        self.value_of_expecting_in(id, expecting, depth, false)
    }

    /// [`Self::value_of_expecting`], and — when `consuming` — rule 1's copy of
    /// a consumed place read, taken BEFORE a `dyn` erasure wraps the value, so
    /// the object is built around the copy rather than copied after it (see
    /// [`Self::consumed_value_of_expecting`]).
    fn value_of_expecting_in(
        &mut self,
        id: Id,
        expecting: Option<TypeId>,
        depth: usize,
        consuming: bool,
    ) -> Result<String, Error> {
        // B743: a future-answering closure VALUE at a position that does not
        // take one floats ([`Self::floating_adapter`]), and a synchronous one
        // at a position that does is lifted ([`Self::lifting_adapter`]). Read
        // before the value is rendered, since a literal inside it consumes
        // the flag.
        let floats = !self.expects_async_value && self.answers_a_floating_future(id);
        let lifts = self.expects_async_value && self.is_a_synchronous_closure_value(id);
        let saved = std::mem::replace(&mut self.expected_type, expecting);
        let rendered = self.value_of_unerased(id, depth).and_then(|text| {
            if floats {
                return self.floating_adapter(id, text);
            }
            if lifts {
                return self.lifting_adapter(id, text);
            }
            let text = if consuming && !self.is_natively_copy(id) {
                self.copy_a_consumed_place_read(id, text)
            } else {
                text
            };
            self.erase_into_object(id, text)
        });
        self.expected_type = saved;
        let rendered = rendered?;
        // F18 slice 2: a value landing in an `any` position is WRAPPED. On the
        // JS backend there is nothing to do — every value is already a JS
        // value — so the conversion has no counterpart there and lives at the
        // one seam that knows both the position's type and the value's.
        // Already-`any` values pass through, which is what makes a bind list
        // read out of another one idempotent.
        if matches!(
            expecting.and_then(|type_id| self.resolve(type_id)),
            Some(Type::Any)
        ) && !matches!(
            self.type_of(id).and_then(|type_id| self.resolve(type_id)),
            Some(Type::Any)
        ) {
            // The wrap CONSUMES what it is given (`Any::from` takes the value),
            // and `clone_sites` marks nothing here — on the JS backend there is
            // no conversion at all — so rule 1's copy is owed at this read the
            // way it is owed at any other consuming position. Without it,
            // `run([username, hashed])` moved `username` out of a binding the
            // next line still reads.
            let rendered = self.copy_a_consumed_place_read(id, rendered);
            return Ok(format!("vilan_rt::Any::from({rendered})"));
        }
        // B721: the same wrap STRUCTURALLY — a typed `List<str>` value at a
        // `List<any>` position converts element-wise (and an `Option<str>` at
        // `Option<any>` payload-wise). A literal never gets here with work to
        // do: its elements met the element position above and were wrapped one
        // by one, so its own type already reads `any` where the position does.
        if let (Some(position), Some(value)) = (expecting, self.type_of(id))
            && self.mentions_any(position)
        {
            let binder = format!("__any_{}", id.0);
            if let Some(conversion) = self.conversion_into_any(value, position, &binder, 0) {
                // The conversion consumes the value, so rule 1's copy is owed
                // here as at the scalar wrap; what it answers is a FRESH value,
                // written as a block [`Self::copy_a_consumed_place_read`] knows
                // not to copy a second time.
                let rendered = self.copy_a_consumed_place_read(id, rendered);
                return Ok(format!(
                    "{{ let {binder} = {rendered}; {} }}",
                    conversion.replace("{value}", &binder)
                ));
            }
        }
        Ok(rendered)
    }

    /// B743: whether `id` is a closure VALUE that answers a future natively —
    /// a read of a binding or parameter the analyzer records as async (J2's
    /// `async_values`, declared or ADOPTED; or one this instance adapts, F22),
    /// a read of an `async |T| U` field, or a call to a function declared to
    /// return one — and answers `void`, so that a position which does not
    /// await it floats it (see [`Self::floating_adapter`]).
    ///
    /// These are exactly the channels through which the JS backend AWAITS a
    /// call (`async_infer`'s `value_async_in`); a closure literal is not here,
    /// because [`Self::closure`] decides its own form from the same flag.
    fn answers_a_floating_future(&self, id: Id) -> bool {
        let answers_a_future = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) => {
                self.program.async_values.contains(binding)
                    || self.current_adapted_bits.contains(binding)
            }
            Some(Expr::Field(_, struct_id, index)) => {
                self.program.async_fields.contains(&(*struct_id, *index))
            }
            Some(Expr::Call(call_id)) => {
                self.program
                    .function_calls
                    .get(call_id)
                    .is_some_and(|call| {
                        matches!(
                            self.program.entity_map.get(&call.subject_id),
                            Some(Expr::Local(target))
                                if self.program.async_returning.contains(target)
                        )
                    })
            }
            _ => false,
        };
        answers_a_future
            && self
                .forwardable_closure(id)
                .is_some_and(|(_, returns)| matches!(self.resolve(returns), Some(Type::Void)))
    }

    /// B743: a future-answering closure value handed to a position that does
    /// not await it — a parameter declared `|T| void`, a plain field, a list,
    /// anything outside the channels [`Self::answers_a_floating_future`]
    /// names — becomes the closure that position's type says, one that STARTS
    /// the body and lets it float.
    ///
    /// This is what the JS backend does with the same value: a call that is
    /// not awaited runs the `async` function up to its first suspension and
    /// drops the promise, so the rest of the body runs later, on its own. The
    /// executor's `spawn` polls eagerly, so the body runs to the same first
    /// suspension before the call returns, and an unhandled failure reports
    /// through the unobserved-task path, which is node's for a rejected
    /// floating promise. It is the same form a floating closure LITERAL takes
    /// ([`Self::closure`]), applied to a value whose form was already chosen.
    fn floating_adapter(&mut self, id: Id, value: String) -> Result<String, Error> {
        let span = self.span_of(id);
        let Some((parameters, _)) = self.forwardable_closure(id) else {
            return Err(unsupported(
                "a floating closure value of no closure type",
                span,
            ));
        };
        let (typed, names, signature) = self.forwarding_parameters(&parameters, span)?;
        let origin = rust_string(self.current_origin.unwrap_or("a floating handler"));
        Ok(format!(
            "{{ let floated = ({value}).clone(); std::rc::Rc::new(move |{typed}| {{ \
             vilan_rt::executor::spawn((floated)({names}), {origin}); }}) \
             as std::rc::Rc<dyn Fn({signature}) -> ()> }}"
        ))
    }

    /// B743: whether `id` reads a closure VALUE in its synchronous form — a
    /// binding, parameter or field the analyzer does not record as async (the
    /// complement of [`Self::answers_a_floating_future`]'s channels) — whose
    /// parameters a forwarding closure can take ([`Self::forwardable_closure`]).
    /// A literal is not here: [`Self::closure`] wraps its own body.
    fn is_a_synchronous_closure_value(&self, id: Id) -> bool {
        let synchronous = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) => {
                (self.program.variables.contains_key(binding)
                    || self.program.parameters.contains_key(binding))
                    && !self.program.async_values.contains(binding)
                    && !self.current_adapted_bits.contains(binding)
            }
            Some(Expr::Field(_, struct_id, index)) => {
                !self.program.async_fields.contains(&(*struct_id, *index))
            }
            _ => false,
        };
        synchronous && self.forwardable_closure(id).is_some()
    }

    /// The parameter and return types of the closure value `id` when a
    /// closure that FORWARDS to it can be written: no `context` clause (whose
    /// hidden parameters the forwarder would have to name) and no view
    /// parameter (a loan cannot be handed to a body that outlives the call).
    fn forwardable_closure(&self, id: Id) -> Option<(Vec<TypeId>, TypeId)> {
        match self.type_of(id).and_then(|type_id| self.resolve(type_id)) {
            Some(Type::Closure(parameters, returns, contexts, modes))
                if contexts.is_empty()
                    && modes
                        .iter()
                        .all(|mode| self.program.parameter_mode(*mode).view().is_none()) =>
            {
                Some((parameters.clone(), *returns))
            }
            _ => None,
        }
    }

    /// The typed parameter list of a forwarding closure over `parameters`,
    /// the names it forwards, and the parameter half of its `dyn Fn` type.
    fn forwarding_parameters(
        &mut self,
        parameters: &[TypeId],
        span: Span,
    ) -> Result<(String, String, String), Error> {
        let mut typed = Vec::with_capacity(parameters.len());
        let mut signature = Vec::with_capacity(parameters.len());
        let mut names = Vec::with_capacity(parameters.len());
        for (position, parameter) in parameters.iter().enumerate() {
            let rendered = self.rust_type(*parameter, span)?;
            let name = format!("forwarded_{position}");
            typed.push(format!("{name}: {rendered}"));
            signature.push(rendered);
            names.push(name);
        }
        Ok((typed.join(", "), names.join(", "), signature.join(", ")))
    }

    /// B743: a synchronous closure value handed to a position that takes a
    /// future-answering one — a parameter declared `async |T| U`, an adapted
    /// one, an async field, a binding the analyzer records as async — becomes
    /// a closure that runs it at the call and answers a ready future.
    ///
    /// The JS backend awaits whatever the call answered, so the body runs at
    /// the call there too, and the await's own turn is the `yield_now` every
    /// awaited call site already carries natively. The mirror of
    /// [`Self::floating_adapter`], and of the wrap [`Self::closure`] gives a
    /// synchronous LITERAL at the same position.
    fn lifting_adapter(&mut self, id: Id, value: String) -> Result<String, Error> {
        let span = self.span_of(id);
        let Some((parameters, returns)) = self.forwardable_closure(id) else {
            return Err(unsupported(
                "a lifted closure value of no closure type",
                span,
            ));
        };
        let (typed, names, signature) = self.forwarding_parameters(&parameters, span)?;
        let returned = self.rust_type(returns, span)?;
        Ok(format!(
            "{{ let lifted = ({value}).clone(); std::rc::Rc::new(move |{typed}| {{ \
             let answered = (lifted)({names}); \
             vilan_rt::executor::pin_future(async move {{ answered }}) }}) \
             as std::rc::Rc<dyn Fn({signature}) -> vilan_rt::executor::Boxed<{returned}>> }}"
        ))
    }

    /// B721: the Rust that turns a value of type `value` into one of type
    /// `position`, where `position` holds `any` at some depth the value holds
    /// a typed value — `None` when the two already agree (or the shapes are
    /// ones this conversion does not reach, which rustc then names as it did
    /// before). The template's `{value}` is the value being converted.
    ///
    /// `List` and `Option` are the two containers a bind list is built of
    /// (`Any` itself has no list variant, so a list INSIDE an `any` is not a
    /// value either backend binds); each element is converted by the same
    /// `Any::from` the scalar wrap uses, which also flattens an `Option` to
    /// its payload or NULL (M165).
    fn conversion_into_any(
        &self,
        value: TypeId,
        position: TypeId,
        binder: &str,
        nesting: usize,
    ) -> Option<String> {
        let _guard = vilan_core::util::RecursionGuard::enter()?;
        let value_type = self.resolve(value)?.clone();
        let position_type = self.resolve(position)?.clone();
        match (&value_type, &position_type) {
            (Type::Any, _) => None,
            (_, Type::Any) => Some("vilan_rt::Any::from({value})".to_string()),
            (
                Type::Struct(value_id, value_arguments),
                Type::Struct(position_id, position_arguments),
            ) if value_id == position_id
                && self.container_name(Some(*value_id), None) == Some("List") =>
            {
                let (Some(value_element), Some(position_element)) =
                    (value_arguments.first(), position_arguments.first())
                else {
                    return None;
                };
                let element = format!("{binder}_{nesting}");
                let inner = self.conversion_into_any(
                    *value_element,
                    *position_element,
                    binder,
                    nesting + 1,
                )?;
                Some(format!(
                    "{{value}}.into_iter().map(|{element}| {}).collect::<Vec<_>>()",
                    inner.replace("{value}", &element)
                ))
            }
            (
                Type::Enum(value_id, value_arguments),
                Type::Enum(position_id, position_arguments),
            ) if value_id == position_id
                && self.container_name(None, Some(*value_id)) == Some("Option") =>
            {
                let (Some(value_payload), Some(position_payload)) =
                    (value_arguments.first(), position_arguments.first())
                else {
                    return None;
                };
                let element = format!("{binder}_{nesting}");
                let inner = self.conversion_into_any(
                    *value_payload,
                    *position_payload,
                    binder,
                    nesting + 1,
                )?;
                Some(format!(
                    "{{value}}.map(|{element}| {})",
                    inner.replace("{value}", &element)
                ))
            }
            _ => None,
        }
    }

    /// The name of an external struct or of an enum — `List`, `Option` —
    /// which the containers [`Self::conversion_into_any`] walks are known by.
    fn container_name(&self, struct_id: Option<Id>, enum_id: Option<Id>) -> Option<&'src str> {
        if let Some(struct_id) = struct_id {
            return self
                .program
                .structs
                .get(&struct_id)
                .filter(|declaration| declaration.external)
                .map(|declaration| declaration.name);
        }
        self.program
            .enums
            .get(&enum_id?)
            .map(|declaration| declaration.name)
    }

    /// An expression in a VALUE position — rule 1's copy applied where the
    /// analyzer already decided one is owed. `clone_sites` is the JS emitter's
    /// own `__clone` decision, read here so the two backends copy in exactly
    /// the same places rather than in two opinions of the same places.
    fn value_of(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        let text = self.value_of_unerased(id, depth)?;
        self.erase_into_object(id, text)
    }

    /// A124 R3: a concrete value landing in a `dyn`-typed position becomes the
    /// object here — AFTER every copy the position owes has been applied to
    /// the value, so what the pointer takes is the copy rather than a moved
    /// original (the JS emitter builds its pair at the same point for the same
    /// reason). The `Rc<Concrete>` coerces to `Rc<dyn ObjectX>` at
    /// `Dyn::new`'s argument, which is the whole erasure.
    fn erase_into_object(&mut self, id: Id, text: String) -> Result<String, Error> {
        // B430: the JS emitter re-builds a tuple erased element-wise by
        // projection; this backend refuses it by name until it does too.
        if self.program.dyn_tuple_coercions.contains_key(&id) {
            return Err(unsupported(
                "a tuple value erased element-wise into a tuple of trait objects",
                self.span_of(id),
            ));
        }
        let Some((subject, trait_id, arguments)) = self.program.dyn_coercions.get(&id).cloned()
        else {
            return Ok(text);
        };
        // B605: an argument erased into its parameter's object type names
        // the trait's arguments in the CALLEE's binders; the call closes them.
        let arguments = match self.erasing_argument.take() {
            Some((argument, binding)) if argument == id => {
                let entries = self.resolved_entries(&binding);
                arguments
                    .iter()
                    .map(|argument| self.substituted(*argument, &entries))
                    .collect()
            }
            other => {
                self.erasing_argument = other;
                arguments
            }
        };
        // B412: a site erasing a generic parameter may be instantiated at an
        // OBJECT, which is already the erased value — no second pointer.
        if matches!(
            self.type_entry(&self.concrete(subject)),
            Some(Type::Dyn(..))
        ) {
            return Ok(text);
        }
        let span = self.span_of(id);
        let object = self.ensure_object_impl(subject, trait_id, &arguments, span)?;
        Ok(format!(
            "vilan_rt::Dyn::<dyn {object}>::new(std::rc::Rc::new({text}))"
        ))
    }

    fn value_of_unerased(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        // B571: an ascription in a value position hands its VALUE there — the
        // copy rule 1 owes and the erasure it asked for both belong to the
        // value (the analyzer keys them there), and the ascription's own
        // position erases after, in `value_of`.
        if let Some(&Expr::Ascribe(inner)) = self.program.entity_map.get(&id) {
            let value = self.value_of(inner, depth)?;
            return self.ascription(id, inner, value, self.span_of(id));
        }
        // B109: a `&place` and a `borrows` CALL are leaves that name storage
        // without being places, and in a VALUE position both are read THROUGH —
        // which is rule 1's copy. `element-clones.vl` states the claim in its
        // own comment ("read through the view and the three spellings are
        // indistinguishable") and is the pin: `fun reference_of(holder:
        // &Holder): List<i32> { &holder.items }` emitted `&holder.items` against
        // a signature promising a value.
        if !self.current_returns_view && !self.declaring_a_view && self.reads_through_a_view(id) {
            return self.view_leaf_read(id, depth);
        }
        let text = self.expression(id, depth)?;
        // F62: a field read through a `Shared` view is already a copy out of
        // the cell's scoped borrow, so rule 1's copy has been taken — and so
        // is a read of a BOXED binding, whose `get()` hands back a copy of the
        // cell's value (F103: a second `.clone()` copied it twice).
        if self.reads_through_a_shared_view(id) || self.boxed_root(id).is_some() {
            return Ok(text);
        }
        if self.copy_applies(self.program.clone_sites.get(&id)) {
            return Ok(format!("({text}).clone()"));
        }
        // F16 / the probe's R-1, from the other side: a closure value is a
        // COUNTED handle, so handing one on is a retain. JavaScript hides this
        // because a function value is a reference and using it twice costs
        // nothing; natively the second use is a use-after-move unless the
        // handle is bumped. The analyzer's `clone_sites` does not cover it —
        // rule 1 is about aggregates, and a closure is not one.
        if self.reads_a_closure_binding(id) {
            return Ok(format!("({text}).clone()"));
        }
        // J6, the same rule for the executor's HANDLES. A `Task`, a `Nursery`,
        // a `CancelSignal` and a `TimerHandle` are counted handles, and a copy
        // of one is the same task/nursery/timer — which is why `clone_sites`
        // never marks a read of one: on the JS backend a handle is a class
        // instance and `__clone` passes it through untouched, so no copy is
        // owed there. Natively the second read is a use-after-move unless the
        // count is bumped.
        if self.reads_a_handle_binding(id) {
            return Ok(format!("({text}).clone()"));
        }
        // A LOANED parameter (`&T` / `&mut T` natively) read where a value is
        // wanted is rule 1's copy: `fun to_string(self): str { self }` hands
        // back a `str`, and `self` is a loan of one.
        if self.reads_a_loaned_parameter(id) {
            return Ok(format!("({text}).clone()"));
        }
        // F20: a read of an enclosing closure's CAPTURE, handed on by value.
        // See [`Emitter::closure_captures`] for why the copy is owed here and
        // not on the JS side.
        if self.reads_a_captured_binding(id) {
            return Ok(format!("({text}).clone()"));
        }
        Ok(text)
    }

    /// Whether a recorded copy decision fires AT THIS EMISSION — the JS
    /// emitter's `copy_applies`, read under this backend's substitution. A
    /// value whose type no instantiation can change always copies; a
    /// generic-dependent one does not when this instance binds one of its
    /// constraints to a RESOURCE (F56): the read is a move, the source is dead,
    /// and a copy is a second owner (R11, `docs/spec/memory.md`).
    fn copy_applies(&self, decision: Option<&CopyDecision>) -> bool {
        match decision {
            None => false,
            Some(CopyDecision::Always) => true,
            Some(CopyDecision::UnlessResource(constraint_ids)) => {
                !constraint_ids.iter().any(|constraint_id| {
                    self.current_substitution
                        .get(constraint_id)
                        .is_some_and(|bound| self.is_resource_type(*bound))
                })
            }
        }
    }

    /// Whether `type_id`, resolved under the active substitution, classifies
    /// as a resource (destruction.md §3). The analyzer answered the question
    /// for every type id it minted (`Program::resource_types`), and this
    /// backend mints none, so the concrete id is looked up directly.
    fn is_resource_type(&self, type_id: TypeId) -> bool {
        let concrete = self.concrete(type_id);
        self.program.resource_types.contains(&concrete)
    }

    /// Whether a pattern's SUBJECT names storage — a binding, or a field, a
    /// tuple slot or a subscript of one — so destructuring it would MOVE its
    /// payload out of a place (F20, F89). Rust binds a capture by value only
    /// from a value, and rule 1 makes every capture a copy, so the subject is
    /// copied first: `match names[0] { Some(let name) => .. }` over a
    /// `List<Option<str>>` was rustc's E0507 ("cannot move out of index of
    /// `Vec<..>`") until a subscript joined the binding and the field here,
    /// and std bound the element to a `let` first to get past it.
    ///
    /// A spine read through a `Shared` view is not one: it is already a copy
    /// out of the cell's scoped borrow ([`Self::shared_view_field_read`]).
    fn subject_is_a_place(&self, id: Id) -> bool {
        match self.program.entity_map.get(&id) {
            Some(Expr::Local(_) | Expr::Parameter(_)) => self.boxed_root(id).is_none(),
            Some(Expr::Field(..) | Expr::TupleIndex(..) | Expr::Index(..)) => {
                !self.reads_through_a_shared_view(id)
            }
            _ => false,
        }
    }

    /// F56: whether `id` reads a binding this frame OWNS whose type is a
    /// resource. Handing one on is a MOVE — the analyzer's move checker has
    /// already refused any later read — so a copy there is a second owner
    /// minted for nothing. A loan (`self` by reference, a view) is not owned
    /// and keeps whatever copy its position owes.
    fn moves_an_owned_resource(&self, id: Id) -> bool {
        let binding = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => *binding,
            _ => return false,
        };
        !self.reads_a_loaned_parameter(id)
            && !self.binding_holds_a_view(binding)
            && !self.reads_a_captured_binding(id)
            && self
                .type_of(id)
                .is_some_and(|type_id| self.is_resource_type(type_id))
    }

    /// B109: the VALUE of a [`Self::reads_through_a_view`] leaf — the place a
    /// `&place` names, or a `borrows` call's answer, copied out (rule 1).
    fn view_leaf_read(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        if let Some(&Expr::Reference(operand, _)) = self.program.entity_map.get(&id) {
            let operand_text = self.expression(operand, depth)?;
            return Ok(format!("({operand_text}).clone()"));
        }
        let text = self.expression(id, depth)?;
        Ok(format!("({text}).clone()"))
    }

    /// B749/B750: a condition (`if`, `else if`, a `for` loop's, a `match`
    /// guard) or a unary operand — a position that reads a VALUE, as an
    /// operator's operand does ([`Self::binary`] reads both through
    /// `value_of`). A `borrows` call answering `&bool` is a reference here,
    /// and `if flag(&holder)` was rustc E0308; it is read through, as on the
    /// JS backend. A view binding or `&place` there is the checker's refusal
    /// (spec §6.3), so every other condition renders unchanged.
    fn condition_value(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        if self.reads_through_a_view(id) {
            return self.view_leaf_read(id, depth);
        }
        self.expression(id, depth)
    }

    /// Whether `id` is a leaf that names STORAGE without being a place — a
    /// written `&place`, or a call to a `borrows` function. Both answer a
    /// reference natively and a value is what the position wants.
    fn reads_through_a_view(&self, id: Id) -> bool {
        matches!(
            self.program.entity_map.get(&id),
            Some(Expr::Reference(_, _))
        ) || self.is_a_view_call(id)
    }

    /// F154: whether a string `match` subject is a BARE binding this backend
    /// holds as a reference — a loaned parameter (a method's `self`), a `for e
    /// in &mut` element, a payload view, a view-holding `let` — so `&*` over it
    /// would stop at `&Rc<str>`. A subject already copied (rule 1's `.clone()`
    /// for a binding leg) is a value, and so is every other subject: their
    /// `&*` is unchanged.
    fn matches_a_string_through_a_loan(&self, subject: Id, subject_text: &str) -> bool {
        if subject_text.ends_with(".clone()") {
            return false;
        }
        match self.program.entity_map.get(&subject) {
            // B750: a written `&place` subject (`match &holder.kind { .. }`)
            // is a reference natively, as a loan is.
            Some(Expr::Reference(..)) => true,
            Some(Expr::Parameter(_)) => self.reads_a_loaned_parameter(subject),
            Some(Expr::Local(binding)) => {
                self.reads_a_loaned_parameter(subject)
                    || self.program.for_each_views.contains_key(binding)
                    || self.program.payload_view_captures.contains_key(binding)
                    || self.binding_holds_a_view(*binding)
            }
            _ => false,
        }
    }

    /// F128: whether `*operand` reads a binding this backend holds as a
    /// VALUE, not a reference — so the `*` has nothing to cross. A parameter
    /// received by value (a bare one other than `self`, `own`, a closure's
    /// `|T|` parameter), or a local whose initializer is a value: not a
    /// written `&`, a `borrows` call or another view binding, and not a
    /// `for e in &mut` element or a payload-view capture. Anything else keeps
    /// its `(*operand)`; a binding misread as a value fails rustc's build
    /// (a reference where a value goes), never the answer.
    fn dereferences_a_value(&self, operand: Id) -> bool {
        let binding = match self.program.entity_map.get(&operand) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => *binding,
            _ => return false,
        };
        // A boxed binding's read is its cell's `get()`, a value — and so is
        // a promoted view handle's (F124: `*b` over the root's cell).
        if self.boxed.contains(&binding) {
            return true;
        }
        if let Some(parameter) = self.program.parameters.get(&binding) {
            return !self
                .program
                .context_hidden_parameters
                .contains_key(&binding)
                && !(parameter.lazy && !self.program.lazy_eager_parameters.contains(&binding))
                && self.receiving_form(parameter) == Receiving::ByValue;
        }
        self.local_holds_a_value(binding)
    }

    /// [`Self::dereferences_a_value`]'s local half: a `let` whose initializer
    /// is a value, followed through a chain of bare locals (`let c = b;`).
    fn local_holds_a_value(&self, binding: Id) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        if self.program.for_each_views.contains_key(&binding)
            || self.program.payload_view_captures.contains_key(&binding)
            || self.borrowed_captures.contains(&binding)
        {
            return false;
        }
        let Some(initial) = self
            .program
            .variables
            .get(&binding)
            .and_then(|variable| variable.initial)
        else {
            // B722: a binding a destructure declares has no initializer of
            // its own, and its `let` copies the subject — `|(name, _)| *name
            // == key` read `(*name)`, rustc's E0614 on an `i32` and a `str`
            // compared with an `Rc<str>`.
            return self.destructured_bindings.contains(&binding);
        };
        // Only initializers that are values by their shape: a call may be a
        // `borrows` one reached through a method, a branch may choose a view
        // (F81), so those keep their `(*operand)`.
        match self.program.entity_map.get(&initial) {
            Some(Expr::Local(source)) | Some(Expr::Parameter(source)) => {
                match self.program.parameters.get(source) {
                    Some(parameter) => self.receiving_form(parameter) == Receiving::ByValue,
                    None => self.local_holds_a_value(*source),
                }
            }
            Some(
                Expr::Number(..)
                | Expr::Bool(_)
                | Expr::String(_)
                | Expr::MultilineString(_)
                | Expr::Binary(..)
                | Expr::Unary(..)
                | Expr::Dereference(_)
                | Expr::Field(..)
                | Expr::TupleIndex(..)
                | Expr::Index(..)
                | Expr::Tuple(_)
                | Expr::List(_)
                | Expr::Repeat(..)
                | Expr::ArrayLen(..)
                | Expr::LengthValue(_)
                | Expr::StructInitializer(..),
            ) => true,
            _ => false,
        }
    }

    /// Whether `id` is a call to a `borrows` function whose return is a view
    /// at the top (`&T` / `&mut T`, not a view wrapped in a payload) — so
    /// its Rust value is a REFERENCE to storage the callee's owner holds.
    fn is_a_view_call(&self, id: Id) -> bool {
        let Some(&Expr::Call(call_id)) = self.program.entity_map.get(&id) else {
            return false;
        };
        self.program
            .function_calls
            .get(&call_id)
            .and_then(|call| match self.program.entity_map.get(&call.subject_id) {
                Some(Expr::Local(target)) => self.program.functions.get(target),
                _ => None,
            })
            .is_some_and(|function| function.returns_view || function.returns_mut_view)
    }

    /// M199: a pattern subject read out of a `Shared` cell — the read, or a
    /// spine of fields and tuple slots over one — as a REFERENCE into the
    /// cell under its shared borrow: `&(*(cell).borrow()).value`. The `Ref`
    /// is the scrutinee's temporary, so it lives to the end of the `match` /
    /// `if let` / `matches!` that reads it. `None` for any other subject
    /// (a subscript in the spine, a `write()` view), which keeps its copy.
    fn borrowed_cell_subject(
        &mut self,
        subject: Id,
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let mut steps = Vec::new();
        let mut current = subject;
        loop {
            match self.program.entity_map.get(&current) {
                Some(&Expr::Field(inner, _, index)) => {
                    steps.push(Step::Field(inner, index));
                    current = inner;
                }
                Some(&Expr::TupleIndex(inner, offset, width)) => {
                    let Some(slot) = self.tuple_slot_path(current, offset, width) else {
                        return Ok(None);
                    };
                    steps.push(Step::Slot(slot));
                    current = inner;
                }
                _ => break,
            }
        }
        let Some((cell, false)) = self.shared_view_of(current) else {
            return Ok(None);
        };
        let handle = self.expecting_nothing(|emitter| emitter.expression(cell, depth))?;
        let path = self.spine_path(
            format!("(*({handle}).borrow())"),
            &steps,
            subject,
            (depth, "__index"),
            &mut String::new(),
            &mut 0,
        )?;
        Ok(Some(format!("&{path}")))
    }

    /// Whether these patterns bind the same under a REFERENCE subject as
    /// under a value one (Rust's default binding modes): no string literal,
    /// whose native pattern compares a `&str` against the subject it is
    /// handed ([`Self::pattern`]'s guards), and no `str`-backed variant,
    /// which is one.
    fn pattern_binds_through_a_reference(&self, patterns: &[ExprPattern]) -> bool {
        fn plain(emitter: &Emitter<'_, '_>, pattern: &ExprPattern) -> bool {
            match pattern {
                ExprPattern::Literal(id) => {
                    Emitter::string_pattern_text(emitter.program, *id).is_none()
                }
                ExprPattern::Variant(enum_id, _, payload) => {
                    emitter
                        .program
                        .enums
                        .get(enum_id)
                        .is_none_or(|declaration| declaration.backing != Some(Backing::Str))
                        && payload.iter().all(|inner| plain(emitter, inner))
                }
                ExprPattern::Tuple(elements) => {
                    elements.iter().all(|(inner, _)| plain(emitter, inner))
                }
                ExprPattern::Array(elements) => elements.iter().all(|inner| plain(emitter, inner)),
                ExprPattern::Binding(_) | ExprPattern::Wildcard => true,
            }
        }
        patterns.iter().all(|pattern| plain(self, pattern))
    }

    /// M199's census: one pattern subject, counted as a cell-read COPY or
    /// BORROW when it reads a `Shared` cell — a read, or a spine of fields,
    /// slots and subscripts over one — and its value is no native `Copy`.
    fn count_a_cell_read_subject(&mut self, subject: Id, borrowed: bool) {
        let mut current = subject;
        while let Some(
            &Expr::Field(inner, _, _) | &Expr::TupleIndex(inner, _, _) | &Expr::Index(inner, _),
        ) = self.program.entity_map.get(&current)
        {
            current = inner;
        }
        if !matches!(self.shared_view_of(current), Some((_, false))) {
            return;
        }
        if borrowed {
            self.cell_read_borrows += 1;
        } else if !self.is_natively_copy(subject) {
            self.cell_read_copies += 1;
        }
    }

    /// A pattern subject as the pattern consumes it: a copy where the subject
    /// names storage, so every capture binds a value (rule 1) rather than a
    /// reference under Rust's default binding modes (F20).
    ///
    /// Two shapes name storage: a PLACE ([`Self::subject_is_a_place`]) and a
    /// call to a `borrows` function (F113) — its value is a reference into
    /// the owner's storage, so `if cell.slot() is (let cells, let weight)`
    /// bound `weight: &mut i32` and `.. + weight` was rustc's E0277. The
    /// copy is the pointee's (`(*call).clone()`, F88's rule for a block's
    /// view), taken before the pattern reads it.
    fn copy_a_pattern_subject(&self, subject: Id, text: String) -> String {
        if self.subject_is_a_place(subject) {
            format!("({text}).clone()")
        } else if self.is_a_view_call(subject) {
            format!("(*{text}).clone()")
        } else {
            text
        }
    }

    /// Whether `id` reads a binding some enclosing closure captures.
    ///
    /// Every frame is consulted, not only the innermost: a closure nested two
    /// deep reads the OUTER one's capture through the inner one's, and both
    /// moves are the same move.
    fn reads_a_captured_binding(&self, id: Id) -> bool {
        if self.closure_captures.is_empty() {
            return false;
        }
        let binding = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => *binding,
            _ => return false,
        };
        self.closure_captures
            .iter()
            .any(|frame| frame.contains(&binding))
    }

    /// Whether `id` reads a parameter this emitter receives by reference —
    /// THROUGH a place spine, because a field of a loan is behind the same
    /// reference the loan is.
    ///
    /// `fun build(self): Response { Response { body: self.body, .. } }` is the
    /// shape (`std::http`'s builder): `self` arrives as `&Request` and
    /// `self.body` is a `str`, so reading it into the literal is a move out of a
    /// shared reference. `clone_sites` marks the copy where rule 1 needs one and
    /// ELIDES it at a last use, which is sound on a backend where nothing moves;
    /// natively the elision is the defect. The copy is rule 1's own answer for a
    /// value read, so taking it is the conservative direction.
    fn reads_a_loaned_parameter(&self, id: Id) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding))
                if self.borrowed_captures.contains(binding) =>
            {
                true
            }
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => self
                .program
                .parameters
                .get(binding)
                .is_some_and(|parameter| self.receiving_form(parameter) != Receiving::ByValue),
            // The place spine: a field, a tuple slot or a subscript of a loan is
            // itself behind the loan's reference.
            Some(&Expr::Field(subject, _, _))
            | Some(&Expr::TupleIndex(subject, _, _))
            | Some(&Expr::Index(subject, _)) => self.reads_a_loaned_parameter(subject),
            _ => false,
        }
    }

    /// Whether `id` names a binding that IS a mutable loan natively — a
    /// parameter received `&mut` (a `&mut self` receiver among them), or a
    /// local initialized with a written `&mut place` — so handing it to
    /// another `&mut` position is a REBORROW rather than a fresh `&mut`.
    ///
    /// Only the bare binding: a field or subscript of the loan is a place
    /// BEHIND it, and `&mut loan.field` already reborrows through the
    /// reference by Rust's own auto-deref.
    fn names_a_mutable_loan(&self, id: Id) -> bool {
        // M191: a call to a `borrows` function handing back a `&mut` view
        // (`map.slot(key)`) IS a `&mut` loan; `&mut` of it would borrow the
        // temporary reference, which a hoisted place outlives.
        if let Some(&Expr::Call(call_id)) = self.program.entity_map.get(&id) {
            return self
                .program
                .function_calls
                .get(&call_id)
                .and_then(|call| match self.program.entity_map.get(&call.subject_id) {
                    Some(Expr::Local(target)) => self.program.functions.get(target),
                    _ => None,
                })
                .is_some_and(|function| function.returns_mut_view);
        }
        let binding = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => *binding,
            _ => return false,
        };
        if let Some(parameter) = self.program.parameters.get(&binding) {
            return self.receiving_form(parameter) == Receiving::RefMut;
        }
        // F80: a `for e in &mut xs` element is an `iter_mut` item — a `&mut T`
        // loan, handed on by reborrow (`&mut *e`), never `&mut e`.
        if self.program.for_each_views.get(&binding) == Some(&true) {
            return true;
        }
        // B509: a payload capture under `match &mut place` is a `&mut` into
        // the payload slot (Rust's binding modes), handed on by reborrow.
        if self.program.payload_view_captures.get(&binding) == Some(&true) {
            return true;
        }
        // F124: a reborrowed alias is a `&mut` loan; a promoted handle is not.
        if self.loans.reborrows.contains_key(&binding) {
            return true;
        }
        if self.loans.handles.contains_key(&binding) {
            return false;
        }
        self.program
            .variables
            .get(&binding)
            .and_then(|variable| variable.initial)
            .is_some_and(|initial| {
                matches!(
                    self.program.entity_map.get(&initial),
                    Some(Expr::Reference(_, true))
                )
            })
    }

    /// Whether `id` READS a binding whose type is a closure — the shape that
    /// owes a refcount bump. A closure LITERAL is a fresh value and owes
    /// nothing.
    fn reads_a_closure_binding(&self, id: Id) -> bool {
        if !matches!(
            self.program.entity_map.get(&id),
            Some(Expr::Local(_)) | Some(Expr::Parameter(_))
        ) {
            return false;
        }
        self.type_of(id)
            .and_then(|type_id| self.resolve(type_id))
            .is_some_and(|resolved| matches!(resolved, Type::Closure(_, _, _, _)))
    }

    /// Whether `id` READS a binding holding one of the executor's host handles
    /// (J6) — the shape that owes a refcount bump, exactly as a closure
    /// binding does.
    fn reads_a_handle_binding(&self, id: Id) -> bool {
        let binding = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => *binding,
            _ => return false,
        };
        // A context-threaded hidden parameter carries no recorded type at all,
        // so the type test below cannot see it — and what it carries IS a
        // handle wherever the executor is involved (`ambient_nursery`). It is
        // retained unconditionally: a context value is `Clone` by
        // construction, and the alternative is a use-after-move on the second
        // read of a parameter the pass appended.
        if self
            .program
            .context_hidden_parameters
            .contains_key(&binding)
        {
            return true;
        }
        self.type_of(id)
            .and_then(|type_id| self.resolve(type_id))
            .and_then(|resolved| match resolved {
                Type::Struct(struct_id, _) => self.program.structs.get(struct_id),
                _ => None,
            })
            .is_some_and(|declaration| {
                declaration.external
                    && matches!(
                        declaration.name,
                        // The counted CELL is a handle in exactly this sense
                        // (F20): `Shared` is shared, not copied, so the JS
                        // backend's `__clone` passes one through untouched and
                        // `clone_sites` marks no copy — and natively the second
                        // read of a `Shared` binding is a use-after-move.
                        // `std::reactive`'s `sub` puts one `Shared<bool>` into a
                        // `Subscriber` and the same one into the `Subscription`.
                        "Shared" | "Weak" | "Task" | "Nursery" | "CancelSignal" | "TimerHandle"
                    )
            })
    }

    /// An assignment, which has FOUR shapes natively where JS has one.
    ///
    /// A plain place assigns. A mutably-captured binding is a counted cell and
    /// assigns through it (R3). A module-level binding is a `thread_local!` and
    /// assigns through its `RefCell`. And a binding that HOLDS A VIEW assigns
    /// through the view — `let cell = &mut x; cell = 5;` writes `x`, which is
    /// `*cell = 5` and not `cell = 5` (the latter reseats the reference, which
    /// rustc refuses outright for a non-`mut` binder and would silently do the
    /// wrong thing for a `mut` one).
    fn assignment(
        &mut self,
        target: Id,
        value: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(hoisted) = self.hoist_compound_target(target, value, depth)? {
            return Ok(hoisted);
        }
        // B743: the declaration's rule for every later value of the place — a
        // binding the analyzer records as async, or an `async |T| U` field,
        // holds a future-answering closure whatever is written into it.
        let takes_a_future = match self.program.entity_map.get(&target) {
            Some(Expr::Local(binding)) => self.program.async_values.contains(binding),
            Some(Expr::Field(_, struct_id, index)) => {
                self.program.async_fields.contains(&(*struct_id, *index))
            }
            _ => false,
        };
        // The TARGET's type is the value position's expectation (B370's law on
        // the assignment path): a numeric literal takes its width from the
        // position it lands in, and an assignment is a position. Without it
        // `mut i: u53 = 5; i -= 1;` emitted `i - (1i32)` against a `u64`, which
        // rustc refused — a `let` was right only because `declaration` was
        // already passing the binding's type down.
        let expecting = self.type_of(target);
        // A write THROUGH a counted cell — `*self.value = v`, which the
        // analyzer lowers to a deref of the cell's read intrinsic. The place
        // is not a Rust place at all (`Shared` hands out a value, not a
        // reference), so the write is the cell's own `set`; rendering the
        // target and assigning to it produced `(*(cell).set(())) = v`, which
        // rustc refused — the intrinsic's second argument had nowhere to come
        // from because the VALUE is the assignment's.
        if let Some(receiver) = self.cell_write_receiver(target) {
            // The cell's ELEMENT type is the position's expectation: the target
            // is a deref of the cell's own read intrinsic and carries no type of
            // its own, so `cell.write() = cell.read() + 1` on a `Shared<u53>`
            // wrote `(1i32)` against a `u64`.
            let expecting = expecting.or_else(|| self.cell_element_type(receiver));
            let receiver_text = self.expression(receiver, depth)?;
            let value_text = self.assigned_value(value, expecting, depth, takes_a_future)?;
            return Ok(settled_cell_write(
                &format!("({receiver_text})"),
                &value_text,
            ));
        }
        let named = match self.program.entity_map.get(&target) {
            Some(Expr::Local(binding)) => Some(*binding),
            // F124: a write THROUGH a view (R5) the analyzer spelled as a
            // dereference of it — over a promoted handle, the cell's own write.
            Some(Expr::Dereference(inner)) => match self.program.entity_map.get(inner) {
                Some(Expr::Local(binding)) if self.loans.handles.contains_key(binding) => {
                    Some(*binding)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(binding) = named {
            if self.boxed.contains(&binding) {
                let value_text = self.assigned_value(value, expecting, depth, takes_a_future)?;
                return Ok(settled_cell_write(&self.binding_name(binding), &value_text));
            }
            if self.module_bindings.contains(&binding) {
                let cell = self.ensure_module_binding(binding, span)?;
                let value_text = self.assigned_value(value, expecting, depth, takes_a_future)?;
                return Ok(format!(
                    "{{ let __assigned = {value_text}; {cell}.with(|cell| cell.set(__assigned)); }}"
                ));
            }
            if self.binding_holds_a_view(binding) {
                let value_text = self.assigned_value(value, expecting, depth, takes_a_future)?;
                return Ok(format!("*{} = {value_text}", self.binding_name(binding)));
            }
        }
        // The place's SUBSCRIPTS are evaluated first, in source order, and
        // only then the value — the order JavaScript has. Rust evaluates an
        // assignment's right-hand side BEFORE its place expression, so
        // `list[next()] = next() * 10` handed the first draw to the value and
        // the second to the index: a wrong answer with no error anywhere
        // (`list-cell.vl`'s random walk, `edited[next_random(size)] =
        // next_random(100)`, edited a different element natively). A
        // subscript is hoisted into a `let` ahead of the write, as the
        // compound form's already are (B105).
        let mut prelude = String::new();
        let saved = std::mem::take(&mut self.hoisted);
        let rendered = self
            .hoist_subscripts(target, &mut prelude, depth)
            .and_then(|_| {
                let target_text = self.mutable_place(target, depth)?;
                let value_text = self.assigned_value(value, expecting, depth, takes_a_future)?;
                Ok((target_text, value_text))
            });
        self.hoisted = saved;
        let (target_text, value_text) = rendered?;
        Ok(self.finish_assignment(target, prelude, &target_text, &value_text))
    }

    /// One assignment's VALUE, rendered at the place's position: its type, and
    /// whether the place holds a future-answering closure (B743).
    fn assigned_value(
        &mut self,
        value: Id,
        expecting: Option<TypeId>,
        depth: usize,
        takes_a_future: bool,
    ) -> Result<String, Error> {
        self.expects_async_value = takes_a_future;
        let rendered = self.consumed_value_of_expecting(value, expecting, depth);
        self.expects_async_value = false;
        rendered
    }

    /// Every subscript along one place's spine into a `let`, root first — the
    /// single-place half of [`Self::pair_places`], for a plain assignment.
    fn hoist_subscripts(
        &mut self,
        place: Id,
        prelude: &mut String,
        depth: usize,
    ) -> Result<(), Error> {
        match self.program.entity_map.get(&place).cloned() {
            Some(Expr::Index(subject, index)) if self.program.key_subscripts.contains(&place) => {
                self.hoist_subscripts(subject, prelude, depth)?;
                if let Some(name) = self.hoist_key_index(index, prelude, depth)? {
                    self.hoisted.insert(index, name);
                }
                Ok(())
            }
            Some(Expr::Index(subject, index)) => {
                self.hoist_subscripts(subject, prelude, depth)?;
                let name = format!("__hoist{}", self.hoisted.len());
                let rendered =
                    self.expecting_nothing(|emitter| emitter.expression(index, depth))?;
                let _ = write!(prelude, "let {name} = {rendered}; ");
                self.hoisted.insert(index, name);
                Ok(())
            }
            Some(Expr::Field(subject, _, _))
            | Some(Expr::Dereference(subject))
            | Some(Expr::TupleIndex(subject, _, _)) => {
                self.hoist_subscripts(subject, prelude, depth)
            }
            _ => Ok(()),
        }
    }

    /// Renders with NO expected type — the positions a surrounding
    /// expectation must not reach (a subscript, whose type is an index's and
    /// not the indexed value's).
    fn expecting_nothing<T>(
        &mut self,
        render: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let saved = self.expected_type.take();
        let rendered = render(self);
        self.expected_type = saved;
        rendered
    }

    /// The element type of a counted cell a write goes through — the single
    /// argument of the `Shared` the receiver names.
    fn cell_element_type(&self, receiver: Id) -> Option<TypeId> {
        match self.resolve(self.type_of(receiver)?)? {
            Type::Struct(_, arguments) => arguments.first().copied(),
            _ => None,
        }
    }

    /// The CELL an assignment writes through, when its target is a deref of a
    /// `Shared`'s own read — the shape `*cell = value` lowers to. The receiver
    /// is the intrinsic call's first argument, which is the cell itself.
    fn cell_write_receiver(&self, target: Id) -> Option<Id> {
        let Some(Expr::Dereference(inner)) = self.program.entity_map.get(&target) else {
            return None;
        };
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(inner) else {
            return None;
        };
        let call = self.program.function_calls.get(call_id)?;
        let Some(Expr::Local(subject)) = self.program.entity_map.get(&call.subject_id) else {
            return None;
        };
        matches!(
            self.program.intrinsics.get(subject),
            Some(Intrinsic::SharedValue | Intrinsic::SharedWrite)
        )
        .then(|| call.argument_ids.first().copied())
        .flatten()
    }

    /// The compound-assignment subscript hoist (B105), natively.
    ///
    /// `x[i] op= v` desugars to `x[i] = x[i] op v`, and the two `x[i]`s are two
    /// independent walks of the same source place — so an effectful subscript
    /// ran TWICE. `compound-index.vl` is the pin and it caught this backend:
    /// `ys[bump()] += 1` incremented the counter twice, printing `2` where the
    /// JS backend printed `1`.
    ///
    /// Each subscript is evaluated ONCE into a `let` ahead of the write, and
    /// both spines name it. The compound-ness comes from the analyzer's own
    /// record ([`Program::compound_rereads`]) rather than from the shape:
    /// `ys[f()] = ys[g()] + 1` looks identical and has two genuinely different
    /// subscripts. Unlike the JS emitter this hoists a PURE subscript too —
    /// there is no golden to churn here, and "evaluate the place once" is the
    /// rule with no exception to keep track of.
    fn hoist_compound_target(
        &mut self,
        target: Id,
        value: Id,
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(&Expr::Binary(_, left, _)) = self.program.entity_map.get(&value) else {
            return Ok(None);
        };
        // A VIEW target wraps both halves in a synthetic `Dereference`, under
        // which the analyzer's mark sits.
        let reread = match self.program.entity_map.get(&left) {
            Some(&Expr::Dereference(operand)) => operand,
            _ => left,
        };
        if !self.program.compound_rereads.contains(&reread) {
            return Ok(None);
        }
        let mut prelude = String::new();
        let saved = std::mem::take(&mut self.hoisted);
        // M191: a compound write through a VIEW-returning call —
        // `counts.slot(word).get_or_insert(0) += 1` — finds its place ONCE: the
        // view is bound by a `match` around the write and both halves name it.
        // Walked twice, Rust evaluates the re-read (the value) before the place,
        // so a key the call consumes was moved by the re-read and then read
        // again by the place, and the call ran twice. A `match` rather than a
        // `let` because its subject's temporaries live to its end: a receiver
        // in a cell (a captured `mut` map) lends the view out of a `borrow_mut`
        // that must outlive the write.
        let (target_root, reread_root) = (self.place_root(target), self.place_root(reread));
        let mut view_binding = None;
        if self.is_a_view_call(target_root) && self.is_a_view_call(reread_root) {
            let rendered = self.expression(target_root, depth);
            match rendered {
                Ok(view) => {
                    let name = format!("__hoist{}", self.hoisted.len());
                    self.hoisted.insert(target_root, name.clone());
                    self.hoisted.insert(reread_root, name.clone());
                    view_binding = Some((name, view));
                }
                Err(error) => {
                    self.hoisted = saved;
                    return Err(error);
                }
            }
        }
        let paired = self.pair_places(target, reread, &mut prelude, depth);
        let expecting = self.type_of(target);
        let rendered = paired.and_then(|_| {
            let target_text = self.mutable_place(target, depth)?;
            let value_text = self.value_of_expecting(value, expecting, depth)?;
            Ok((target_text, value_text))
        });
        self.hoisted = saved;
        let (target_text, value_text) = rendered?;
        if let Some((name, view)) = view_binding {
            let write = self.finish_assignment(target, prelude, &target_text, &value_text);
            return Ok(Some(format!("match {view} {{ {name} => {{ {write}; }} }}")));
        }
        if prelude.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.finish_assignment(
            target,
            prelude,
            &target_text,
            &value_text,
        )))
    }

    /// B705: the binding a place spine is rooted in (`xs`, `self.items[0]`'s
    /// `self`, `&mut xs`'s `xs`), when its root is a binding at all.
    fn root_binding_of_place(&self, place: Id) -> Option<Id> {
        let place = match self.program.entity_map.get(&place) {
            Some(&Expr::Reference(operand, _)) => operand,
            _ => place,
        };
        match self.program.entity_map.get(&self.place_root(place)) {
            Some(&Expr::Local(binding) | &Expr::Parameter(binding)) => Some(binding),
            _ => None,
        }
    }

    /// The ROOT of a place spine — under every field, tuple slot, subscript
    /// and dereference — which for `map.slot(k).get_or_insert((w, 0)).1` is the
    /// view-returning call the spine reads through (M191).
    fn place_root(&self, mut id: Id) -> Id {
        loop {
            match self.program.entity_map.get(&id) {
                Some(
                    &Expr::Field(subject, _, _)
                    | &Expr::TupleIndex(subject, _, _)
                    | &Expr::Index(subject, _)
                    | &Expr::Dereference(subject),
                ) => id = subject,
                _ => return id,
            }
        }
    }

    /// An assignment's statement, its hoisted subscripts first: the prelude,
    /// then the write.
    ///
    /// F62: a place behind a cell's borrow — `cell.write().n = ..`, a field of
    /// a boxed or module-level binding — takes that borrow for the rest of the
    /// statement, and every temporary the VALUE leaves (a mutating call's
    /// `borrow_mut` of the same cell, `cell.write().items.pop()`) lives exactly
    /// as long. The value is settled in its own statement first, which is the
    /// order Rust evaluates an assignment in anyway. F90: the compound form's
    /// subscript hoist is the same statement — `counts.write()[0] += 1` re-reads
    /// `counts.borrow_mut()[i]` in its value — so it takes the same rule; it
    /// had its own `format!` and died with `REENTRANT_READ`.
    fn finish_assignment(
        &self,
        target: Id,
        mut prelude: String,
        target_text: &str,
        value_text: &str,
    ) -> String {
        if self.place_lives_in_a_cell(target) {
            let _ = write!(prelude, "let __assigned = {value_text}; ");
            return format!("{{ {prelude}{target_text} = __assigned; }}");
        }
        if prelude.is_empty() {
            return format!("{target_text} = {value_text}");
        }
        format!("{{ {prelude}{target_text} = {value_text}; }}")
    }

    /// The two place spines in lockstep — they are the same source place walked
    /// twice, so they match node for node, and pairing them is what lets the
    /// re-read name the write's temp. Descends to the ROOT first, so the temps
    /// land in source order (`grid[f()][g()]` evaluates `f()` before `g()`).
    fn pair_places(
        &mut self,
        target: Id,
        reread: Id,
        prelude: &mut String,
        depth: usize,
    ) -> Result<(), Error> {
        match (
            self.program.entity_map.get(&target).cloned(),
            self.program.entity_map.get(&reread).cloned(),
        ) {
            (
                Some(Expr::Index(target_subject, target_index)),
                Some(Expr::Index(reread_subject, reread_index)),
            ) if self.program.key_subscripts.contains(&target) => {
                self.pair_places(target_subject, reread_subject, prelude, depth)?;
                if let Some(name) = self.hoist_key_index(target_index, prelude, depth)? {
                    self.hoisted.insert(target_index, name.clone());
                    self.hoisted.insert(reread_index, name);
                }
                Ok(())
            }
            (
                Some(Expr::Index(target_subject, target_index)),
                Some(Expr::Index(reread_subject, reread_index)),
            ) => {
                self.pair_places(target_subject, reread_subject, prelude, depth)?;
                let name = format!("__hoist{}", self.hoisted.len());
                let rendered = self.expression(target_index, depth)?;
                let _ = write!(prelude, "let {name} = {rendered}; ");
                self.hoisted.insert(target_index, name.clone());
                self.hoisted.insert(reread_index, name);
                Ok(())
            }
            (Some(Expr::Field(target_subject, _, _)), Some(Expr::Field(reread_subject, _, _)))
            | (Some(Expr::Dereference(target_subject)), Some(Expr::Dereference(reread_subject)))
            | (
                Some(Expr::TupleIndex(target_subject, _, _)),
                Some(Expr::TupleIndex(reread_subject, _, _)),
            ) => self.pair_places(target_subject, reread_subject, prelude, depth),
            _ => Ok(()),
        }
    }

    /// Whether a local binding holds a VIEW rather than a value — its
    /// initializer is a `&`/`&mut`, or a call to a `borrows` function.
    ///
    /// The type system has no reference form (a view's `type_id` is its
    /// pointee's), so this is read off the initializer, which is where the
    /// `&` was written.
    fn binding_holds_a_view(&self, binding: Id) -> bool {
        // F124: a promoted member is a handle on a cell, read and written as
        // a boxed binding is; a reborrowed or copied alias is the view its
        // source is.
        if self.loans.handles.contains_key(&binding) {
            return false;
        }
        if self.loans.reborrows.contains_key(&binding) || self.loans.copies.contains_key(&binding) {
            return true;
        }
        let Some(initial) = self
            .program
            .variables
            .get(&binding)
            .and_then(|variable| variable.initial)
        else {
            return false;
        };
        self.reads_through_a_view(initial)
    }

    fn read_binding(&self, binding: Id) -> String {
        let name = self.binding_name(binding);
        // lazy.md §1: the binding holds a memo cell, so a READ of it is a force
        // — the whole of "the parameter reads as a plain `T`, fully
        // transparent". Only a PARAMETER's cell is forced here: a `lazy` module
        // binding is a `thread_local!`, which is already initialized on first
        // access, and the two positions that must not force (a forward into
        // another lazy position, the cell's own declaration) never reach this.
        if self.program.parameters.contains_key(&binding)
            && self.program.lazy_cells.contains(&binding)
            && !self.program.lazy_eager_parameters.contains(&binding)
        {
            return format!("vilan_rt::force(&{name})");
        }
        if self.boxed.contains(&binding) {
            return format!("{name}.get()");
        }
        name
    }

    /// What a call site emits for an argument standing in a `lazy` parameter
    /// (F20; lazy.md §1). `None` for every other argument, which is every
    /// argument in a program that writes no `lazy`.
    ///
    /// The analyzer decided which of the two shapes this is, and the decision is
    /// read rather than re-derived: a FORWARD is a bare reference to a binding
    /// that already holds a cell, so the cell travels as-is — one memo however
    /// deep the chain — and everything else is a THUNK, whose expression is
    /// walked INSIDE the closure, because walking it into the enclosing block
    /// would evaluate at the call site the very thing the feature defers.
    fn lazy_argument(&mut self, argument_id: Id, depth: usize) -> Option<Result<String, Error>> {
        if self.program.lazy_argument_forwards.contains(&argument_id) {
            let Some(&Expr::Local(binding)) = self.program.entity_map.get(&argument_id) else {
                return None;
            };
            // F52: a MODULE-level `lazy let` is no `Lazy` cell natively — it is
            // a `thread_local!`, initialized on its first read, which is already
            // the deferral `lazy` promises — so there is no cell to forward,
            // and the forward named a local nothing declares (and the binding,
            // lowered at its READ, was never emitted at all). The parameter
            // takes a thunk that reads the binding: forcing it is the binding's
            // first read, and a callee that never forces it never runs the
            // initializer.
            if self.module_bindings.contains(&binding) {
                let name = self
                    .program
                    .variables
                    .get(&binding)
                    .map_or("a module binding", |variable| variable.name);
                return Some(self.lazy_thunk(argument_id, name, depth));
            }
            // The cell is counted, so forwarding is a handle bump and the
            // forwarding frame keeps its own.
            return Some(Ok(format!("({}).clone()", self.binding_name(binding))));
        }
        let name = (*self.program.lazy_argument_thunks.get(&argument_id)?).to_string();
        Some(self.lazy_thunk(argument_id, &name, depth))
    }

    fn lazy_thunk(&mut self, argument_id: Id, name: &str, depth: usize) -> Result<String, Error> {
        // The thunk is `move`, so it takes every binding it mentions and the
        // enclosing frame goes on reading the same ones — the capture handling a
        // closure literal takes, for the same reason.
        let mut declared_inside = HashSet::new();
        let mut referenced = HashSet::new();
        let mut visited = HashSet::new();
        self.scan_closure(
            argument_id,
            &mut declared_inside,
            &mut referenced,
            &mut visited,
        );
        let captured: HashSet<Id> = referenced
            .iter()
            .filter(|binding| !declared_inside.contains(binding))
            .copied()
            .collect();
        let prelude = self.async_capture_prelude(argument_id);
        self.closure_captures.push(captured);
        let value = self.value_of(argument_id, depth);
        self.closure_captures.pop();
        let value = value?;
        Ok(format!(
            "{{ {prelude}vilan_rt::Lazy::new({}, move || {{ {value} }}) }}",
            rust_string(name)
        ))
    }

    /// A read of a binding that MIGHT be a module-level one.
    ///
    /// A module-level `let` is a program-lifetime value with a constructor, and
    /// natively that is a `thread_local!` — the single-threaded executor J6
    /// designs means a thread local is exactly as visible as a JS module
    /// binding, and unlike a `static` it can run arbitrary vilan code to
    /// initialize itself. Lowered at the READ rather than declared up front:
    /// std declares several (`PI`, the reactive turn's registers) and a program
    /// reaching none of them must carry none of them.
    ///
    /// The read answers a VALUE (`cell.borrow().clone()`) — a counted one
    /// (`str`, a closure, a `Shared`) copies as a refcount bump, so nothing
    /// observes the difference between the cell and a copy of it. The cell is a
    /// `RefCell` because a module-level binding can be `mut`
    /// (`compound-index.vl` counts calls in one), and a `thread_local!`
    /// `static` is otherwise immutable; an immutable binding pays one
    /// `RefCell`, which is the same thing S1a's ruling already pays everywhere
    /// else (R3).
    fn read_module_binding_or_local(&mut self, binding: Id, span: Span) -> Result<String, Error> {
        if !self.module_bindings.contains(&binding) {
            // A binding in neither table is not a binding at all: it is an
            // `is`-test CAPTURE, which the analyzer records as a value aliased
            // to the subject's payload slot with no declaration of its own (the
            // JS emitter substitutes the accessor at every reference through
            // `is_bindings`). Natively the shape is `if let Some(x) = subject`,
            // a restructuring of the `if` and not of the read — so it is named
            // rather than emitted, and it is named HERE because the emitted
            // alternative was a reference to a name nothing declares.
            // J6: a context-threaded hidden parameter is in neither table
            // EITHER, and for the same reason it has no type — `context.rs`
            // keeps it out of `parameters` deliberately. It is a real
            // parameter of the emitted signature, so it reads as its own name;
            // without this exclusion every program reaching a `sleep` was
            // refused as an `is` capture it has nothing to do with.
            if !self.program.variables.contains_key(&binding)
                && !self.program.parameters.contains_key(&binding)
                && !self.is_captures.contains(&binding)
                && !self
                    .program
                    .context_hidden_parameters
                    .contains_key(&binding)
            {
                return self.host_gap(
                    "a value captured by an `is` test outside an `if` condition (only \
                     `if subject is Pattern(let x)` restructures into an `if let`)"
                        .to_string(),
                    span,
                );
            }
            return Ok(self.read_binding(binding));
        }
        let cell = self.ensure_module_binding(binding, span)?;
        Ok(format!("{cell}.with(|cell| cell.get())"))
    }

    /// A named function used as a VALUE (F35) — the JS backend's bare function
    /// name, and natively the emitted instance behind the same counted handle a
    /// closure literal is (`Rc::new(..)`, F16), so the two are interchangeable
    /// at every position a closure type is written.
    ///
    /// The Rust function item is passed as it is, not wrapped in a forwarding
    /// closure: a fn item implements `Fn` for exactly its own signature —
    /// higher-ranked over a `&T` parameter, which a forwarding closure's
    /// inferred signature would not be — and it unsizes to the position's
    /// `Rc<dyn Fn(..) -> ..>` wherever the closure literal would.
    ///
    /// Three shapes are named instead, each because the function's native
    /// signature is NOT the closure type's: a GENERIC function (its instance is
    /// chosen by the position's closure type, which nothing here unifies
    /// against the declaration yet — and which the analyzer refuses today,
    /// `Expected |i32| U, but got fn same<T>(T): T`, so the arm is the
    /// backend's answer for the day it admits one), an `async` one (it answers a future where
    /// the position's closure answers a value — F22's adapted instance), and
    /// one with a `lazy` parameter or a context-threaded hidden one (the
    /// signature carries a cell or an extra argument the closure type does
    /// not).
    /// B462: `Some` where a closure is expected — `Rc::new(move |p0: A| Some(p0))`,
    /// its types the instantiation's.
    fn variant_closure(&mut self, id: Id, span: Span) -> Result<String, Error> {
        let Some(&(enum_id, index, _, closure_type)) = self.program.variant_coercions.get(&id)
        else {
            return Err(unsupported("an unresolved variant coercion", span));
        };
        let Some(Type::Closure(parameters, returned, _, _)) =
            self.type_entry(&closure_type).cloned()
        else {
            return Err(unsupported("a variant coerced to a non-closure type", span));
        };
        let arguments = match self.type_entry(&returned) {
            Some(Type::Enum(_, arguments)) => arguments.clone(),
            _ => Vec::new(),
        };
        let mut typed = Vec::new();
        let mut names = Vec::new();
        for (position, parameter) in parameters.iter().enumerate() {
            let name = format!("variant_arg_{position}");
            typed.push(format!("{name}: {}", self.rust_type(*parameter, span)?));
            names.push(name);
        }
        let path = self.variant_path(enum_id, index, &arguments, span)?;
        // B478: a `context`-typed position calls through the value with one
        // hidden argument per clause entry; the variant reads none of them. The
        // recorded closure type is the variant's eta-expansion, which carries
        // no clause, so the position's own type says how many there are.
        if let Some(expected) = self.expected_type {
            typed.extend(self.ignored_context_parameters(expected, span)?);
        }
        Ok(format!(
            "std::rc::Rc::new(move |{}| {path}({}))",
            typed.join(", "),
            names.join(", ")
        ))
    }

    /// B478: the hidden parameters a `context`-typed closure position hands
    /// every call through its value (`context::thread_contexts` appends one per
    /// clause entry), as ignored closure parameters — what a named function or
    /// a variant standing at such a position takes and drops, since neither
    /// reads the contexts the caller supplies. Empty for a plain closure type.
    fn ignored_context_parameters(
        &mut self,
        closure_type: TypeId,
        span: Span,
    ) -> Result<Vec<String>, Error> {
        let Some(Type::Closure(_, _, contexts, _)) = self.resolve(closure_type).cloned() else {
            return Ok(Vec::new());
        };
        let mut parameters = Vec::with_capacity(contexts.len());
        for (position, context) in contexts.iter().enumerate() {
            let rendered = self.context_clause_type(*context, closure_type, span)?;
            parameters.push(format!("_context_{position}: {rendered}"));
        }
        Ok(parameters)
    }

    /// B478: a named function at a `context`-typed closure position, adapted
    /// to the position's arity — its own parameters forwarded, typed by its
    /// own (non-generic) signature, and the clause's hidden ones dropped.
    /// `None` when the position carries no clause, where the function item
    /// itself is the value (F35).
    fn context_adapted_function(
        &mut self,
        function_id: Id,
        instance: &str,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let Some(expected) = self.expected_type else {
            return Ok(None);
        };
        let Some(Type::Closure(_, _, contexts, _)) = self.resolve(expected).cloned() else {
            return Ok(None);
        };
        if contexts.is_empty() {
            return Ok(None);
        }
        let Some(function) = self.program.functions.get(&function_id).cloned() else {
            return Ok(None);
        };
        let mut typed = Vec::new();
        let mut names = Vec::new();
        for (position, parameter_id) in function.parameters.iter().enumerate() {
            let Some(parameter) = self.program.parameters.get(parameter_id).cloned() else {
                return Err(unsupported("an unresolved parameter", span));
            };
            let name = format!("function_arg_{position}");
            let rendered = self.rust_type(parameter.type_id, span)?;
            typed.push(match self.receiving_form(&parameter) {
                Receiving::RefMut => format!("{name}: &mut {rendered}"),
                Receiving::Ref => format!("{name}: &{rendered}"),
                Receiving::ByValue => format!("{name}: {rendered}"),
            });
            names.push(name);
        }
        typed.extend(self.ignored_context_parameters(expected, span)?);
        Ok(Some(format!(
            "std::rc::Rc::new(move |{}| {instance}({}))",
            typed.join(", "),
            names.join(", ")
        )))
    }

    /// F119: the Rust type of a function item's VALUE — the counted closure
    /// over its signature, each parameter in its receiving form, as
    /// [`Self::function_value`] builds it. A function whose value is built
    /// another way (generic, `async`, reshaped by a `lazy`, spread or context
    /// parameter) is refused by name, as naming it as a value is.
    fn function_item_type(&mut self, function_id: Id, span: Span) -> Result<String, Error> {
        let Some(function) = self.program.functions.get(&function_id).cloned() else {
            return Err(unsupported("an unresolved function", span));
        };
        let reshaped = !function.generic_parameter_constraint_ids.is_empty()
            || function.is_async
            || self.program.async_functions.contains(&function_id)
            || function.parameters.iter().any(|parameter| {
                self.program
                    .context_hidden_parameters
                    .contains_key(parameter)
                    || self
                        .program
                        .parameters
                        .get(parameter)
                        .is_some_and(|declared| declared.lazy || declared.spread)
            });
        if reshaped {
            return Err(unsupported(
                &format!(
                    "a value of the function `{}`'s own type (a generic, `async` or reshaped \
                     signature)",
                    function.name
                ),
                span,
            ));
        }
        let mut parts = Vec::new();
        for parameter_id in &function.parameters {
            let Some(parameter) = self.program.parameters.get(parameter_id).cloned() else {
                return Err(unsupported("an unresolved parameter", span));
            };
            let rendered = self.rust_type(parameter.type_id, span)?;
            parts.push(match self.receiving_form(&parameter) {
                Receiving::RefMut => format!("&mut {rendered}"),
                Receiving::Ref => format!("&{rendered}"),
                Receiving::ByValue => rendered,
            });
        }
        let returned = match function.return_type_id {
            Some(return_type) => self.rust_type(return_type, span)?,
            None => "()".to_string(),
        };
        Ok(format!(
            "std::rc::Rc<dyn Fn({}) -> {returned}>",
            parts.join(", ")
        ))
    }

    fn function_value(&mut self, function_id: Id, span: Span) -> Result<String, Error> {
        let Some(function) = self.program.functions.get(&function_id).cloned() else {
            return Err(unsupported("an unresolved function", span));
        };
        if !function.generic_parameter_constraint_ids.is_empty() {
            return self.host_gap(
                format!(
                    "the GENERIC function `{}` named as a value (its instance is chosen by the \
                     closure type it lands in)",
                    function.name
                ),
                span,
            );
        }
        if function.is_async || self.program.async_functions.contains(&function_id) {
            return self.host_gap(
                format!(
                    "the `async` function `{}` named as a value (an adapted instance)",
                    function.name
                ),
                span,
            );
        }
        let reshaped = function.parameters.iter().any(|parameter| {
            self.program
                .context_hidden_parameters
                .contains_key(parameter)
                || self
                    .program
                    .parameters
                    .get(parameter)
                    .is_some_and(|declared| declared.lazy || declared.spread)
        });
        if reshaped {
            return self.host_gap(
                format!(
                    "the function `{}` named as a value (a `lazy`, spread or context-threaded \
                     parameter reshapes its signature)",
                    function.name
                ),
                span,
            );
        }
        let instance = self.ensure_function(function_id, &HashMap::default())?;
        if let Some(adapted) = self.context_adapted_function(function_id, &instance.name, span)? {
            return Ok(adapted);
        }
        // F119: typed as the closure it is, so a binding without an
        // annotation (`let f = nothing;`) holds the same `Rc<dyn Fn>` a
        // position typed by the item's own type ([`Self::function_item_type`])
        // takes — a `&` of it cannot coerce later.
        let closure = self.function_item_type(function_id, span)?;
        Ok(format!(
            "(std::rc::Rc::new({}) as {closure})",
            instance.name
        ))
    }

    /// Emits the `thread_local!` for one module-level binding, once, and
    /// answers the cell's name.
    fn ensure_module_binding(&mut self, binding: Id, span: Span) -> Result<String, Error> {
        let variable = self
            .program
            .variables
            .get(&binding)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved module-level binding", span))?;
        let cell = format!(
            "MODULE_{}_{}",
            sanitize(variable.name).to_uppercase(),
            binding.0
        );
        if !self.module_bindings_started.insert(binding) {
            // Either already emitted, or being emitted right now — a module
            // binding whose initializer reads another one. The cycle is the
            // analyzer's to refuse (`init_order`), so reaching here twice means
            // the first one will land.
            return Ok(cell);
        }
        if self.program.lazy_cells.contains(&binding) {
            // A `lazy` module binding is a memoized thunk (A100), and a
            // `thread_local!` is ALREADY lazily initialized on first access —
            // so the two agree by construction and the only thing that would
            // differ is a read that never happens, which is unobservable.
            // Nothing extra to build; the eager form below is the lazy one.
        }
        let initial = variable
            .initial
            .ok_or_else(|| unsupported("a module-level binding with no initializer", span))?;
        // The initializer is emitted under NO substitution: a module-level
        // binding is outside every instantiation, and a generic it could not
        // ground would be a refusal there rather than a wrong grounding here.
        let saved = std::mem::take(&mut self.current_substitution);
        // The BINDING's type is the initializer's expectation, as it is for a
        // local (B370's law): without it `mut level: u32 = 10` declared a
        // `Shared<u32>` and handed it `(10i32)`.
        let expecting = Some(variable.type_id);
        // B743: a binding the analyzer records as async holds a
        // future-answering closure — its cell's type says so, and so does the
        // literal it starts as (see [`Self::declaration`]).
        let holds_a_future = self.program.async_values.contains(&binding);
        self.expects_async = holds_a_future;
        let rendered = self.rust_type(variable.type_id, span);
        self.expects_async = false;
        let rendered = rendered.and_then(|rendered| {
            self.expects_async_value = holds_a_future;
            let value = self.value_of_expecting(initial, expecting, 0);
            self.expects_async_value = false;
            value.map(|value| (rendered, value))
        });
        self.current_substitution = saved;
        let (rendered, value) = rendered?;
        let mut out = String::new();
        let _ = writeln!(out, "thread_local! {{");
        let _ = writeln!(
            out,
            "    static {cell}: vilan_rt::Shared<{rendered}> = \
             vilan_rt::Shared::new({value});"
        );
        let _ = writeln!(out, "}}");
        self.module_binding_cells.insert(binding.0, out);
        Ok(cell)
    }

    fn declaration(&mut self, binding: Id, depth: usize) -> Result<String, Error> {
        let variable = self
            .program
            .variables
            .get(&binding)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved binding", self.span_of(binding)))?;
        if self.program.lazy_cells.contains(&binding) {
            return Err(unsupported("a `lazy` binding", self.span_of(binding)));
        }
        let name = self.binding_name(binding);
        let mutable = if variable.mutable || self.for_each_resource_subjects.contains(&binding) {
            "mut "
        } else {
            ""
        };
        // An annotation is WRITTEN ONLY where the initializer cannot type the
        // binding — an empty collection literal or `List::new()` (B726), and a `Shared` cell built
        // around one (F74: `let leases: Shared<List<KeyLease>> =
        // Shared::new([])` read `lease.key` off a `Vec<_>` rustc had not
        // settled yet, E0282) — and nothing else.
        //
        // The temptation is to annotate everything, and it is wrong: a binding's
        // `type_id` is its POINTEE's whenever the binding is a view (the type
        // system has no reference form, views being tracked beside it), so
        // `let v = &mut n` would be annotated `i32` while holding `&mut i32`,
        // and so would a binding of a `borrows` call's result. Rust's own
        // inference has the right answer at every one of those sites, and every
        // numeric literal this emitter writes carries its own suffix — so the
        // annotation buys nothing except the chance to be wrong.
        // A bare empty literal is annotated whatever the binding's type, as it
        // always was; a cell around one only when that type is closed, so a
        // binding Rust could settle from its uses is never refused for it.
        let initializer_needs_a_type = variable.initial.is_some_and(|initial| {
            matches!(self.program.entity_map.get(&initial), Some(Expr::List(items)) if items.is_empty())
                || (self.cannot_type_itself(initial) && self.is_grounded(variable.type_id))
        });
        let annotation = if initializer_needs_a_type {
            let rendered = self.rust_type(variable.type_id, self.span_of(binding))?;
            format!(": {rendered}")
        } else if variable.annotated
            && variable
                .initial
                .is_some_and(|initial| self.builds_a_host_variant(initial))
            && self.is_grounded(variable.type_id)
        {
            // F55: and an `Option`/`Result` VARIANT under a written annotation.
            // Those two are Rust's own enums, so `Ok(10)` names no instance,
            // and Rust closes `E` from whatever reads the binding — a binding
            // nothing reads (`let ok: Result<i32, str> = Ok(10);`) left it
            // open and rustc refused it (E0282). The written annotation is the
            // answer the program gave; a variant's initializer is never a view.
            // A closure type is left to the literal, whose async reading the
            // position owns.
            let rendered = self.rust_type(variable.type_id, self.span_of(binding))?;
            if mentions_a_closure(&rendered) {
                String::new()
            } else {
                format!(": {rendered}")
            }
        } else {
            String::new()
        };
        match variable.initial {
            Some(initial) => {
                // A binding whose initializer is a `&place` or a `borrows` call
                // HOLDS the view, so the initializer is not read through — see
                // [`Emitter::declaring_a_view`].
                // F124: a member of a loan group holding an alias takes the
                // lowering [`Self::compute_loan_groups`] chose for its group.
                if let Some(source) = self.loans.handles.get(&binding).copied() {
                    return Ok(format!(
                        "let {name} = {}.clone()",
                        self.binding_name(source)
                    ));
                }
                if let Some(source) = self.loans.reborrows.get(&binding).copied() {
                    return Ok(format!("let {name} = &mut *{}", self.binding_name(source)));
                }
                if let Some(source) = self.loans.copies.get(&binding).copied() {
                    return Ok(format!("let {name} = {}", self.binding_name(source)));
                }
                if let Some(reason) = self.loans.refused.get(&binding).copied() {
                    return Err(unsupported(reason, self.span_of(binding)));
                }
                let holds_a_view = self.reads_through_a_view(initial);
                // F21: a view binding initialized from ANOTHER view binding —
                // `let c: &mut i32 = b;` — is a second live loan of one place,
                // and natively the two cannot both be read. Named rather than
                // emitted, and named CONSERVATIVELY: rustc accepts the pair
                // where only one of them is used afterwards, and this refuses
                // the shape. The general answer is a model of aliasing views
                // that the emitter does not have — `transparent-references.vl`
                // is what wants it, and this is the gap that program names.
                if let Some(Expr::Local(source)) = self.program.entity_map.get(&initial)
                    && self.binding_holds_a_view(*source)
                {
                    return Err(unsupported(
                        "a view binding that ALIASES another view binding (`let c = b;` where \
                         `b` is a view: two live loans of one place, which needs a model of \
                         aliasing views this backend has not got)",
                        self.span_of(binding),
                    ));
                }
                let saved = std::mem::replace(&mut self.declaring_a_view, holds_a_view);
                // B743: a binding the analyzer records as async — declared
                // `async |T| U`, or ADOPTED because a value it holds is an async
                // closure (J2) — is called with an `await` at every call
                // through it, so what it holds answers a future: the closure
                // literal it is initialized with is a future-answering one,
                // never the floating form a `void` one would otherwise take.
                self.expects_async_value = self.program.async_values.contains(&binding);
                let value = if holds_a_view {
                    self.value_of_expecting(initial, Some(variable.type_id), depth)
                } else {
                    self.consumed_value_of_expecting(initial, Some(variable.type_id), depth)
                };
                self.expects_async_value = false;
                self.declaring_a_view = saved;
                let value = value?;
                if self.boxed.contains(&binding) {
                    // R3: a mutably-captured binding is a counted cell, so the
                    // declaration builds one and every read and write below goes
                    // through it.
                    self.boxed_emitted.insert(binding);
                    return Ok(format!("let {name} = vilan_rt::Captured::new({value})"));
                }
                Ok(format!("let {mutable}{name}{annotation} = {value}"))
            }
            None => Err(unsupported(
                "a binding with no initializer",
                self.span_of(binding),
            )),
        }
    }

    /// Whether an initializer leaves its own type to its READERS natively: an
    /// empty list literal, a bare `None`, or `Shared::new` around one — the
    /// cell is typed by the list, and the list by nothing. Rust settles such a binding from its
    /// first use, and a use that reads a member through it (`lease.key`) comes
    /// before anything has (E0282), so the binding's type is written.
    fn cannot_type_itself(&self, id: Id) -> bool {
        match self.program.entity_map.get(&id) {
            Some(Expr::List(items)) => items.is_empty(),
            // A bare `None`: `Option`'s payload-less variant names no `T`, so
            // `Shared::new(None)` read its element only from a later reader —
            // which may be generic, or absent (`std::ui`'s `when`, E0282).
            Some(Expr::Local(_) | Expr::EnumVariant(..)) => self.builds_a_host_variant(id),
            Some(Expr::Call(call_id)) => {
                let Some(call) = self.program.function_calls.get(call_id) else {
                    return false;
                };
                let Some(Expr::Local(subject)) = self.program.entity_map.get(&call.subject_id)
                else {
                    return false;
                };
                // B726: `List::new()` is `Vec::new()`, as open as `[]` — a
                // binding read before its first push (`merged.pop()`) left
                // rustc nothing to infer the element from (E0282).
                if Some(*subject) == self.program.list_new_fn_id {
                    return true;
                }
                matches!(
                    self.program.intrinsics.get(subject),
                    Some(Intrinsic::SharedNew)
                ) && call
                    .argument_ids
                    .first()
                    .is_some_and(|value| self.cannot_type_itself(*value))
            }
            _ => false,
        }
    }

    /// `value as T` (B571): the value itself. The ascribed type was checked
    /// by the analyzer and any coercion is recorded at the value's own id, so
    /// the one thing left to say natively is the type of a value that cannot
    /// type itself — an empty list, a bare `None`, a cell around one, whose
    /// type Rust would otherwise take from a reader that may not exist
    /// (E0282). Those are written through a typed block; it binds a fresh
    /// VALUE (never a place, so nothing is moved that the source did not
    /// move).
    fn ascription(
        &mut self,
        id: Id,
        inner: Id,
        value: String,
        span: Span,
    ) -> Result<String, Error> {
        if !(self.cannot_type_itself(inner) || self.builds_a_host_variant(inner)) {
            return Ok(value);
        }
        let Some(type_id) = self
            .type_of(id)
            .filter(|type_id| self.is_grounded(*type_id))
        else {
            return Ok(value);
        };
        let rendered = self.rust_type(type_id, span)?;
        if mentions_a_closure(&rendered) {
            return Ok(value);
        }
        Ok(format!(
            "{{ let ascribed: {rendered} = {value}; ascribed }}"
        ))
    }

    /// Whether `id` builds an `Option` or a `Result` variant directly — `None`,
    /// `Some(x)`, `Ok(x)`, `Err(e)` — whose Rust path names no instance (F55).
    fn builds_a_host_variant(&self, id: Id) -> bool {
        let variant = match self.program.entity_map.get(&id) {
            Some(Expr::EnumVariant(..)) => Some(id),
            Some(Expr::Local(binding)) => Some(*binding),
            Some(Expr::Call(call_id)) => {
                self.program.function_calls.get(call_id).and_then(|call| {
                    match self.program.entity_map.get(&call.subject_id) {
                        Some(Expr::Local(target)) => Some(*target),
                        _ => None,
                    }
                })
            }
            _ => None,
        };
        let Some(Expr::EnumVariant(enum_id, _)) =
            variant.and_then(|variant| self.program.entity_map.get(&variant))
        else {
            return false;
        };
        self.program
            .enums
            .get(enum_id)
            .is_some_and(|declaration| matches!(declaration.name, "Option" | "Result"))
    }

    /// Whether an expression's value is the value of a TAIL this emitter
    /// renders as a value position — an `if`'s or a `match`'s branches, which
    /// choose among them, or a block's own tail (F88: `*{ &m }` emitted the
    /// tail's copy `{ (m).clone() }` and then dereferenced it, rustc's E0614).
    fn yields_through_value_tails(&self, id: Id) -> bool {
        matches!(
            self.program.entity_map.get(&id),
            Some(Expr::If(_) | Expr::Match(..) | Expr::Block(_))
        )
    }

    /// Whether an operator over `type_id` IS the Rust operator — a scalar
    /// (the numbers, `str`, `BigInt`), `bool` or a backed enum, whose
    /// operators are the language's own (the JS emitter's
    /// `compares_natively`). Every other type re-dispatches a generic
    /// operator to its member.
    fn compares_natively(&self, type_id: TypeId) -> bool {
        match self.resolve(type_id) {
            Some(Type::Struct(id, _)) => self.program.structs.get(id).is_some_and(|declaration| {
                scalar_type(declaration.name).is_some() || declaration.name == "BigInt"
            }),
            Some(Type::Enum(id, _)) => {
                Some(*id) == self.program.bool_enum_id
                    || self
                        .program
                        .enums
                        .get(id)
                        .is_some_and(|declaration| declaration.backing.is_some())
            }
            _ => false,
        }
    }

    /// Whether a type is one of the numeric scalar primitives — the set
    /// [`Emitter::number_literal`] lets a declared POSITION override a
    /// literal's own record for.
    fn is_numeric_scalar(&self, type_id: TypeId) -> bool {
        self.resolve(type_id)
            .and_then(|resolved| match resolved {
                Type::Struct(struct_id, _) => self.program.structs.get(struct_id),
                _ => None,
            })
            .and_then(|declaration| scalar_type(declaration.name))
            .is_some_and(|scalar| scalar != "vilan_rt::Str")
    }

    /// Whether two types render to the same Rust type — asked of two numeric
    /// scalars, where it is the question "do these two records agree".
    fn rust_type_key_matches(&self, left: TypeId, right: TypeId) -> bool {
        self.type_key(left) == self.type_key(right)
    }

    fn number_literal(
        &mut self,
        id: Id,
        whole: &str,
        fraction: Option<&str>,
        suffix: Option<&str>,
        span: Span,
    ) -> Result<String, Error> {
        // The literal arrives in THREE pieces (`Expr::Number(whole, fraction,
        // suffix)`), not two. Reading the fraction as the suffix turned `3.5f`
        // into `3i32` — caught here by rustc, which is luck rather than a
        // design, so the pieces are named.
        // F20: the `n` suffix is a `BigInt` literal — ARBITRARY precision, and
        // node prints one with the `n` back on (`9007199254740993n % 4n` is
        // `1n`, not `1`). This runtime is dependency-free by rule, so there is
        // no bignum to lower it to and no width that is the same value AND the
        // same bytes; `i64` is neither. Refused by name rather than narrowed.
        // `remainder.vl` is the corpus's only one and it was refused for its
        // overloaded `%` until now, which is why this had never been asked.
        // F32, RULED (b) 2026-09-22: a `BigInt` is an `i128` natively — a
        // documented LIMIT rather than a bignum this dependency-free runtime
        // has no room for. A literal INSIDE the range is that value; one past
        // it is refused here, at the only place the whole number is still
        // written down, rather than silently narrowed (which is what this
        // emitted before Order 39 made it a refusal: `9007199254740993n` came
        // out as `…993i32`).
        if suffix == Some("n") {
            let digits = whole.replace('_', "");
            let Ok(value) = digits.parse::<i128>() else {
                return Err(Error {
                    trace: Vec::new(),
                    note: None,
                    span,
                    msg: format!(
                        "the `BigInt` literal `{digits}n` is outside the native backend's range: \
                         a `BigInt` is an `i128` there (±1.7e38), which is the documented limit \
                         — the JS backend's is arbitrary precision. Build this program with \
                         `--backend js`, or keep the value inside the limit"
                    ),
                });
            };
            if fraction.is_some() {
                return Err(unsupported("a `BigInt` literal with a fraction", span));
            }
            return Ok(format!("vilan_rt::BigInt({value}i128)"));
        }
        let cleaned = match fraction {
            Some(fraction) => format!("{whole}.{fraction}").replace('_', ""),
            None => whole.replace('_', ""),
        };
        // The literal's own recorded type, else the type of the POSITION it
        // fills. Without the second, `Id::new(0)` against `n: u32` emitted
        // `(0i32)` and rustc refused the argument — JavaScript has one numeric
        // type and never had to ask.
        // The expectation is consulted only when it names a NUMERIC scalar: a
        // literal inside a `List<i32>` initializer inherits the list's own
        // expectation otherwise, and `(1Vec<i32>)` is not a Rust literal.
        let expected_scalar = self.expected_type.filter(|type_id| {
            self.resolve(*type_id)
                .and_then(|resolved| match resolved {
                    Type::Struct(struct_id, _) => self.program.structs.get(struct_id),
                    _ => None,
                })
                .and_then(|declaration| scalar_type(declaration.name))
                .is_some_and(|scalar| scalar != "vilan_rt::Str")
        });
        // Where the POSITION declares a numeric scalar and the literal's own
        // record says a DIFFERENT one, the position wins. The record for a
        // literal is advisory — JavaScript has one numeric type, so nothing on
        // that backend ever had to agree — and the position is a Rust
        // signature the emission has to satisfy. `number-math.vl`'s
        // `16f.as_f32().clamp(0f.as_f32(), 4f.as_f32())` is the shape: `0f` is
        // recorded `f32` (from the clamp argument it eventually fills) while
        // the `as_f32` instance selected for it takes `f64`, and emitting the
        // record gave rustc `expected &f64, found &f32`.
        let own = self.type_of(id).filter(|type_id| {
            expected_scalar.is_none_or(|expected| {
                self.rust_type_key_matches(*type_id, expected) || !self.is_numeric_scalar(*type_id)
            })
        });
        let rendered = match own
            .or(expected_scalar)
            .and_then(|type_id| self.rust_type(type_id, span).ok())
        {
            Some(rust) => rust,
            None => match suffix {
                Some(suffix) => scalar_type(suffix).unwrap_or("i32").to_string(),
                None => {
                    if cleaned.contains('.') {
                        "f64".to_string()
                    } else {
                        "i32".to_string()
                    }
                }
            },
        };
        // A literal with a fraction is a FLOAT, whatever a stale or absent type
        // entry says: `3.5i32` is not a Rust literal at all.
        let rendered = if (fraction.is_some()
            || matches!(suffix, Some("f") | Some("f32") | Some("f64")))
            && !matches!(rendered.as_str(), "f32" | "f64")
        {
            "f64".to_string()
        } else {
            rendered
        };
        if rendered == "f64" || rendered == "f32" {
            let body = if cleaned.contains('.') || cleaned.contains('e') || cleaned.contains('E') {
                cleaned
            } else {
                format!("{cleaned}.0")
            };
            return Ok(format!("({body}{rendered})"));
        }
        if !is_integer_type(&rendered) {
            return Err(unsupported(
                &format!("a numeric literal typed `{rendered}`"),
                span,
            ));
        }
        Ok(format!("({cleaned}{rendered})"))
    }

    fn binary(
        &mut self,
        id: Id,
        op: BinaryOp,
        left: Id,
        right: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        // F20: an OVERLOADED operator is a call to the impl's member, which is
        // what the analyzer already resolved it to — the same record the JS
        // emitter reads, so the two backends dispatch to one answer rather than
        // to two opinions of it. The monomorphisation channel is
        // `call_substitution`'s, keyed on the BINARY expression's own id, which
        // is where a method call's substitution is recorded.
        if let Some(&member_id) = self.program.binary_op_dispatch.get(&id) {
            let substitution = self.call_substitution(id, member_id, &[]);
            let instance = self.ensure_function(member_id, &substitution)?;
            let mut prelude = String::new();
            // F131: the operands are positioned against the member's
            // parameters under THIS binding, as a direct call's arguments are
            // — `grid == [[1, 2], [3, 4]]` reaches `impl [type T: PartialEq;
            // const N]`'s `eq(self, b: [T; N])`, and its inner literals met an
            // unbound `T` and rendered `vec![..]`.
            self.argument_substitution = Some(substitution);
            let arguments = self.call_arguments(
                member_id,
                Some(&instance.name),
                &[left, right],
                depth,
                &mut prelude,
            );
            self.argument_substitution = None;
            let arguments = arguments?;
            let call = Self::with_argument_prelude(
                prelude,
                format!("{}({})", instance.name, arguments.join(", ")),
            );
            // `a != b` dispatches to `eq` and negates: an impl provides `eq`,
            // and `ne` is its `!eq` default.
            return Ok(if matches!(op, BinaryOp::NotEq) {
                format!("!({call})")
            } else {
                call
            });
        }
        // An operator over a GENERIC operand (`a != b` with `a: T`, `T:
        // PartialEq`) is a re-dispatch the analyzer recorded on the binary
        // expression — on the constraint, or on the type a trait default is
        // specialized for — exactly as the JS emitter reads it. Where the
        // concrete type's member is a FUNCTION (a struct's `eq`, written or
        // derived) it is called: Rust's own `==` over the emitted struct is
        // its derived structural equality, which is not the program's when the
        // impl is written (`impl Loose with PartialEq` comparing one field —
        // the base answered `true` where JS answered `false`, through every
        // generic `==`, a `List`'s, an `Option`'s and a tuple's). A scalar's
        // member is an intrinsic or a host binding, and keeps the operator.
        let generic = match self.program.generic_dispatch.get(&id).copied() {
            Some(GenericDispatch::OnConstraint(constraint_id, member)) => {
                Some((self.concrete(constraint_id), member))
            }
            Some(GenericDispatch::OnType(recorded, member)) => recorded
                .or(self.current_self_type)
                .map(|type_id| (self.concrete(type_id), member)),
            None => None,
        };
        if let Some((concrete, member)) = generic
            && self.is_grounded(concrete)
            && !self.compares_natively(concrete)
        {
            let preferred = self.program.bound_dispatch_traits.get(&id).cloned();
            if let Some(dispatch @ NativeDispatch::Call(_)) =
                self.resolve_dispatch(concrete, member, &[], preferred, span)?
            {
                let call = self.emit_dispatch(dispatch, &[left, right], depth, span)?;
                return Ok(if matches!(op, BinaryOp::NotEq) {
                    format!("!({call})")
                } else {
                    call
                });
            }
        }
        // `str + str` is a concatenation, which is a runtime call natively
        // rather than an operator — and an INTERPOLATION is a chain of them
        // whose right halves are whatever was interpolated, rendered. The
        // rendering of a scalar is its `console.log` form on both backends,
        // which is what makes the substitution sound; anything else goes
        // through a user `render` this slice does not monomorphise, so it is
        // refused rather than guessed at.
        // `str + str` is a concatenation, which is a runtime call natively
        // rather than an operator. EITHER side answering `str` makes it one:
        // inside a trait default `self.describe() + "!"` has a left operand
        // whose callee is only known once the default is specialized, so the
        // left side carries no type at all and the literal on the right is the
        // whole evidence. The other side is then rendered AS a string — its
        // `console.log` form, which is what makes the substitution sound for a
        // scalar; anything else goes through a user `render`, which is refused
        // rather than guessed at.
        // An `is`-test that CAPTURES, to the left of `&&`. See
        // [`Emitter::conjunction`].
        if matches!(op, BinaryOp::And) {
            let mut conjuncts = Vec::new();
            self.flatten_conjunction(id, &mut conjuncts);
            if conjuncts
                .iter()
                .any(|conjunct| self.is_condition_captures(*conjunct).is_some())
            {
                return self.conjunction(&conjuncts, depth);
            }
        }
        let concatenates = matches!(op, BinaryOp::Add)
            && (self.is_str_expr(left) || self.is_str_expr(right) || self.is_str(id));
        if concatenates {
            let left_text = self.as_string(left, None, depth, span)?;
            let right_text = self.as_string(right, Some(id), depth, span)?;
            return Ok(format!("vilan_rt::str_concat(&{left_text}, &{right_text})"));
        }
        let symbol = match op {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Rem => "%",
            BinaryOp::Shl => "<<",
            BinaryOp::Shr => ">>",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitXor => "^",
            BinaryOp::BitOr => "|",
            BinaryOp::Eq => "==",
            BinaryOp::NotEq => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::Gt => ">",
            BinaryOp::LtEq => "<=",
            BinaryOp::GtEq => ">=",
            BinaryOp::And => "&&",
            BinaryOp::Or => "||",
            BinaryOp::UShr => return Err(unsupported("the `>>>` operator", span)),
        };
        // An operand that is a LOANED parameter is a `&T` natively, and Rust's
        // `PartialEq`/`PartialOrd` are not implemented across the reference
        // (`&i32 == i32`). `value_of` is the rule already written for this —
        // rule 1's copy at a loaned read — so both operands go through it, and
        // `std::compare`'s `impl i32 with PartialEq { fun eq(self, b: i32) {
        // self == b } }` compiles for every scalar it is specialized at.
        //
        // A numeric operand's POSITION is its partner's type (B370's law, on
        // the operator path): both sides of `+`, `==`, `<` … are one type in
        // vilan, so an unsuffixed literal beside a `u32` IS a `u32`. The
        // literal's own record is advisory ([`Emitter::number_literal`]) and a
        // comparison inherits no numeric expectation at all — its result is a
        // `bool` — so `unit >= 65` over a `u32` emitted `65i32` and rustc
        // refused `std::string`'s `to_lowercase_ascii`. An inherited numeric
        // expectation (an arithmetic result's) still wins, and a partner that
        // is itself a bare literal says nothing (its record is the advisory
        // one). The shifts are left alone: a shift COUNT is its own type.
        let is_shift = matches!(op, BinaryOp::Shl | BinaryOp::Shr);
        // F54: a comparison or a logical operator answers a `bool`, so the
        // expectation around it is never its operands' — it belongs to the
        // position the `bool` lands in, or, in `let two = if n > 2 { 1 } else
        // { 2 }`, to the `if`'s VALUE: `2` took the arms' `i32` against an
        // `n: u53` and rustc refused `u64 > i32`. The operands are rendered
        // with it cleared, each at its partner's type.
        let answers_bool = matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::Gt
                | BinaryOp::LtEq
                | BinaryOp::GtEq
                | BinaryOp::And
                | BinaryOp::Or
        );
        let saved_expected = if answers_bool {
            self.expected_type.take()
        } else {
            self.expected_type
        };
        let inherited = self
            .expected_type
            .filter(|type_id| self.is_numeric_scalar(*type_id));
        let partner_position = |emitter: &Self, partner: Id| {
            if is_shift || inherited.is_some() {
                return None;
            }
            emitter.numeric_type_of(partner)
        };
        // Two operands of DIFFERENT numeric widths — `cells.len() * weight`,
        // a `usize` beside an `i32` — are no Rust operator at all, and rustc
        // refused the build. The analyzer admits the pair (filed with Order
        // 48's finds; capture-clones.vl is the corpus program), so the shape
        // is refused here by name until it is the analyzer's refusal too.
        if !is_shift
            && let (Some(left_type), Some(right_type)) =
                (self.numeric_type_of(left), self.numeric_type_of(right))
        {
            let left_rendered = self.rust_type(left_type, span)?;
            let right_rendered = self.rust_type(right_type, span)?;
            if left_rendered != right_rendered {
                return Err(unsupported(
                    &format!(
                        "an operator over two numeric types (`{left_rendered}` and \
                         `{right_rendered}`), which the analyzer admitted without a conversion"
                    ),
                    span,
                ));
            }
        }
        let left_position = partner_position(self, right);
        let right_position = partner_position(self, left);
        let left_text = match left_position {
            Some(position) => self.value_of_expecting(left, Some(position), depth),
            None => self.value_of(left, depth),
        };
        let right_text = match right_position {
            Some(position) => self.value_of_expecting(right, Some(position), depth),
            None => self.value_of(right, depth),
        };
        self.expected_type = saved_expected;
        let (left_text, right_text) = (left_text?, right_text?);
        Ok(format!("({left_text} {symbol} {right_text})"))
    }

    /// The numeric scalar type an operand EVALUATES to, where something other
    /// than a bare literal says so — its own record, else (for arithmetic,
    /// which carries no record at its joints) the first operand that has one.
    /// `None` for a bare literal: its record is the advisory one
    /// ([`Emitter::number_literal`]), so it cannot be a partner's evidence.
    fn numeric_type_of(&self, id: Id) -> Option<TypeId> {
        let _guard = vilan_core::util::RecursionGuard::enter()?;
        match self.program.entity_map.get(&id) {
            Some(Expr::Number(..)) => None,
            Some(&Expr::Binary(op, left, right))
                if matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Sub
                        | BinaryOp::Mul
                        | BinaryOp::Div
                        | BinaryOp::Rem
                        | BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                ) && !self.program.binary_op_dispatch.contains_key(&id) =>
            {
                self.type_of(id)
                    .filter(|type_id| self.is_numeric_scalar(*type_id))
                    .or_else(|| self.numeric_type_of(left))
                    .or_else(|| self.numeric_type_of(right))
            }
            Some(&Expr::Unary('-', operand)) => self.numeric_type_of(operand),
            _ => self
                .type_of(id)
                .filter(|type_id| self.is_numeric_scalar(*type_id)),
        }
    }

    /// The conjuncts of a `&&` chain, left to right.
    ///
    /// `&&` is left-associative, so `a && b && c` is `((a && b) && c)` and the
    /// conjuncts are the leaves of that spine.
    fn flatten_conjunction(&self, id: Id, out: &mut Vec<Id>) {
        match self.program.entity_map.get(&id) {
            Some(Expr::Binary(BinaryOp::And, left, right))
                if !self.program.binary_op_dispatch.contains_key(&id) =>
            {
                let (left, right) = (*left, *right);
                self.flatten_conjunction(left, out);
                self.flatten_conjunction(right, out);
            }
            _ => out.push(id),
        }
    }

    /// A `&&` chain in which some conjunct is an `is`-test that CAPTURES.
    ///
    /// `matches!` binds nothing, so the emission `is_test` writes dropped every
    /// capture on the floor and the reads to its right named a binding rustc
    /// had never seen — an emitted program that does not build, which is worse
    /// than a refusal (`derive-json.vl` and `json-roundtrip.vl` both write the
    /// shape, and both were held behind an earlier refusal until `std::json`
    /// went native). `if` had the same problem and answers it with `if let`;
    /// this is the same answer one level down:
    ///
    /// ```text
    /// `p is Ok(let v) && f(v)`  →  `match p { Ok(v) => f(v), _ => false }`
    /// ```
    ///
    /// which is exactly what `&&` means when its left operand binds — the
    /// short-circuit IS the `_` arm, and B215's rule ("a capture binds nothing
    /// after the test that made it") is the scope of the arm.
    ///
    /// Everything to the RIGHT of a capturing conjunct goes inside that arm,
    /// which is why this takes the whole flattened chain rather than one
    /// `Binary` node: `a is P(let x) && b && x.f` is `((a is P && b) && x.f)`
    /// as a tree, and nesting per node would have left `x.f` outside.
    fn conjunction(&mut self, conjuncts: &[Id], depth: usize) -> Result<String, Error> {
        let Some((&first, rest)) = conjuncts.split_first() else {
            return Ok("true".to_string());
        };
        if rest.is_empty() {
            return self.expression(first, depth);
        }
        let Some((subject, pattern, bindings)) = self.is_condition_captures(first) else {
            let left = self.expression(first, depth)?;
            let right = self.conjunction(rest, depth)?;
            return Ok(format!("({left} && {right})"));
        };
        // The same copy `if let` takes (F20): a pattern over a PLACE binds its
        // captures by reference under Rust's default binding modes, and a
        // capture is a copy by rule 1.
        let subject_text = self.expression(subject, depth)?;
        let subject_text = self.copy_a_pattern_subject(subject, subject_text);
        let subject_type = self.settled_value_type(subject);
        let pattern_text = self.pattern(&pattern, subject_type, self.span_of(first))?;
        for binding in &bindings {
            self.is_captures.insert(*binding);
        }
        let rest_text = self.conjunction(rest, depth);
        for binding in &bindings {
            self.is_captures.remove(binding);
        }
        Ok(format!(
            "match {subject_text} {{ {pattern_text} => {}, _ => false }}",
            rest_text?
        ))
    }

    /// One operand of a concatenation, rendered as a `str`.
    ///
    /// `concat` names the enclosing binary expression for the RIGHT operand,
    /// which is where the analyzer records a render dispatch (B176): `"v=" +
    /// value` with `value: T` bounded to a trait providing `to_string` is
    /// ADMITTED, so the emission owes the operand that impl's answer and not
    /// the value's runtime shape.
    fn as_string(
        &mut self,
        id: Id,
        concat: Option<Id>,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(&(constraint_id, trait_id)) =
            concat.and_then(|concat| self.program.concat_render_dispatch.get(&concat))
            && let Some(&bound) = self.current_substitution.get(&constraint_id)
        {
            let concrete = self.concrete(bound);
            // Never-silent (B55's pattern): falling through here would emit the
            // very raw rendering this channel exists to replace, and the
            // program would print the wrong string.
            let Some(dispatch) = self.resolve_dispatch(
                concrete,
                RENDER_MEMBER,
                &[],
                Some((trait_id, Vec::new())),
                span,
            )?
            else {
                return Err(unsupported(
                    "a concatenation whose operand's `to_string` bound resolves to no impl",
                    span,
                ));
            };
            return self.emit_dispatch(dispatch, &[id], depth, span);
        }
        let text = self.expression(id, depth)?;
        // F36: a generic call's result is judged at the type THIS call binds
        // its parameter to — `i"{cell.get()}"` over a `SignalCell<i32>` is an
        // `i32` here, where the record says `T` and the operand was refused.
        let settled = self.settled_value_type(id);
        if self.is_str_expr(id) || settled.is_some_and(|type_id| self.is_str_type(type_id)) {
            return Ok(text);
        }
        // F125: a `BigInt` renders as `String(big)` — its digits, where its
        // `console.log` form (`js_of`) carries node's `n`. An operator's
        // result (`i"{big * big}"`) took the scalar arm below and printed
        // `144n` against JS's `144`, silently.
        if self.holds_a_bigint(id, settled) {
            return Ok(format!("vilan_rt::bigint_text(&({text}))"));
        }
        // A scalar renders as its `console.log` form, which is the same string
        // on both backends. So does an operand whose type this emitter cannot
        // see at all — which happens for exactly one shape, a call inside a
        // trait default whose callee the specialization picks, and whose real
        // type is the `str` the analyzer already checked. `js_of` of a `str` is
        // that `str`, so the two cases share an answer.
        if self.is_scalar_expr(id)
            || settled.is_some_and(|type_id| self.is_scalar_type(type_id))
            || self.type_of(id).is_none()
        {
            return Ok(format!("vilan_rt::js_of(&({text}))"));
        }
        Err(unsupported(
            "an interpolation of a value with its own `render`",
            span,
        ))
    }

    /// A computed `const` value as a Rust expression of `type_id`'s type.
    ///
    /// The value arrives in the JS backend's LAYOUT, because the const world
    /// computed it there, and the declared type is what reads it back: a
    /// string, a boolean, a number at the declared width, a `List` of those —
    /// and (F98) every aggregate built of them. A struct is the array of its
    /// fields, a tuple the flat run of its slots (a nested tuple spliced in),
    /// an enum `[variant, ..payload]` (`Option`'s `Some` is variant 0), and
    /// std's `NativeMap` — the table under `HashMap`/`HashSet`, and so under
    /// `std::web::style`'s `Style` — a JS `Map` keyed by canonical `Hash`es.
    /// A `Map`/`Set` const, `undefined`, a `BigInt` and G24's closure
    /// snapshot are refused by name until a program on the native path
    /// reaches one.
    fn const_value(
        &mut self,
        value: &vilan_core::interpreter::ConstValue,
        type_id: Option<TypeId>,
        span: Span,
    ) -> Result<String, Error> {
        use vilan_core::interpreter::ConstValue;
        let resolved = type_id.map(|type_id| self.deeply_resolved(type_id));
        let shape = resolved.and_then(|type_id| self.resolve(type_id)).cloned();
        match (value, shape) {
            // A `const` call of a `void` function — `const preflight()`, run
            // for the assets it mints — answers `undefined` on JS: the unit.
            (ConstValue::Undefined, _)
                if resolved.is_none_or(|type_id| {
                    self.rust_type(type_id, span)
                        .is_ok_and(|rendered| rendered == "()")
                }) =>
            {
                Ok("()".to_string())
            }
            // A `Hash` is a JS primitive in a `const` value (B711 S3b: an
            // entry step's), natively the runtime's enum over it.
            (
                ConstValue::Str(_) | ConstValue::Number(_) | ConstValue::Bool(_) | ConstValue::Null,
                _,
            ) if resolved.is_some_and(|type_id| {
                self.rust_type(type_id, span)
                    .is_ok_and(|rendered| rendered == "vilan_rt::Hash")
            }) =>
            {
                const_hash(value).ok_or_else(|| unsupported("a `const` hash of no primitive", span))
            }
            (ConstValue::Str(text), _) => Ok(format!("vilan_rt::str_new({text:?})")),
            (ConstValue::Bool(value), _) => Ok(value.to_string()),
            (ConstValue::Number(number), _) => {
                // With no type anywhere, the literal's own default: an integral
                // value is an `i32` and a fractional one an `f64`, as an
                // unsuffixed literal is.
                let rendered = match resolved {
                    Some(type_id) => self.rust_type(type_id, span)?,
                    None if number.fract() == 0.0 => "i32".to_string(),
                    None => "f64".to_string(),
                };
                if scalar_type(&rendered).is_none()
                    && !is_integer_type(&rendered)
                    && rendered != "f64"
                    && rendered != "f32"
                {
                    return Err(unsupported("a `const` number of a non-scalar type", span));
                }
                Ok(format!("(({number:?}f64) as {rendered})"))
            }
            (ConstValue::Array(items), Some(Type::Tuple(elements, _))) => {
                let mut cursor = 0;
                let rendered = self.const_tuple(items, &mut cursor, &elements, span)?;
                Ok(rendered)
            }
            (ConstValue::Array(items), Some(Type::Array(element, length_id))) => {
                let mut parts = Vec::new();
                for item in items {
                    parts.push(self.const_value(item, Some(element), span)?);
                }
                let length = self.array_length_at(length_id, span)?;
                if self.array_lives_on_the_heap(element, length_id) {
                    return Ok(format!(
                        "vilan_rt::HeapArray::<_, {length}>::from_vec(vec![{}])",
                        parts.join(", ")
                    ));
                }
                Ok(format!("[{}]", parts.join(", ")))
            }
            (ConstValue::Array(items), Some(Type::Struct(struct_id, arguments))) => {
                let Some(declaration) = self.program.structs.get(&struct_id).cloned() else {
                    return Err(unsupported("a `const` value of an unresolved struct", span));
                };
                if declaration.external {
                    if declaration.name == "NativeMap" {
                        return self.const_native_map(items, &arguments, span);
                    }
                    if declaration.name != "List" {
                        return Err(unsupported(
                            &format!("a `const` value of the host type `{}`", declaration.name),
                            span,
                        ));
                    }
                    let element = arguments.first().copied();
                    let mut parts = Vec::new();
                    for item in items {
                        parts.push(self.const_value(item, element, span)?);
                    }
                    return Ok(format!("vec![{}]", parts.join(", ")));
                }
                self.const_struct(struct_id, &arguments, items, span)
            }
            (ConstValue::Array(items), Some(Type::Enum(enum_id, arguments))) => {
                self.const_variant(enum_id, &arguments, items, span)
            }
            (ConstValue::Array(items), None) => {
                let mut parts = Vec::new();
                for item in items {
                    parts.push(self.const_value(item, None, span)?);
                }
                Ok(format!("vec![{}]", parts.join(", ")))
            }
            (ConstValue::Map(entries), Some(Type::Struct(struct_id, arguments)))
                if self
                    .program
                    .structs
                    .get(&struct_id)
                    .is_some_and(|declaration| {
                        declaration.external && declaration.name == "HashTable"
                    }) =>
            {
                let element = arguments.first().copied();
                let mut inserts = String::new();
                for (key, item) in entries {
                    let key = match key {
                        ConstValue::Str(text) => {
                            format!("vilan_rt::Hash::Text(vilan_rt::str_new({text:?}))")
                        }
                        ConstValue::Number(number) => {
                            format!("vilan_rt::Hash::Number({number:?}f64)")
                        }
                        ConstValue::Bool(value) => format!("vilan_rt::Hash::Bool({value})"),
                        ConstValue::Null => "vilan_rt::Hash::Null".to_string(),
                        _ => return Err(unsupported("a `const` map keyed by a non-scalar", span)),
                    };
                    let item = self.const_value(item, element, span)?;
                    let _ = write!(inserts, "__table.insert({key}, {item}); ");
                }
                Ok(format!(
                    "{{ let mut __table = vilan_rt::Map::new(); {inserts}__table }}"
                ))
            }
            _ => Err(unsupported(
                "a `const` value that is not plain data or an aggregate of it (a `Map`/`Set` \
                 const, `undefined`, a `BigInt`, a closure snapshot)",
                span,
            )),
        }
    }

    /// M191: a `NativeMap<K, V>` const is the JS pair `[ map, pending ]`, the
    /// map each hash to its `[ key, slot ]` entry. Each held entry is inserted
    /// under its hash; a tombstone (a `None` slot the const world left pending)
    /// is the removal it would settle to.
    fn const_native_map(
        &mut self,
        items: &[vilan_core::interpreter::ConstValue],
        arguments: &[TypeId],
        span: Span,
    ) -> Result<String, Error> {
        use vilan_core::interpreter::ConstValue;
        let Some(ConstValue::Map(entries)) = items.first() else {
            return Err(unsupported("a `const` table that is not a map", span));
        };
        let (key_type, value_type) = (arguments.first().copied(), arguments.get(1).copied());
        let mut inserts = String::new();
        for (hash, entry) in entries {
            let hash = match hash {
                ConstValue::Str(text) => {
                    format!("vilan_rt::Hash::Text(vilan_rt::str_new({text:?}))")
                }
                ConstValue::Number(number) => {
                    format!("vilan_rt::Hash::Number({number:?}f64)")
                }
                ConstValue::Bool(value) => format!("vilan_rt::Hash::Bool({value})"),
                ConstValue::Null => "vilan_rt::Hash::Null".to_string(),
                _ => return Err(unsupported("a `const` map keyed by a non-scalar", span)),
            };
            let ConstValue::Array(entry) = entry else {
                return Err(unsupported(
                    "a `const` table entry that is not a pair",
                    span,
                ));
            };
            let (Some(key), Some(ConstValue::Array(slot))) = (entry.first(), entry.get(1)) else {
                return Err(unsupported(
                    "a `const` table entry that is not a pair",
                    span,
                ));
            };
            let held = match (slot.first(), slot.get(1)) {
                (Some(ConstValue::Number(tag)), Some(value)) if *tag == 0.0 => value,
                _ => continue,
            };
            let key = self.const_value(key, key_type, span)?;
            let value = self.const_value(held, value_type, span)?;
            let _ = write!(inserts, "__table.insert({hash}, {key}, {value}); ");
        }
        Ok(format!(
            "{{ let mut __table = vilan_rt::NativeMap::new(); {inserts}__table }}"
        ))
    }

    /// F98: a `const` struct — its fields, in declaration order, are the
    /// array's slots, each read at the field's type under the instance.
    fn const_struct(
        &mut self,
        struct_id: Id,
        arguments: &[TypeId],
        items: &[vilan_core::interpreter::ConstValue],
        span: Span,
    ) -> Result<String, Error> {
        let declaration = self
            .program
            .structs
            .get(&struct_id)
            .cloned()
            .ok_or_else(|| unsupported("a `const` value of an unresolved struct", span))?;
        if items.len() != declaration.fields.len() {
            return Err(unsupported(
                &format!(
                    "a `const` `{}` whose layout this backend cannot read",
                    declaration.name
                ),
                span,
            ));
        }
        let name = self.ensure_struct(struct_id, arguments, span)?.name;
        let entries =
            self.nominal_entries(&declaration.generic_parameter_constraint_ids, arguments);
        let saved = self.enter_substitution(entries);
        let mut fields = Vec::new();
        let mut failed = None;
        for (field, item) in declaration.fields.iter().zip(items) {
            match self.const_value(item, Some(field.type_id), span) {
                Ok(value) => fields.push(format!("{}: {value}", sanitize(field.name))),
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
        }
        self.current_substitution = saved;
        if let Some(error) = failed {
            return Err(error);
        }
        // B711 S1b: a `const` key (`const Task.meta.owner`) is its path; its
        // access is rebuilt from the path's positions over its root type.
        if self.program.key_struct_id == Some(struct_id)
            || self.program.maybe_key_struct_id == Some(struct_id)
        {
            let positions = const_key_steps(items).ok_or_else(|| {
                unsupported("a `const` key whose path this backend cannot read", span)
            })?;
            let access = self.key_access_from_positions(struct_id, arguments, &positions, span)?;
            fields.push(format!("{KEY_ACCESS}: {access}"));
        }
        Ok(format!("{name} {{ {} }}", fields.join(", ")))
    }

    /// F98: a `const` tuple — the flat run of its slots from `cursor`, a
    /// nested tuple element consuming its own slots (the JS layout splices
    /// it).
    fn const_tuple(
        &mut self,
        items: &[vilan_core::interpreter::ConstValue],
        cursor: &mut usize,
        elements: &[TypeId],
        span: Span,
    ) -> Result<String, Error> {
        let mut parts = Vec::new();
        for element in elements {
            let element = self.deeply_resolved(*element);
            if let Some(Type::Tuple(inner, _)) = self.resolve(element).cloned() {
                parts.push(self.const_tuple(items, cursor, &inner, span)?);
                continue;
            }
            let Some(item) = items.get(*cursor) else {
                return Err(unsupported("a `const` tuple shorter than its type", span));
            };
            *cursor += 1;
            parts.push(self.const_value(item, Some(element), span)?);
        }
        Ok(format!("({},)", parts.join(", ")))
    }

    /// F98: a `const` enum value — `[variant, ..payload]`, the payload read
    /// at the variant's types under the instance. `bool` and a backed enum
    /// never arrive here: their values are the literal itself.
    fn const_variant(
        &mut self,
        enum_id: Id,
        arguments: &[TypeId],
        items: &[vilan_core::interpreter::ConstValue],
        span: Span,
    ) -> Result<String, Error> {
        use vilan_core::interpreter::ConstValue;
        let Some(ConstValue::Number(index)) = items.first() else {
            return Err(unsupported(
                "a `const` enum value with no variant tag",
                span,
            ));
        };
        let index = *index as usize;
        let payload_types = self.variant_payload_types(enum_id, index, arguments);
        let path = self.variant_path(enum_id, index, arguments, span)?;
        if payload_types.is_empty() {
            return Ok(path);
        }
        let mut cursor = 1;
        let mut parts = Vec::new();
        for payload in payload_types {
            if let Some(Type::Tuple(inner, _)) = self.resolve(payload).cloned() {
                parts.push(self.const_tuple(items, &mut cursor, &inner, span)?);
                continue;
            }
            let Some(item) = items.get(cursor) else {
                return Err(unsupported(
                    "a `const` enum value shorter than its variant",
                    span,
                ));
            };
            cursor += 1;
            parts.push(self.const_value(item, Some(payload), span)?);
        }
        Ok(format!("{path}({})", parts.join(", ")))
    }

    /// Whether an expression is a `str` — by its resolved type where it has
    /// one, and structurally where it does not (a literal, or a concatenation
    /// whose left half is one). The concatenation chain an interpolation
    /// desugars to carries a type on none of its joints.
    fn is_str_expr(&self, id: Id) -> bool {
        if self.is_str(id) {
            return true;
        }
        match self.program.entity_map.get(&id) {
            Some(Expr::String(_)) | Some(Expr::MultilineString(_)) => true,
            Some(Expr::Binary(BinaryOp::Add, left, _)) => self.is_str_expr(*left),
            _ => false,
        }
    }

    /// Whether an expression's type is a scalar primitive — the set whose
    /// `render` and whose `console.log` rendering are the same string.
    fn is_scalar_expr(&self, id: Id) -> bool {
        self.type_of(id)
            .is_some_and(|type_id| self.is_scalar_type(type_id))
    }

    /// [`Self::is_scalar_expr`] for a type in hand.
    fn is_scalar_type(&self, type_id: TypeId) -> bool {
        match self.resolve(type_id) {
            Some(Type::Struct(struct_id, _)) => {
                self.program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| {
                        scalar_type(declaration.name).is_some() && declaration.name != "str"
                    })
            }
            Some(Type::Enum(enum_id, _)) => self.program.bool_enum_id == Some(*enum_id),
            _ => false,
        }
    }

    /// F122: whether a `[element; length]` lives on the heap natively — its
    /// estimated size past [`HEAP_ARRAY_BYTES`]. Read under the substitution
    /// in force, so an instance and its call site, which see the same
    /// concrete element, always agree on the rendering.
    fn array_lives_on_the_heap(&mut self, element: TypeId, length: TypeId) -> bool {
        match self.array_length(length) {
            Some(length) => self.heap_array_at(element, length),
            None => false,
        }
    }

    /// [`Self::array_lives_on_the_heap`] at a length already known.
    fn heap_array_at(&mut self, element: TypeId, length: usize) -> bool {
        let element = self.estimated_size(element, &mut Vec::new());
        element.saturating_mul(length) > HEAP_ARRAY_BYTES
    }

    /// The number an array length id holds under the instance's substitution
    /// (array-lengths.md §3: a `Type::Length`, or a length parameter the
    /// instance binds to one); `None` while it is still a parameter.
    fn array_length(&self, length: TypeId) -> Option<usize> {
        match self.resolve(length) {
            Some(Type::Length(length)) => Some(*length),
            _ => None,
        }
    }

    /// [`Self::array_length`] where the emission needs the number: a length no
    /// substitution reached is refused by name rather than guessed.
    fn array_length_at(&self, length: TypeId, span: Span) -> Result<usize, Error> {
        self.array_length(length)
            .ok_or_else(|| unsupported("an array whose length did not resolve to a number", span))
    }

    /// F122: the bytes a value of `type_id` takes inline natively, ESTIMATED
    /// from its vilan type (rustc's layout is not known here): a scalar its
    /// width, a `str` or a `BigInt` 16, a `List` 24, a counted handle or a
    /// closure a pointer or two, a struct or tuple the sum of its parts, an
    /// enum its largest variant plus a tag, an inline array its element times
    /// its length (a heap one a pointer). Deterministic per type, which is all
    /// the threshold needs; a type met again inside itself counts a pointer.
    fn estimated_size(&mut self, type_id: TypeId, visiting: &mut Vec<TypeId>) -> usize {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return 8;
        };
        let type_id = self.concrete(type_id);
        if visiting.contains(&type_id) {
            return 8;
        }
        let Some(resolved) = self.resolve(type_id).cloned() else {
            return 8;
        };
        visiting.push(type_id);
        let size = match resolved {
            Type::Void | Type::Never => 0,
            Type::Struct(struct_id, arguments) => {
                let Some(declaration) = self.program.structs.get(&struct_id).cloned() else {
                    visiting.pop();
                    return 8;
                };
                if declaration.external {
                    match declaration.name {
                        "i8" | "u8" => 1,
                        "i16" | "u16" => 2,
                        "i32" | "u32" | "f32" => 4,
                        "i53" | "u53" | "f64" | "usize" => 8,
                        "str" | "BigInt" => 16,
                        "List" => 24,
                        _ => 16,
                    }
                } else {
                    let entries = self
                        .nominal_entries(&declaration.generic_parameter_constraint_ids, &arguments);
                    let mut total = 0usize;
                    for field in &declaration.fields {
                        let field_type = self.substituted(field.type_id, &entries);
                        total = total.saturating_add(self.estimated_size(field_type, visiting));
                    }
                    total
                }
            }
            Type::Enum(enum_id, arguments) => {
                if self.program.bool_enum_id == Some(enum_id) {
                    1
                } else if let Some(declaration) = self.program.enums.get(&enum_id).cloned() {
                    let entries = self
                        .nominal_entries(&declaration.generic_parameter_constraint_ids, &arguments);
                    let mut largest = 0usize;
                    for variant in &declaration.variants {
                        let mut payload = 0usize;
                        for data in &variant.data_type_ids {
                            let data = self.substituted(*data, &entries);
                            payload = payload.saturating_add(self.estimated_size(data, visiting));
                        }
                        largest = largest.max(payload);
                    }
                    largest.saturating_add(8)
                } else {
                    8
                }
            }
            Type::Tuple(elements, _) => {
                let mut total = 0usize;
                for element in elements {
                    total = total.saturating_add(self.estimated_size(element, visiting));
                }
                total
            }
            Type::Array(element, length) => {
                if self.array_lives_on_the_heap(element, length) {
                    8
                } else {
                    let length = self.array_length(length).unwrap_or(0);
                    self.estimated_size(element, visiting)
                        .saturating_mul(length)
                }
            }
            Type::Closure(..) | Type::Function(_) | Type::Dyn(..) => 16,
            _ => 8,
        };
        visiting.pop();
        size
    }

    /// F125: whether `id`'s value is a `BigInt` — by its settled or recorded
    /// type, or, for an operator's result (which records no type of its
    /// own), by its operand: `big * big`, `-big`, `big << 2` are `BigInt`s.
    fn holds_a_bigint(&mut self, id: Id, settled: Option<TypeId>) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        if settled
            .into_iter()
            .chain(self.type_of(id))
            .any(|type_id| self.is_bigint_type(type_id))
        {
            return true;
        }
        match self.program.entity_map.get(&id) {
            Some(&Expr::Binary(
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Rem
                | BinaryOp::Shl
                | BinaryOp::Shr
                | BinaryOp::BitAnd
                | BinaryOp::BitXor
                | BinaryOp::BitOr,
                left,
                _,
            )) if self.type_of(id).is_none() => {
                let settled = self.settled_value_type(left);
                self.holds_a_bigint(left, settled)
            }
            Some(&Expr::Unary('-', operand)) if self.type_of(id).is_none() => {
                let settled = self.settled_value_type(operand);
                self.holds_a_bigint(operand, settled)
            }
            _ => false,
        }
    }

    /// Whether `type_id` is std's `BigInt` (`vilan_rt::BigInt`, an `i128`).
    fn is_bigint_type(&self, type_id: TypeId) -> bool {
        matches!(
            self.resolve(type_id),
            Some(Type::Struct(struct_id, _))
                if self.program.structs.get(struct_id).is_some_and(|declaration| {
                    declaration.external && declaration.name == "BigInt"
                })
        )
    }

    fn is_str(&self, id: Id) -> bool {
        self.type_of(id)
            .is_some_and(|type_id| self.is_str_type(type_id))
    }

    /// [`Self::is_str`] for a type in hand.
    fn is_str_type(&self, type_id: TypeId) -> bool {
        matches!(
            self.resolve(type_id),
            Some(Type::Struct(struct_id, _))
                if self.program.structs.get(struct_id).is_some_and(|declaration| declaration.name == "str")
        )
    }

    /// The type an operand's VALUE has at this site (F36): its recorded type,
    /// except where that record is still the CALLEE's own generic parameter —
    /// `cell.get()` records `SignalCell<T>::get`'s `T` — in which case it is
    /// that parameter as this call binds it, through the same substitution the
    /// call itself is emitted under ([`Self::call_substitution`]).
    ///
    /// F106: a record that NAMES the callee's parameter anywhere inside it —
    /// `wrap(3)` recording `Maybe<T>` — is the whole type rebuilt under that
    /// substitution, when that closes it: the one place a pattern subject
    /// (`match`, `is`, a conjunction, a destructure) reads a call's type
    /// through, so a generic call used in place is typed as it is bound to a
    /// `let`. A field subject asks only for the head, without minting
    /// ([`Self::call_value_head`], F92).
    fn settled_value_type(&mut self, id: Id) -> Option<TypeId> {
        let Some(recorded) = self.type_of(id) else {
            return self.tuple_literal_type(id);
        };
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&id).cloned() else {
            return Some(recorded);
        };
        if self.is_grounded(recorded) {
            return Some(recorded);
        }
        let Some(call) = self.program.function_calls.get(&call_id) else {
            return Some(recorded);
        };
        let generic_arguments = call.generic_argument_ids.clone();
        let Some(Expr::Local(target)) = self.program.entity_map.get(&call.subject_id).cloned()
        else {
            return Some(recorded);
        };
        let substitution = self.call_substitution(call_id, target, &generic_arguments);
        let entries = self.resolved_entries(&substitution);
        let saved = self.enter_substitution(substitution.into_iter().collect());
        let head = self.concrete(recorded);
        self.current_substitution = saved;
        let rebuilt = self.substituted(recorded, &entries);
        let rebuilt = self.deeply_resolved(rebuilt);
        if self.is_grounded(rebuilt) {
            return Some(rebuilt);
        }
        if matches!(self.resolve(recorded), Some(Type::Generic(_))) {
            return Some(head);
        }
        Some(recorded)
    }

    /// F92: the HEAD of a generic call's value type where its record is the
    /// callee's own parameter — `b.unwrap()` recording `T` — read through the
    /// call's substitution without minting anything, or a trait member's
    /// `Self` read off the receiver: what a field read needs to name its
    /// struct ([`Self::field_name`]), the head being the whole of that
    /// question. `None` for anything else.
    fn call_value_head(&self, id: Id) -> Option<TypeId> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&id) else {
            return None;
        };
        let call = self.program.function_calls.get(call_id)?;
        let Some(Expr::Local(target)) = self.program.entity_map.get(&call.subject_id) else {
            return None;
        };
        let recorded = self.type_of(id)?;
        // `Self` in a trait member's return, which the analyzer types as the
        // trait itself (self-return.vl's `c.combine_twice().value`): the
        // receiver's own type is what this call's `Self` is.
        if matches!(self.resolve(recorded), Some(Type::Trait(..)))
            && let Some(function) = self.program.functions.get(target)
            && let Some(first) = function.parameters.first()
            && self
                .program
                .parameters
                .get(first)
                .is_some_and(|parameter| parameter.name == "self")
        {
            let receiver = self.concrete(self.type_of(*call.argument_ids.first()?)?);
            return (!matches!(
                self.resolve(receiver),
                Some(Type::Trait(..) | Type::Dyn(..) | Type::Generic(_))
            ))
            .then_some(receiver);
        }
        let substitution = self.call_substitution(*call_id, *target, &call.generic_argument_ids);
        let bound =
            substitution
                .get(&recorded)
                .copied()
                .or_else(|| match self.type_entry(&recorded) {
                    Some(Type::Generic(constraint_id)) => substitution.get(constraint_id).copied(),
                    _ => None,
                })?;
        Some(self.concrete(bound))
    }

    fn if_branch(&mut self, branch: &ExprIfBranch, depth: usize) -> Result<String, Error> {
        let pad = Self::indent(depth);
        match branch {
            ExprIfBranch::If(condition, (statements, tail), next) => {
                // `if subject is Some(let x) { .. }` is Rust's `if let`, and it
                // is the ONLY place an `is`-test capture has a name natively: a
                // capture has no declaration of its own (the JS emitter
                // substitutes the payload accessor at every reference), so
                // `matches!` — which binds nothing — cannot serve a pattern
                // that captures. Every other position keeps the refusal.
                // F91: a `&&` chain whose conjuncts CAPTURE is a let-chain
                // (the emitted crate is edition 2024), so a capture left of
                // the `&&` is in scope in the BODY as the source says — the
                // `match` [`Self::conjunction`] answers in a value position
                // scoped it to its arm, and `if held is Some(let name) &&
                // name.len() > 0 { print(name) }` named a binding rustc had
                // never seen.
                if let Some((head, bindings)) = self.capturing_let_chain(*condition, depth)? {
                    let mut body = String::new();
                    let walked = self.emit_block(statements, *tail, &mut body, depth + 1);
                    for binding in &bindings {
                        self.is_captures.remove(binding);
                    }
                    walked?;
                    let mut out = format!("{head} {{\n{body}{pad}}}");
                    if let Some(next) = next {
                        let _ = write!(out, " else {}", self.if_branch(next, depth)?);
                    }
                    return Ok(out);
                }
                let captured = self.is_condition_captures(*condition);
                let head = match &captured {
                    Some((_, _, bindings)) => {
                        // The same copy a destructuring `match` takes (F20): an
                        // `if let` over a PLACE binds its captures by REFERENCE
                        // under Rust's default binding modes, so
                        // `std::compare`'s `if this is Some(let x)` on a
                        // `&Option<i32>` bound `x: &i32` and `x == y` had no
                        // `PartialEq` across the reference. A capture is a copy
                        // (rule 1), and copying the subject is how it binds one
                        // — unless the subject is a `Shared` read the analyzer
                        // lets this `if` borrow (M199), which
                        // [`Self::capturing_let_parts`] decides as it does for
                        // a let-chain's test.
                        let (pattern_text, subject_text, _) =
                            self.capturing_let_parts(*condition, depth)?;
                        for binding in bindings {
                            self.is_captures.insert(*binding);
                        }
                        format!("if let {pattern_text} = {subject_text}")
                    }
                    None => format!("if {}", self.condition_value(*condition, depth)?),
                };
                let mut body = String::new();
                let walked = self.emit_block(statements, *tail, &mut body, depth + 1);
                if let Some((_, _, bindings)) = &captured {
                    for binding in bindings {
                        self.is_captures.remove(binding);
                    }
                }
                walked?;
                let mut out = format!("{head} {{\n{body}{pad}}}");
                if let Some(next) = next {
                    let _ = write!(out, " else {}", self.if_branch(next, depth)?);
                }
                Ok(out)
            }
            ExprIfBranch::Else((statements, tail)) => {
                let mut body = String::new();
                self.emit_block(statements, *tail, &mut body, depth + 1)?;
                Ok(format!("{{\n{body}{pad}}}"))
            }
        }
    }

    /// F91: an `if` condition that is a `&&` chain with a CAPTURING `is`-test
    /// among its conjuncts, as a Rust let-chain head — `if let Some(name) =
    /// (held).clone() && (name.len() > 0)` — and the captures it binds, which
    /// are registered (in [`Emitter::is_captures`]) for the rest of the chain
    /// and the body; the caller releases them. Each capturing conjunct is a
    /// `let`, copied as `if let` copies its subject (F20); every other one is
    /// the boolean it is. `None` for a condition that is not such a chain.
    fn capturing_let_chain(
        &mut self,
        condition: Id,
        depth: usize,
    ) -> Result<Option<(String, Vec<Id>)>, Error> {
        if !matches!(
            self.program.entity_map.get(&condition),
            Some(Expr::Binary(BinaryOp::And, _, _))
        ) || self.program.binary_op_dispatch.contains_key(&condition)
        {
            return Ok(None);
        }
        let mut conjuncts = Vec::new();
        self.flatten_conjunction(condition, &mut conjuncts);
        if !conjuncts
            .iter()
            .any(|conjunct| self.is_condition_captures(*conjunct).is_some())
        {
            return Ok(None);
        }
        let conjuncts: Vec<PathConjunct> = conjuncts
            .into_iter()
            .map(|conjunct| {
                if self.is_condition_captures(conjunct).is_some() {
                    PathConjunct::Test(conjunct)
                } else {
                    PathConjunct::Holds(conjunct, true)
                }
            })
            .collect();
        let (parts, captured) = self.let_chain_parts(&conjuncts, depth)?;
        Ok(Some((format!("if {}", parts.join(" && ")), captured)))
    }

    /// B719: a loop condition that CAPTURES — one capturing `is`-test, or a
    /// `&&` chain with one among its conjuncts — as the let-chain a `while`
    /// heads with (`let Some(found) = (next()).clone() && (found > 0)`), and
    /// the captures it registered for the body; the caller releases them.
    /// `None` for a condition that binds nothing.
    fn capturing_condition(
        &mut self,
        condition: Id,
        depth: usize,
    ) -> Result<Option<(String, Vec<Id>)>, Error> {
        if let Some((head, captured)) = self.capturing_let_chain(condition, depth)? {
            let parts = head
                .strip_prefix("if ")
                .expect("a let-chain head starts with `if `")
                .to_string();
            return Ok(Some((parts, captured)));
        }
        if self.is_condition_captures(condition).is_none() {
            return Ok(None);
        }
        let (parts, captured) = self.let_chain_parts(&[PathConjunct::Test(condition)], depth)?;
        Ok(Some((parts.join(" && "), captured)))
    }

    /// The parts of a let-chain head, one per conjunct: a capturing `is`-test
    /// is a `let`, its subject copied as `if let` copies one (F20), and every
    /// other conjunct is the boolean it is (negated where it must FAIL). The
    /// captures are registered in [`Emitter::is_captures`] as each `let`
    /// binds them, for the conjuncts to its right and the body; the caller
    /// releases them, and an error here releases what it had registered.
    fn let_chain_parts(
        &mut self,
        conjuncts: &[PathConjunct],
        depth: usize,
    ) -> Result<(Vec<String>, Vec<Id>), Error> {
        let mut parts = Vec::new();
        let mut captured = Vec::new();
        for conjunct in conjuncts {
            let part = match *conjunct {
                PathConjunct::Test(test) => match self.capturing_let(test, depth) {
                    Ok((text, bindings)) => {
                        for binding in &bindings {
                            self.is_captures.insert(*binding);
                        }
                        captured.extend(bindings);
                        text
                    }
                    Err(error) => {
                        self.release_captures(&captured);
                        return Err(error);
                    }
                },
                PathConjunct::Holds(condition, holds) => match self.expression(condition, depth) {
                    Ok(text) if holds => format!("({text})"),
                    Ok(text) => format!("!({text})"),
                    Err(error) => {
                        self.release_captures(&captured);
                        return Err(error);
                    }
                },
            };
            parts.push(part);
        }
        Ok((parts, captured))
    }

    /// One capturing `is`-test as a let-chain's `let PATTERN = SUBJECT`, with
    /// the captures it binds.
    fn capturing_let(&mut self, test: Id, depth: usize) -> Result<(String, Vec<Id>), Error> {
        let (pattern_text, subject_text, bindings) = self.capturing_let_parts(test, depth)?;
        Ok((format!("let {pattern_text} = {subject_text}"), bindings))
    }

    /// [`Self::capturing_let`]'s pattern and subject, apart.
    fn capturing_let_parts(
        &mut self,
        test: Id,
        depth: usize,
    ) -> Result<(String, String, Vec<Id>), Error> {
        let (subject, pattern, bindings) = self
            .is_condition_captures(test)
            .expect("a `PathConjunct::Test` is a capturing `is`-test");
        let borrowed = if self.program.borrowed_cell_subjects.contains(&subject)
            && self.pattern_binds_through_a_reference(std::slice::from_ref(&pattern))
        {
            self.borrowed_cell_subject(subject, depth)?
        } else {
            None
        };
        self.count_a_cell_read_subject(subject, borrowed.is_some());
        let subject_text = match borrowed {
            Some(text) => {
                self.borrowed_captures.extend(bindings.iter().copied());
                text
            }
            None => {
                let subject_text = self.expression(subject, depth)?;
                self.copy_a_pattern_subject(subject, subject_text)
            }
        };
        let subject_type = self.settled_value_type(subject);
        let pattern_text = self.pattern(&pattern, subject_type, self.span_of(test))?;
        Ok((pattern_text, subject_text, bindings))
    }

    /// The conjuncts that hold, all of them, exactly when `condition`
    /// evaluates to `holds` — De Morgan down the boolean spine, the walk the
    /// analyzer's own path captures follow (B195, R15): `a && b` holds by both
    /// holding, `a || b` fails by both failing, and `!a` swaps the polarity.
    /// A capturing `is`-test that has to HOLD is a [`PathConjunct::Test`];
    /// everything else (a test that has to fail, any other expression, an
    /// operator an impl overloads) is the boolean it evaluates to.
    fn path_conjuncts(&self, condition: Id, holds: bool, out: &mut Vec<PathConjunct>) {
        let dispatched = self.program.binary_op_dispatch.contains_key(&condition);
        match self.program.entity_map.get(&condition) {
            Some(&Expr::Binary(BinaryOp::And, left, right)) if holds && !dispatched => {
                self.path_conjuncts(left, true, out);
                self.path_conjuncts(right, true, out);
            }
            Some(&Expr::Binary(BinaryOp::Or, left, right)) if !holds && !dispatched => {
                self.path_conjuncts(left, false, out);
                self.path_conjuncts(right, false, out);
            }
            Some(&Expr::Unary('!', operand)) => self.path_conjuncts(operand, !holds, out),
            Some(Expr::Is(..)) if holds && self.is_condition_captures(condition).is_some() => {
                out.push(PathConjunct::Test(condition));
            }
            _ => out.push(PathConjunct::Holds(condition, holds)),
        }
    }

    /// B709: a guard clause — an `if` whose captures the analyzer published
    /// past it ([`Program::guard_continuations`]): R15's `opt is Some(let v)
    /// else ret;` and B187's `if !(opt is Some(let v)) { ret; }`. On JS a
    /// capture is an accessor at every read and the `if` needs nothing; a Rust
    /// binding lives in the scope of the `if let` that binds it, and the
    /// emission this replaced — `if let Some(v) = .. {} else { return; }` —
    /// left every read below the guard naming a binding rustc had never seen
    /// (E0425), which kept `std::reactive::lens` off this backend.
    ///
    /// So the guard is the binding's declaration. One capturing test with
    /// nothing to run when it holds is Rust's own `let … else`:
    ///
    /// ```text
    /// `opt is Some(let v) else ret;`  →  `let Some(v) = opt else { return; };`
    /// ```
    ///
    /// and every other shape — a chain of tests and conditions, a `then`
    /// branch — is the same declaration over a let-chain, the captures lifted
    /// out of the arm the condition binds them in:
    ///
    /// ```text
    /// `a is Some(let x) && b is Some(let y) else ret;`
    ///     →  `let (x, y) = if let Some(x) = a && let Some(y) = b { (x, y) } else { return; };`
    /// ```
    ///
    /// The diverging block is the `else` (R15) or the then-block (B187); the
    /// analyzer published the captures only after proving it diverges on every
    /// path, which is what lets it stand where Rust wants a `!`.
    fn guard_clause(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        let path = self.program.guard_continuations[&id];
        let Some(Expr::If(ExprIfBranch::If(condition, then_block, next))) =
            self.program.entity_map.get(&id).cloned()
        else {
            unreachable!("a guard continuation is recorded on an `if`")
        };
        let (continuation, diverging) = match (path, next.map(|next| *next)) {
            (ContinuationPath::WhenTrue, Some(ExprIfBranch::Else(otherwise))) => {
                (Some(then_block), otherwise)
            }
            (ContinuationPath::WhenFalse, None) => (None, then_block),
            _ => unreachable!("R15 guards an `else`, B187 an else-less `if`"),
        };
        let pad = Self::indent(depth);
        let mut diverging_body = String::new();
        self.emit_block(&diverging.0, diverging.1, &mut diverging_body, depth + 1)?;
        let diverging_text = format!(
            "{{
{diverging_body}{pad}}}"
        );
        let mut conjuncts = Vec::new();
        self.path_conjuncts(
            condition,
            matches!(path, ContinuationPath::WhenTrue),
            &mut conjuncts,
        );
        let runs_nothing = continuation.as_ref().is_none_or(|(statements, tail)| {
            statements.is_empty()
                && matches!(self.program.entity_map.get(tail), Some(Expr::Void) | None)
        });
        if let [PathConjunct::Test(test)] = conjuncts[..]
            && runs_nothing
        {
            let (pattern_text, subject_text, _) = self.capturing_let_parts(test, depth)?;
            // B719: a `let … else` initializer may not END in `}` (rustc
            // refuses it as ambiguous with the `else`), and an awaited call,
            // a `!`'s `match`, a block or an `if` all do — so such a subject
            // is parenthesized, which is what rustc's own help suggests.
            let subject_text = if subject_text.ends_with('}') {
                format!("({subject_text})")
            } else {
                subject_text
            };
            return Ok(format!(
                "let {pattern_text} = {subject_text} else {diverging_text};"
            ));
        }
        let (parts, captured) = self.let_chain_parts(&conjuncts, depth)?;
        let mut body = String::new();
        let walked = match &continuation {
            Some((statements, tail)) => self.emit_block(statements, *tail, &mut body, depth + 1),
            None => Ok(()),
        };
        self.release_captures(&captured);
        walked?;
        let names: Vec<String> = captured
            .iter()
            .map(|binding| self.binding_name(*binding))
            .collect();
        let binders: Vec<String> = captured
            .iter()
            .map(|binding| {
                let mutable = self
                    .program
                    .variables
                    .get(binding)
                    .is_some_and(|variable| variable.mutable);
                let name = self.binding_name(*binding);
                if mutable { format!("mut {name}") } else { name }
            })
            .collect();
        let (lifted, declared) = match (&names[..], &binders[..]) {
            ([name], [binder]) => (name.clone(), binder.clone()),
            _ => (
                format!("({})", names.join(", ")),
                format!("({})", binders.join(", ")),
            ),
        };
        let inner = Self::indent(depth + 1);
        Ok(format!(
            "let {declared} = if {} {{
{body}{inner}{lifted}
{pad}}} else {diverging_text};",
            parts.join(" && ")
        ))
    }

    /// Releases the `is` captures a let-chain registered (F91).
    fn release_captures(&mut self, bindings: &[Id]) {
        for binding in bindings {
            self.is_captures.remove(binding);
        }
    }

    fn match_expr(
        &mut self,
        subject: Id,
        legs: &[ExprMatchLeg],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let saved_matching = std::mem::replace(&mut self.matching_the_subject, true);
        let rendered_subject = self.expression(subject, depth);
        self.matching_the_subject = saved_matching;
        let mut subject_text = rendered_subject?;
        let subject_type = self.settled_value_type(subject);
        // A leg that DESTRUCTURES moves the payload out of the subject, so a
        // subject that is a PLACE has to be copied first (F20). On the JS
        // backend a capture is an accessor into the value the subject names and
        // the place is still readable afterwards; `std::reactive`'s `dispose`
        // matches its ambient turn and then publishes the same binding on
        // `releasing_turns`, which rustc read as a use after a partial move.
        //
        // The copy is rule 1's, and `clone_sites` marks none here because the
        // JS backend owes none. It is taken only when a leg really binds, so a
        // `match` over payload-less variants keeps the bytes S1a emitted.
        let destructures = legs.iter().any(|leg| {
            let mut bindings = Vec::new();
            collect_pattern_bindings(&leg.pattern, &mut bindings);
            !bindings.is_empty()
        });
        // F116: a match CONSUMING a value whose type has a `Drop` impl (R6:
        // the subject's teardown is suppressed, each capture owns its
        // payload) moves the payloads out of it — which Rust refuses for a
        // `Drop` type (E0509). The subject is held undropped
        // (`ManuallyDrop`), the pattern binds through a reference to it, and
        // each leg reads its captures out by value: one owner per payload,
        // and the value's own `drop` never runs, as on the JS backend.
        let consumes_a_drop_value = destructures && self.has_a_drop_impl(subject_type);
        let patterns: Vec<ExprPattern> = legs.iter().map(|leg| leg.pattern.clone()).collect();
        let borrowed = if self.program.borrowed_cell_subjects.contains(&subject)
            && !consumes_a_drop_value
            && self.pattern_binds_through_a_reference(&patterns)
        {
            self.borrowed_cell_subject(subject, depth)?
        } else {
            None
        };
        self.count_a_cell_read_subject(subject, borrowed.is_some());
        if let Some(text) = borrowed {
            // M199: the analyzer proved no write of the cell can run while
            // this `match` does, nothing in it suspends, and every capture
            // only views what it binds — so the legs read the cell in place
            // under its shared borrow (the scrutinee's temporary, live to the
            // end of the `match`), and each capture is a reference into it.
            subject_text = text;
            for leg in legs {
                let mut bindings = Vec::new();
                collect_pattern_bindings(&leg.pattern, &mut bindings);
                self.borrowed_captures.extend(bindings);
            }
        } else if consumes_a_drop_value {
            if let Some(leg) = legs.iter().find(|leg| leg.guard.is_some()) {
                return Err(unsupported(
                    "a guarded leg of a `match` that consumes a value with a `Drop` impl (the \
                     guard would read its captures through the undropped value)",
                    self.span_of(leg.body),
                ));
            }
            subject_text = format!("&*std::mem::ManuallyDrop::new({subject_text})");
        } else if destructures && !self.moves_an_owned_resource(subject) {
            subject_text = self.copy_a_pattern_subject(subject, subject_text);
        }
        let matches_a_string = legs
            .iter()
            .any(|leg| self.pattern_matches_a_string(&leg.pattern));
        if matches_a_string {
            subject_text = self.string_subject(subject, subject_text);
        }
        let pad = Self::indent(depth);
        let leg_pad = Self::indent(depth + 1);
        let mut out = format!("match {subject_text} {{\n");
        let mut has_catch_all = false;
        for leg in legs {
            let saved_guards = self.literal_guards.replace(Vec::new());
            let pattern = self.pattern(&leg.pattern, subject_type, span);
            let mut guards =
                std::mem::replace(&mut self.literal_guards, saved_guards).unwrap_or_default();
            // F93: a leg's own guard is Rust's guard, after the nested string
            // literals' (which test the pattern's own shape first). Inside it
            // Rust reads a capture through a shared borrow of the subject, and
            // the leg moves it only once the guard has accepted — the JS
            // backend's accessor, which a rejecting guard leaves untouched for
            // the next leg.
            if let Some(guard) = leg.guard {
                let condition =
                    self.expecting_nothing(|emitter| emitter.condition_value(guard, depth + 1))?;
                guards.push(format!("({condition})"));
            }
            let pattern = if guards.is_empty() {
                pattern?
            } else {
                format!("{} if {}", pattern?, guards.join(" && "))
            };
            if leg.guard.is_none()
                && (matches!(leg.pattern, ExprPattern::Wildcard | ExprPattern::Binding(_))
                    || self.pattern_is_bool(&leg.pattern))
            {
                // A `bool` match with both legs is exhaustive natively too, and
                // an extra arm after it is an `unreachable_patterns` lint rather
                // than a safety net.
                has_catch_all = true;
            }
            // A leg's body is what the `match` evaluates to, which is a block
            // tail's position: rule 1's copy is owed at a place read there
            // (`None => self.fallback` over a loaned `self`, `None => before`
            // read again after the `match`). A BLOCK body takes it at its own
            // tail ([`Self::emit_block`]); a `borrows` function's leg hands its
            // loan on, as its tail does.
            let body = if self.current_returns_view
                || matches!(self.program.entity_map.get(&leg.body), Some(Expr::Block(_)))
            {
                self.expression(leg.body, depth + 1)?
            } else {
                let expecting = self.expected_type;
                self.consumed_value_of_expecting(leg.body, expecting, depth + 1)?
            };
            // A leg that BINDS the whole `str` subject (`let other => ..`)
            // binds the `&str` the subject was matched as; the body reads a
            // vilan `str`, so the binding is an `Rc<str>` again inside it (a
            // copy of the text, as the subject's own copy would be). A guard
            // would read the `&str`, and is refused by name rather than
            // emitted as Rust that does not build.
            let body = match (&leg.pattern, matches_a_string) {
                (ExprPattern::Binding(binding), true) => {
                    if leg.guard.is_some() {
                        return Err(unsupported(
                            "a guarded leg that binds a `match`'s whole `str` subject (bind it \
                             without the guard and test it in the leg's body)",
                            self.span_of(leg.body),
                        ));
                    }
                    let name = self.binding_name(*binding);
                    format!("{{ let {name}: vilan_rt::Str = vilan_rt::str_new({name}); {body} }}")
                }
                _ => body,
            };
            let body = if consumes_a_drop_value {
                let mut bindings = Vec::new();
                collect_pattern_bindings(&leg.pattern, &mut bindings);
                let reads: String = bindings
                    .iter()
                    .map(|binding| {
                        let name = self.binding_name(*binding);
                        format!("let {name} = unsafe {{ std::ptr::read({name}) }}; ")
                    })
                    .collect();
                if reads.is_empty() {
                    body
                } else {
                    format!("{{ {reads}{body} }}")
                }
            } else {
                body
            };
            let _ = writeln!(out, "{leg_pad}{pattern} => {body},");
        }
        // vilan's exhaustiveness is checked by vilan; rustc re-checks it over a
        // shape it cannot always see (a literal match on an integer, say), so a
        // match with no catch-all gets one that cannot be reached.
        if !has_catch_all {
            let _ = writeln!(
                out,
                "{leg_pad}_ => vilan_rt::panic_with(\"unreachable match leg\"),"
            );
        }
        let _ = write!(out, "{pad}}}");
        Ok(out)
    }

    /// An `if` condition that is an `is`-test WITH captures: the subject, the
    /// pattern, and the binding ids it introduces. `None` for every other
    /// condition, including an `is` test that binds nothing (which stays a
    /// `matches!`, so `if x is None` reads as it did).
    fn is_condition_captures(&self, condition: Id) -> Option<(Id, ExprPattern, Vec<Id>)> {
        let Some(Expr::Is(subject, pattern)) = self.program.entity_map.get(&condition).cloned()
        else {
            return None;
        };
        let mut bindings = Vec::new();
        collect_pattern_bindings(&pattern, &mut bindings);
        (!bindings.is_empty()).then_some((subject, pattern, bindings))
    }

    /// The source text of a string-LITERAL pattern, or `None` for every other
    /// literal. A vilan `str` is an `Rc<str>` whose literal emits
    /// `vilan_rt::str_new("..")` — a function call, and no pattern at all — so
    /// this is what tells [`Emitter::pattern`] and [`Emitter::match_expr`] that
    /// the leg is a `&str` one.
    fn string_pattern_text(program: &'a Program<'src>, id: Id) -> Option<&'src str> {
        match program.entity_map.get(&id) {
            Some(Expr::String(text)) => Some(text),
            _ => None,
        }
    }

    fn pattern_is_bool(&self, pattern: &ExprPattern) -> bool {
        matches!(pattern, ExprPattern::Variant(enum_id, _, _)
            if self.program.bool_enum_id == Some(*enum_id))
    }

    /// One pattern, against the type of the value it matches.
    ///
    /// The subject's type is threaded because a variant pattern on a GENERIC
    /// enum names one instance's variant: `Tree<i32>::Leaf` and
    /// `Tree<str>::Leaf` are two Rust paths, and a pattern carries no type of
    /// its own to read them off.
    fn pattern(
        &mut self,
        pattern: &ExprPattern,
        subject_type: Option<TypeId>,
        span: Span,
    ) -> Result<String, Error> {
        match pattern {
            ExprPattern::Wildcard => Ok("_".to_string()),
            // F79: a `mut` binder — `Some(mut p)`, `mut (c, d) = ..` — is a
            // `mut` Rust binder, or a `&mut p` of it is refused (E0596).
            ExprPattern::Binding(id) => Ok(
                if self
                    .program
                    .variables
                    .get(id)
                    .is_some_and(|variable| variable.mutable)
                {
                    format!("mut {}", self.binding_name(*id))
                } else {
                    self.binding_name(*id)
                },
            ),
            // A `str` LITERAL pattern (F20). A vilan `str` is an `Rc<str>` and
            // its literal emits `vilan_rt::str_new("..")`, which is a function
            // CALL and no pattern at all — `parse-bool.vl` matches `"true"` /
            // `"false"` and rustc refused both legs. The subject is matched as a
            // `&str` ([`Emitter::match_expr`]), so the pattern is the bare Rust
            // literal, which is what a `&str` pattern is.
            ExprPattern::Literal(id) if Self::string_pattern_text(self.program, *id).is_some() => {
                let literal =
                    rust_string(Self::string_pattern_text(self.program, *id).expect("just tested"));
                self.str_literal_pattern(literal, span)
            }
            // A literal pattern is written at the SUBJECT's type, never at the
            // expectation around the `match`: `std::base64`'s `match rest { 2
            // => 1, .. }` over a `usize` remainder emitted `(2i32)`, the arms'
            // width, and rustc refused every leg (E0308; `crypto.vl`, F57).
            ExprPattern::Literal(id) => {
                let saved = std::mem::replace(&mut self.expected_type, subject_type);
                let rendered = self.expression(*id, 0);
                self.expected_type = saved;
                rendered
            }
            ExprPattern::Variant(enum_id, index, payload) => {
                // A BACKED variant is its literal, which is the same pattern a
                // `match` over a raw number or a raw `str` already takes.
                if let Some(declaration) = self.program.enums.get(enum_id).cloned()
                    && let Some(value) = Self::backed_variant_value(&declaration, *index)
                {
                    let _ = payload;
                    return Ok(match declaration.backing {
                        // A `str`-backed variant matches as a `&str` literal;
                        // the subject is deref'd by `match_expr`. NESTED in a
                        // payload or a tuple (`Pair::Of(Align::Start)`,
                        // `(Align::Start, true)`) it is a guard over a binder,
                        // as a nested string literal is (F93's neighbour in
                        // match-patterns.vl).
                        Some(Backing::Str) => match &declaration.variants[*index].backing_value {
                            BackingValue::Str(text) => {
                                return self.str_literal_pattern(rust_string(text), span);
                            }
                            BackingValue::Int(discriminant) => format!("{discriminant}"),
                        },
                        // An integer pattern carries no suffix: the subject's
                        // own type decides the width.
                        _ => value
                            .trim_start_matches('(')
                            .trim_end_matches(')')
                            .trim_end_matches("i32")
                            .to_string(),
                    });
                }
                if let Some(declaration) = self.program.enums.get(enum_id)
                    && declaration.name == "bool"
                {
                    // `bool` is an enum in the source and a native boolean at
                    // runtime on both backends.
                    return Ok(if *index == 1 { "true" } else { "false" }.to_string());
                }
                let arguments = self.enum_arguments_of(subject_type, *enum_id);
                let path = self.variant_path(*enum_id, *index, &arguments, span)?;
                if payload.is_empty() {
                    return Ok(path);
                }
                let payload_types = self.variant_payload_types(*enum_id, *index, &arguments);
                let mut parts = Vec::new();
                for (slot, sub) in payload.iter().enumerate() {
                    self.pattern_nesting += 1;
                    let part = self.pattern(sub, payload_types.get(slot).copied(), span);
                    self.pattern_nesting -= 1;
                    parts.push(part?);
                }
                Ok(format!("{path}({})", parts.join(", ")))
            }
            ExprPattern::Tuple(elements) => {
                let element_types = match subject_type.and_then(|type_id| self.resolve(type_id)) {
                    Some(Type::Tuple(types, _)) => types.clone(),
                    _ => Vec::new(),
                };
                let mut parts = Vec::new();
                for (slot, (element, _)) in elements.iter().enumerate() {
                    self.pattern_nesting += 1;
                    let part = self.pattern(element, element_types.get(slot).copied(), span);
                    self.pattern_nesting -= 1;
                    parts.push(part?);
                }
                Ok(format!("({},)", parts.join(", ")))
            }
            // F100's neighbour in fixed-arrays.vl: `let [a, b] = arr` is
            // irrefutable (the count is the type's length), and Rust's array
            // pattern is the same text.
            ExprPattern::Array(elements) => {
                let (element_type, length) =
                    match subject_type.and_then(|type_id| self.resolve(type_id)) {
                        Some(Type::Array(element, length)) => (Some(*element), Some(*length)),
                        _ => (None, None),
                    };
                // F122: an array past the threshold is a pointer natively,
                // and a slot-by-slot pattern over one that large is not a
                // shape a program writes; named rather than mis-emitted.
                if let (Some(element), Some(length)) = (element_type, length)
                    && self.array_lives_on_the_heap(element, length)
                {
                    return Err(unsupported(
                        "a pattern over a fixed array past 1 KiB (which lives on the heap \
                         natively, F122)",
                        span,
                    ));
                }
                let mut parts = Vec::new();
                for element in elements {
                    self.pattern_nesting += 1;
                    let part = self.pattern(element, element_type, span);
                    self.pattern_nesting -= 1;
                    parts.push(part?);
                }
                Ok(format!("[{}]", parts.join(", ")))
            }
        }
    }

    /// A `str` literal in a pattern: the bare `&str` literal at the top of a
    /// leg (the subject is matched as a `&str`), and nested inside a payload
    /// or a tuple a binder the leg's guard compares — an `Rc<str>` slot has no
    /// literal pattern.
    fn str_literal_pattern(&mut self, literal: String, span: Span) -> Result<String, Error> {
        if self.pattern_nesting == 0 {
            return Ok(literal);
        }
        let Some(guards) = self.literal_guards.as_mut() else {
            return Err(unsupported(
                "a `str` literal nested inside a pattern anywhere but a `match` leg",
                span,
            ));
        };
        let name = format!("__literal{}", guards.len());
        // F134: the binder is an `Rc<str>` slot, or a REFERENCE to one where
        // the subject carries a payload view (F21: `match shelf.at(0)` over an
        // `Option<&str>`), and `&*` read only the first as a `&str`. `AsRef`
        // reaches the `str` through either.
        guards.push(format!("AsRef::<str>::as_ref(&{name}) == {literal}"));
        Ok(name)
    }

    /// The arguments `enum_id` is instantiated at, from a known subject type.
    fn enum_arguments_of(&self, subject_type: Option<TypeId>, enum_id: Id) -> Vec<TypeId> {
        if let Some(Type::Enum(found, arguments)) =
            subject_type.and_then(|type_id| self.resolve(type_id))
            && *found == enum_id
        {
            return arguments.clone();
        }
        self.program
            .enums
            .get(&enum_id)
            .map(|declaration| declaration.generic_parameter_constraint_ids.clone())
            .unwrap_or_default()
    }

    /// One variant's payload types, resolved under the instantiation — the
    /// subject types a nested pattern needs.
    fn variant_payload_types(
        &mut self,
        enum_id: Id,
        index: usize,
        arguments: &[TypeId],
    ) -> Vec<TypeId> {
        let Some(declaration) = self.program.enums.get(&enum_id).cloned() else {
            return Vec::new();
        };
        let Some(variant) = declaration.variants.get(index) else {
            return Vec::new();
        };
        let entries =
            self.nominal_entries(&declaration.generic_parameter_constraint_ids, arguments);
        let saved = self.enter_substitution(entries);
        // F105: the WHOLE payload type, not its head — `Node(List<Tree<T>>)`
        // under `Tree<i32>` is `List<Tree<i32>>`, and a head-only resolution
        // left `List<Tree<T>>`, open, so the position handed the list nothing
        // and each element was minted at `any`.
        let resolved = variant
            .data_type_ids
            .iter()
            .map(|type_id| self.deeply_resolved(*type_id))
            .collect();
        self.current_substitution = saved;
        resolved
    }

    /// A `str` subject is matched as a `&str`, which is the only form a
    /// string LITERAL pattern has natively — see [`Emitter::pattern`]. The
    /// question is asked of the PATTERNS rather than of the subject's type
    /// because a subject that is a call (`s.trim()`) carries no type on its
    /// own id, and a string literal in a leg is the whole evidence. A `match`
    /// and an `is` ask it alike: an `is` asked nothing, so `x is Named::B`
    /// over a `str`-backed enum, and `s is "x"` over a `str`, matched the
    /// `Rc<str>` against a `&str` (rustc E0308, B750).
    fn pattern_matches_a_string(&self, pattern: &ExprPattern) -> bool {
        match pattern {
            ExprPattern::Literal(id) => Self::string_pattern_text(self.program, *id).is_some(),
            // A `str`-BACKED enum's variant is a string literal too.
            ExprPattern::Variant(enum_id, _, _) => self
                .program
                .enums
                .get(enum_id)
                .is_some_and(|declaration| declaration.backing == Some(Backing::Str)),
            _ => false,
        }
    }

    /// A subject [`Self::pattern_matches_a_string`] said is matched as a
    /// `&str`, rendered as one.
    fn string_subject(&self, subject: Id, subject_text: String) -> String {
        if self.matches_a_string_through_a_loan(subject, &subject_text) {
            // F154: a binding held as a LOAN (`self` of a `str`-backed
            // enum's method is a `&Rc<str>`: its synthesized `value()`,
            // and any `match self` over its variants) — `&*` stops at
            // `&Rc<str>`, which no `&str` literal matches (rustc E0308).
            // `AsRef` reaches the `str` through either form, so a binding
            // read as a loan that is a value after all still builds.
            format!("AsRef::<str>::as_ref(&({subject_text}))")
        } else {
            format!("&*({subject_text})")
        }
    }

    fn is_test(
        &mut self,
        subject: Id,
        pattern: &ExprPattern,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        // M199: a test whose bindings nothing can read runs no user code
        // between the subject and its answer, so a subject read out of a
        // `Shared` cell is tested under the cell's borrow, in place, rather
        // than copied out whole to be looked at once (`cell.read().value is
        // Some(let _)`).
        let borrowed = if self.pattern_binds_through_a_reference(std::slice::from_ref(pattern)) {
            self.borrowed_cell_subject(subject, depth)?
        } else {
            None
        };
        self.count_a_cell_read_subject(subject, borrowed.is_some());
        let subject_text = match borrowed {
            Some(text) => text,
            None => self.expression(subject, depth)?,
        };
        let subject_text = if self.pattern_matches_a_string(pattern) {
            self.string_subject(subject, subject_text)
        } else {
            subject_text
        };
        let subject_type = self.settled_value_type(subject);
        let pattern_text = self.pattern(pattern, subject_type, span)?;
        Ok(format!("matches!({subject_text}, {pattern_text})"))
    }

    /// One variant's Rust path, in the INSTANCE `arguments` name.
    ///
    /// `Tree<i32>::Leaf` and `Tree<str>::Leaf` are variants of two Rust enums,
    /// so the path cannot be derived from the declaration alone — which is why
    /// every caller has to say which instantiation it is in.
    fn variant_path(
        &mut self,
        enum_id: Id,
        index: usize,
        arguments: &[TypeId],
        span: Span,
    ) -> Result<String, Error> {
        let declaration = self
            .program
            .enums
            .get(&enum_id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved enum", span))?;
        let variant = declaration
            .variants
            .get(index)
            .ok_or_else(|| unsupported("an unresolved enum variant", span))?;
        if let Some(value) = Self::backed_variant_value(&declaration, index) {
            return Ok(value);
        }
        match declaration.name {
            "bool" => Ok(if index == 1 { "true" } else { "false" }.to_string()),
            "Option" | "Result" => Ok(sanitize(variant.name)),
            _ => {
                let name = sanitize(variant.name);
                let instance = self.ensure_enum(enum_id, arguments, span)?;
                Ok(format!("{}::{name}", instance.name))
            }
        }
    }

    /// The bare backing value of a variant, if its enum is BACKED — `Align::Start`
    /// is the string `"start"` exactly as `Ordering::Greater` is the number `1`
    /// (backed-enums.md §3.5). `None` for every array-form enum, and for `bool`,
    /// which lowers to a native scalar through its own special case.
    fn backed_variant_value(
        declaration: &vilan_core::analyzer::Enum<'src>,
        index: usize,
    ) -> Option<String> {
        declaration.backing?;
        match &declaration.variants.get(index)?.backing_value {
            BackingValue::Int(discriminant) => Some(format!("({discriminant}i32)")),
            // The declaration carries the RAW literal text, so it unescapes at
            // emission exactly like any other string literal.
            BackingValue::Str(text) => {
                Some(format!("vilan_rt::str_new({})", rust_string(text.as_str())))
            }
        }
    }

    /// The type arguments an enum is instantiated at, at one expression — from
    /// the type the analyzer recorded there, else the declaration's own
    /// parameters (which for a non-generic enum is the empty list, and for a
    /// generic one leaves the parameters unbound so the refusal names them).
    fn enum_arguments_at(&self, expr_id: Id, enum_id: Id) -> Vec<TypeId> {
        if let Some(Type::Enum(found, arguments)) = self
            .type_of(expr_id)
            .and_then(|type_id| self.resolve(type_id))
            && *found == enum_id
        {
            return arguments.clone();
        }
        self.program
            .enums
            .get(&enum_id)
            .map(|declaration| declaration.generic_parameter_constraint_ids.clone())
            .unwrap_or_default()
    }

    /// The arguments a VARIANT CONSTRUCTOR instantiates its enum at.
    ///
    /// Three sources, and none is total, so the order is the claim:
    ///
    /// 1. The POSITION the constructor is emitted into, when it expects the
    ///    same enum with its arguments closed. A position is read under the
    ///    instance being emitted — a generic function's return, a parameter, a
    ///    `let`'s annotation — so it is right in every instance, and it is the
    ///    only source a NULLARY variant has whose recorded type stays open
    ///    (`let n: Maybe<i32> = Maybe::Nothing`, F76).
    /// 2. The constructor's own PAYLOAD, bound against the variant's declared
    ///    payload types by the same walk that binds an impl subject — when it
    ///    binds every parameter. Each payload's type is read under the
    ///    instance too.
    /// 3. The type RECORDED at the call site — first when it is closed IN
    ///    ITSELF (it names no parameter, so no instance can change it: the
    ///    analyzer's definite answer, `dyn` arguments included), and otherwise
    ///    only after the payload (F66). The analyzer records one type per site,
    ///    not one per instance, and inside a generic body it can name the wrong
    ///    parameter: `Maybe<T>::map<U>`'s
    ///    `Maybe::Just(f(x))` recorded the RECEIVER's `Maybe<T>`, so the
    ///    `(str, i32)` instance minted `Maybe<(str, i32)>` for a value that is
    ///    a `Maybe<i32>`, and rustc refused the emission. It was read first,
    ///    which is why it reached anything; for a generic enum it can also be
    ///    OPEN (`Tree::Leaf(7)` records `Tree<any>`, B357's shape), which is
    ///    why the other two exist at all.
    ///
    /// What none of them closes merges: each parameter the payload bound,
    /// else the recorded argument when it is closed. A variant that still
    /// names an unbound parameter is refused by [`Self::ensure_enum`] rather
    /// than instantiating a second Rust enum over a hole.
    fn variant_arguments(
        &mut self,
        expr_id: Id,
        enum_id: Id,
        index: usize,
        argument_ids: &[Id],
    ) -> Vec<TypeId> {
        let Some(declaration) = self.program.enums.get(&enum_id).cloned() else {
            return Vec::new();
        };
        let parameters = &declaration.generic_parameter_constraint_ids;
        if parameters.is_empty() {
            return Vec::new();
        }
        if let Some(Type::Enum(found, expected)) =
            self.expected_type.and_then(|type_id| self.resolve(type_id))
            && *found == enum_id
            && expected.len() == parameters.len()
        {
            let expected = expected.clone();
            if expected.iter().all(|argument| self.is_grounded(*argument)) {
                return expected;
            }
        }
        let recorded = self.enum_arguments_at(expr_id, enum_id);
        if recorded.len() == parameters.len()
            && recorded
                .iter()
                .all(|argument| self.is_closed_in_itself(*argument))
        {
            return recorded;
        }
        let mut bound: HashMap<TypeId, TypeId> = HashMap::default();
        if let Some(variant) = declaration.variants.get(index) {
            for (slot, data_type_id) in variant.data_type_ids.iter().enumerate() {
                if let Some(argument_type) = argument_ids.get(slot).and_then(|id| self.type_of(*id))
                {
                    let concrete = self.concrete(argument_type);
                    self.bind_parameters(parameters, *data_type_id, concrete, &mut bound);
                }
            }
        }
        let from_payload: Vec<Option<TypeId>> = parameters
            .iter()
            .map(|parameter| {
                bound
                    .get(parameter)
                    .copied()
                    .filter(|argument| self.is_grounded(*argument))
            })
            .collect();
        if from_payload.iter().all(Option::is_some) {
            return from_payload.into_iter().flatten().collect();
        }
        parameters
            .iter()
            .enumerate()
            .map(|(slot, parameter)| {
                from_payload[slot]
                    .or_else(|| {
                        recorded
                            .get(slot)
                            .copied()
                            .filter(|argument| self.is_grounded(*argument))
                    })
                    .unwrap_or(*parameter)
            })
            .collect()
    }

    /// Binds a declaration's own generic `parameters` from the matching
    /// positions of a concrete type — `Leaf(T)` against `Leaf(i32)` giving
    /// `{T -> i32}`.
    ///
    /// `impl_select::bind_subject` is the same walk for an impl SUBJECT, and it
    /// is not reusable here: it is not told which ids are the DECLARATION's own
    /// parameters, which is what lets this one bind a nominal's body.
    ///
    /// B366: it used to carry a second branch for a parameter appearing in its
    /// own body as the bare CONSTRAINT ID rather than as a `Generic(..)` node.
    /// hygiene-39 measured the whole loaded world — 44 declared generic
    /// parameters, 131 `Generic(..)` nodes, ZERO bare constraint ids — and
    /// instrumented this function over a `--backend rust` build of all 131
    /// corpus programs: entered twice, both times through the `Generic(..)` arm,
    /// never the bare one. Planting the bare spelling makes the ANALYZER panic
    /// before any gate sees it, so the branch was unreachable rather than
    /// rarely reached. `vilan-core`'s `nominal_generic_spelling` holds the
    /// invariant now.
    fn bind_parameters(
        &self,
        parameters: &[TypeId],
        pattern: TypeId,
        concrete: TypeId,
        out: &mut HashMap<TypeId, TypeId>,
    ) {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return;
        };
        match self.type_entry(&pattern) {
            Some(Type::Generic(constraint_id)) if parameters.contains(constraint_id) => {
                out.entry(*constraint_id).or_insert(concrete);
            }
            Some(
                Type::Struct(_, pattern_arguments)
                | Type::Enum(_, pattern_arguments)
                | Type::Tuple(pattern_arguments, _),
            ) => {
                let pattern_arguments = pattern_arguments.clone();
                let concrete_arguments = match self.type_entry(&concrete) {
                    Some(
                        Type::Struct(_, arguments)
                        | Type::Enum(_, arguments)
                        | Type::Tuple(arguments, _),
                    ) => arguments.clone(),
                    _ => return,
                };
                for (inner_pattern, inner_concrete) in
                    pattern_arguments.iter().zip(concrete_arguments.iter())
                {
                    self.bind_parameters(parameters, *inner_pattern, *inner_concrete, out);
                }
            }
            // An array binds through its element AND its length (array-lengths.md
            // §3: a length parameter is an ordinary generic) — `fun zeros<const
            // N>(): [i32; N]` learns `N` from the position `[i32; 4]`.
            Some(Type::Array(pattern_element, pattern_length)) => {
                let (pattern_element, pattern_length) = (*pattern_element, *pattern_length);
                let Some(Type::Array(concrete_element, concrete_length)) =
                    self.type_entry(&concrete).cloned()
                else {
                    return;
                };
                self.bind_parameters(parameters, pattern_element, concrete_element, out);
                self.bind_parameters(parameters, pattern_length, concrete_length, out);
            }
            // F38: a closure type binds through its parameters and its return —
            // `and_then<U>(self, fn: |T| Result<U, E>)` learns `U` from the
            // closure it is handed.
            Some(Type::Closure(pattern_parameters, pattern_return, _, _)) => {
                let (pattern_parameters, pattern_return) =
                    (pattern_parameters.clone(), *pattern_return);
                let Some(Type::Closure(concrete_parameters, concrete_return, _, _)) =
                    self.type_entry(&concrete).cloned()
                else {
                    return;
                };
                for (inner_pattern, inner_concrete) in
                    pattern_parameters.iter().zip(concrete_parameters.iter())
                {
                    self.bind_parameters(parameters, *inner_pattern, *inner_concrete, out);
                }
                self.bind_parameters(parameters, pattern_return, concrete_return, out);
            }
            _ => {}
        }
    }

    /// Whether a type is closed WITHOUT the instance's substitution — it
    /// names no generic parameter anywhere, so every instance reads it the
    /// same. [`Self::is_grounded`] answers under the substitution.
    fn is_closed_in_itself(&self, type_id: TypeId) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        match self.type_entry(&type_id) {
            Some(
                Type::Any | Type::Unknown | Type::Unresolved | Type::Generic(_) | Type::Trait(_, _),
            )
            | None => false,
            Some(
                Type::Struct(_, arguments)
                | Type::Enum(_, arguments)
                | Type::Tuple(arguments, _)
                | Type::Dyn(_, arguments),
            ) => arguments
                .iter()
                .all(|inner| self.is_closed_in_itself(*inner)),
            Some(Type::Array(element, length)) => {
                let (element, length) = (*element, *length);
                self.is_closed_in_itself(element) && self.is_closed_in_itself(length)
            }
            Some(Type::Mapped(..)) => false,
            Some(Type::Closure(parameters, returns, _, _)) => {
                parameters
                    .iter()
                    .all(|inner| self.is_closed_in_itself(*inner))
                    && self.is_closed_in_itself(*returns)
            }
            Some(_) => true,
        }
    }

    /// Whether a type argument is CLOSED — something a Rust type can be minted
    /// from. `any`, an unresolved hole and a still-abstract generic are not.
    ///
    /// Nor is a bare TRAIT (F72). A declaration's own parameter can arrive as
    /// its constraint id, whose `Type` is the parameter's BOUND — `any` for
    /// `enum Tree<T>`, but `Hashable` itself for `enum Op<T: Hashable>` — so a
    /// constructor whose site recorded the open `Op<T>` read as closed, and
    /// the enum was minted over "a trait object" instead of falling back to the
    /// position or the payload. No value is ever typed as a bare trait once
    /// [`Self::concrete`] has rewritten a default body's `Self`; an object is
    /// `Dyn`, which stays grounded.
    fn is_grounded(&self, type_id: TypeId) -> bool {
        match self.resolve(type_id) {
            Some(
                Type::Any | Type::Unknown | Type::Unresolved | Type::Generic(_) | Type::Trait(_, _),
            )
            | None => false,
            // B605: an object type is closed only when its trait's arguments
            // are — `dyn Pipe<Option<P>>` names the callee's `P`.
            // B720: a generic declaration with its arguments ERASED — the
            // empty list the analyzer records for a variant whose payload
            // fixed only some of its enum's parameters (`Ok(found)`) — is open
            // at every parameter, though it has no argument to say so.
            Some(Type::Struct(_, arguments) | Type::Enum(_, arguments))
                if arguments.is_empty() && self.declares_generics(type_id) =>
            {
                false
            }
            Some(
                Type::Struct(_, arguments)
                | Type::Enum(_, arguments)
                | Type::Tuple(arguments, _)
                | Type::Dyn(_, arguments),
            ) => arguments
                .clone()
                .iter()
                .all(|inner| self.is_grounded(*inner)),
            Some(Type::Array(element, length)) => {
                let (element, length) = (*element, *length);
                self.is_grounded(element) && self.is_grounded(length)
            }
            Some(_) => true,
        }
    }

    /// Whether a nominal type's DECLARATION has generic parameters — the
    /// count an argument list is read against (B720's erased form).
    fn declares_generics(&self, type_id: TypeId) -> bool {
        match self.resolve(type_id) {
            Some(Type::Struct(struct_id, _)) => {
                self.program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| {
                        !declaration.generic_parameter_constraint_ids.is_empty()
                    })
            }
            Some(Type::Enum(enum_id, _)) => {
                self.program.enums.get(enum_id).is_some_and(|declaration| {
                    !declaration.generic_parameter_constraint_ids.is_empty()
                })
            }
            _ => false,
        }
    }

    /// The same, for a struct.
    fn struct_arguments_at(&self, expr_id: Id, struct_id: Id) -> Vec<TypeId> {
        // The POSITION's type, where the recorded one names the same struct but
        // could not ground it. `struct Handle<T> { index: i32, generation: i32 }`
        // has a PHANTOM parameter, so `Handle { index, generation }` inside
        // `impl Arena<T>` gives the analyzer nothing to infer `T` from and the
        // literal keeps the open argument — the emitter minted the open
        // instantiation while the signature said the concrete one, and rustc
        // saw two structs. It can narrow an answer and never change one: the
        // expectation is consulted only when it names the SAME declaration.
        if let Some(Type::Struct(expected, expected_arguments)) =
            self.expected_type.and_then(|type_id| self.resolve(type_id))
            && *expected == struct_id
            && expected_arguments.iter().all(|argument| {
                !matches!(
                    self.resolve(self.concrete(*argument)),
                    Some(Type::Generic(_))
                )
            })
        {
            let grounded: Vec<TypeId> = expected_arguments
                .iter()
                .map(|argument| self.concrete(*argument))
                .collect();
            if !grounded.is_empty() {
                return grounded;
            }
        }
        if let Some(Type::Struct(found, arguments)) = self
            .type_of(expr_id)
            .and_then(|type_id| self.resolve(type_id))
            && *found == struct_id
            && arguments.iter().all(|argument| self.is_grounded(*argument))
        {
            return arguments.clone();
        }
        // The position this literal is being emitted into, when it declares the
        // same struct with its arguments CLOSED — `variant_arguments`' fallback
        // for a variant constructor, which a struct literal needs for the same
        // reason: a trait default's `Taken { upstream = self, remaining = count }`
        // records `Taken<Self, T>` in the DEFAULT's own context, so the literal
        // and the declared return type minted two Rust structs and the body
        // handed back the wrong one (`generic-adapter-dispatch.vl`).
        if let Some(Type::Struct(found, expected)) =
            self.expected_type.and_then(|type_id| self.resolve(type_id))
            && *found == struct_id
            && expected.iter().all(|argument| self.is_grounded(*argument))
        {
            return expected.clone();
        }
        if let Some(Type::Struct(found, arguments)) = self
            .type_of(expr_id)
            .and_then(|type_id| self.resolve(type_id))
            && *found == struct_id
        {
            // Through the SUBSTITUTION in force: a literal written inside
            // `impl Arena<T>` records `Handle<T>`, and an instance emitted at
            // `T = i32` must build `Handle<i32>` rather than the open one — the
            // body said `Handle { .. }` and the signature said `Handle<i32>`,
            // so rustc saw two different structs.
            return arguments
                .iter()
                .map(|argument| self.concrete(*argument))
                .collect();
        }
        self.program
            .structs
            .get(&struct_id)
            .map(|declaration| declaration.generic_parameter_constraint_ids.clone())
            .unwrap_or_default()
    }

    fn field_name(&self, subject: Id, index: usize, span: Span) -> Result<String, Error> {
        let struct_of = |type_id: TypeId| match self.resolve(type_id) {
            Some(Type::Struct(id, _)) => Some(*id),
            _ => None,
        };
        let struct_id = self
            .type_of(subject)
            .and_then(struct_of)
            .or_else(|| self.call_value_head(subject).and_then(struct_of))
            .ok_or_else(|| unsupported("a field read of an unresolved subject", span))?;
        let declaration = self
            .program
            .structs
            .get(&struct_id)
            .ok_or_else(|| unsupported("a field read of an unresolved struct", span))?;
        declaration
            .fields
            .get(index)
            .map(|field| sanitize(field.name))
            .ok_or_else(|| unsupported("a field read past the struct's fields", span))
    }

    fn struct_literal(
        &mut self,
        struct_id: Id,
        arguments: &[TypeId],
        fields: &[(usize, Id)],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let declaration = self
            .program
            .structs
            .get(&struct_id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved struct literal", span))?;
        let entries =
            self.nominal_entries(&declaration.generic_parameter_constraint_ids, arguments);
        let instance = self.ensure_struct(struct_id, arguments, span)?;
        let mut parts = Vec::new();
        for (index, value) in fields.iter() {
            let field = declaration
                .fields
                .get(*index)
                .ok_or_else(|| unsupported("a struct field past the declaration", span))?;
            let name = sanitize(field.name);
            // The field's declared type under THIS instantiation, so a value
            // closed only by its position — a bare variant, a generic call left
            // open — closes from it.
            //
            // F73: the WHOLE declared type, not its head. Resolving the head
            // and restoring the substitution handed `cell = SignalCell::new(None)`
            // the expectation `SignalCell<Option<V>>` with `V` the struct's own
            // parameter, unbound once the instance's bindings were gone, and the
            // call closed `T` with it. So the instance's bindings stay in force
            // while the value is rendered, which is how the struct's own field
            // types are rendered ([`Self::ensure_struct`]).
            //
            // F82: except where they would REBIND what is already bound —
            // inside the struct's OWN impl, whose binders are the declaration's
            // parameters, a literal of another instantiation (`Pair<V, K>` in
            // `impl Pair<type K, type V>`) would rebind them under the value's
            // own types, and the value reads the method's. There the field's
            // type is rebuilt with the literal's arguments written in
            // ([`Self::substituted`]), which reads the same under the method's
            // bindings: `held: Maybe<V>` expects `Maybe<str>` where the guard
            // that stood here expected nothing, and `Maybe::Nothing` had no
            // position to close from.
            let rebinds = entries.iter().any(|(parameter, argument)| {
                self.current_substitution
                    .get(parameter)
                    .is_some_and(|bound| self.type_key(*bound) != self.type_key(*argument))
            });
            let (saved, expecting) = if rebinds {
                let expecting = self.substituted(field.type_id, &entries);
                (self.current_substitution.clone(), Some(expecting))
            } else {
                (
                    self.enter_substitution(entries.clone()),
                    Some(field.type_id),
                )
            };
            // A field declared `async |T| U` takes a future-answering closure.
            self.expects_async_value = self.program.async_fields.contains(&(struct_id, *index));
            let rendered = self.consumed_value_of_expecting(*value, expecting, depth);
            self.expects_async_value = false;
            self.current_substitution = saved;
            parts.push(format!("{name}: {}", rendered?));
        }
        if self.program.key_struct_id == Some(struct_id)
            || self.program.maybe_key_struct_id == Some(struct_id)
        {
            let access = self.composed_key_access(struct_id, fields, depth, span)?;
            parts.push(format!("{KEY_ACCESS}: {access}"));
        }
        Ok(format!("{} {{ {} }}", instance.name, parts.join(", ")))
    }

    // --- B711 S1b: struct keys natively (R11) ----------------------------------

    /// The Rust type of a `Key<S, F>` instance's access, `entries` its two
    /// bindings — a `MaybeKey`'s when `partial` (S3a).
    fn key_access_type(
        &mut self,
        entries: &[(TypeId, TypeId)],
        partial: bool,
        span: Span,
    ) -> Result<String, Error> {
        let [(_, root), (_, field)] = entries else {
            return Err(unsupported(
                "a `Key` whose type arguments are not two",
                span,
            ));
        };
        let root = self.rust_type(*root, span)?;
        let field = self.rust_type(*field, span)?;
        let access = if partial { "MaybeAccess" } else { "KeyAccess" };
        Ok(format!("vilan_rt::{access}<{root}, {field}>"))
    }

    /// The key struct (`Key` or `MaybeKey`) and the `S` and `F` of a
    /// key-typed expression, as Rust types.
    fn key_type_arguments(&mut self, key: Id, span: Span) -> Result<(Id, Vec<TypeId>), Error> {
        // A generic struct's literal (`Pair.left`) takes its arguments from
        // where it lands (R8), so its own record may be open where the
        // position's is not.
        let recorded = self
            .settled_value_type(key)
            .map(|type_id| self.deeply_resolved(type_id))
            .filter(|type_id| self.is_grounded(*type_id));
        let type_id = recorded
            .or_else(|| {
                let expected = self.expected_type?;
                let expected = self.deeply_resolved(expected);
                self.is_grounded(expected).then_some(expected)
            })
            .ok_or_else(|| unsupported("a struct key of an unresolved type", span))?;
        match self.resolve(type_id) {
            Some(Type::Struct(struct_id, arguments))
                if (self.program.key_struct_id == Some(*struct_id)
                    || self.program.maybe_key_struct_id == Some(*struct_id))
                    && arguments.len() == 2 =>
            {
                Ok((*struct_id, arguments.clone()))
            }
            _ => Err(unsupported("a struct key of an unresolved type", span)),
        }
    }

    /// `.a.b` — the Rust field chain of a TOTAL key's steps, each step the
    /// struct that declares the field and the field's position.
    fn key_field_chain(&self, steps: &[KeyLiteralStep], span: Span) -> Result<String, Error> {
        let mut chain = String::new();
        for step in steps {
            let field = step
                .field()
                .and_then(|(owner, index)| {
                    self.program
                        .structs
                        .get(&owner)
                        .and_then(|declaration| declaration.fields.get(index))
                })
                .ok_or_else(|| unsupported("a struct key step past its struct's fields", span))?;
            let _ = write!(chain, ".{}", sanitize(field.name));
        }
        Ok(chain)
    }

    /// The access of a key over `S` (`arguments` = `[S, F]`) whose field chain
    /// is `chain`: two non-capturing functions, so a literal allocates nothing
    /// for it.
    fn key_field_access(
        &mut self,
        arguments: &[TypeId],
        chain: &str,
        span: Span,
    ) -> Result<String, Error> {
        let [root, field] = arguments else {
            return Err(unsupported(
                "a `Key` whose type arguments are not two",
                span,
            ));
        };
        let root = self.rust_type(*root, span)?;
        let field = self.rust_type(*field, span)?;
        Ok(format!(
            "vilan_rt::KeyAccess::<{root}, {field}>::field(|subject| &subject{chain}, \
             |subject| &mut subject{chain})"
        ))
    }

    /// B711 S3a: the access of a `MaybeKey` literal over `S` (`arguments` =
    /// `[S, F]`): two non-capturing functions, each the field chain with a
    /// `match` at every variant step — `|subject| match &subject.shape {
    /// Shape::Rect(__slot0, ..) => Some(&(*__slot0)), _ => None }` — so a
    /// literal allocates nothing for it. A TOTAL literal held as a `MaybeKey`
    /// is its plain access, wrapped.
    fn maybe_key_literal_access(
        &mut self,
        arguments: &[TypeId],
        steps: &[KeyLiteralStep],
        span: Span,
    ) -> Result<String, Error> {
        let [root, field] = arguments else {
            return Err(unsupported(
                "a `MaybeKey` whose type arguments are not two",
                span,
            ));
        };
        if !vilan_core::analyzer::key_steps_are_partial(steps) {
            let chain = self.key_field_chain(steps, span)?;
            let total = self.key_field_access(arguments, &chain, span)?;
            return Ok(format!("vilan_rt::MaybeAccess::Total({total})"));
        }
        let (root, field) = (*root, *field);
        let read = self.maybe_key_probe(root, steps, false, span)?;
        let write = self.maybe_key_probe(root, steps, true, span)?;
        let root = self.rust_type(root, span)?;
        let field = self.rust_type(field, span)?;
        let operands = vilan_core::analyzer::key_operands(steps).count();
        if operands > 0 {
            // S3b: the projections hold the literal's values (`__kv0`, ..,
            // bound where it is written), each closure its own copy.
            let copies: String = (0..operands)
                .map(|at| format!("let __kv{at} = __kv{at}.clone(); "))
                .collect();
            return Ok(format!(
                "vilan_rt::MaybeAccess::<{root}, {field}>::capturing({{ {copies}move |subject: &{root}| {read} }}, \
                 {{ {copies}move |subject: &mut {root}| {write} }})"
            ));
        }
        Ok(format!(
            "vilan_rt::MaybeAccess::<{root}, {field}>::field(|subject| {read}, |subject| {write})"
        ))
    }

    /// The body of one `MaybeKey` projection over `subject` (of type `root`):
    /// an `Option<&F>` (`Option<&mut F>` when `mutable`).
    fn maybe_key_probe(
        &mut self,
        root: TypeId,
        steps: &[KeyLiteralStep],
        mutable: bool,
        span: Span,
    ) -> Result<String, Error> {
        let borrow = if mutable { "&mut " } else { "&" };
        // Each `match` opens around what follows it; the closers are written
        // at the end, innermost first.
        let mut out = String::new();
        let mut closers: Vec<&str> = Vec::new();
        let mut place = "(*subject)".to_string();
        let mut reached = self.deeply_resolved(root);
        let mut operand_at = 0;
        for (depth, step) in steps.iter().enumerate() {
            match *step {
                KeyLiteralStep::Field(owner, index) => {
                    let (name, declared, generics) = self
                        .program
                        .structs
                        .get(&owner)
                        .and_then(|declaration| {
                            let field = declaration.fields.get(index)?;
                            Some((
                                field.name,
                                field.type_id,
                                declaration.generic_parameter_constraint_ids.clone(),
                            ))
                        })
                        .ok_or_else(|| {
                            unsupported("a struct key step past its struct's fields", span)
                        })?;
                    let arguments = match self.resolve(reached) {
                        Some(Type::Struct(_, arguments)) => arguments.clone(),
                        _ => Vec::new(),
                    };
                    reached = self.declared_under(&generics, &arguments, declared);
                    let _ = write!(place, ".{}", sanitize(name));
                }
                KeyLiteralStep::Variant(owner, variant, slot) => {
                    let (generics, declared, width) = self
                        .program
                        .enums
                        .get(&owner)
                        .and_then(|declaration| {
                            let payload = &declaration.variants.get(variant)?.data_type_ids;
                            Some((
                                declaration.generic_parameter_constraint_ids.clone(),
                                *payload.get(slot)?,
                                payload.len(),
                            ))
                        })
                        .ok_or_else(|| {
                            unsupported("a variant key step past its variant's payload", span)
                        })?;
                    let arguments = match self.resolve(reached) {
                        Some(Type::Enum(_, arguments)) => arguments.clone(),
                        _ => Vec::new(),
                    };
                    let path = self.variant_path(owner, variant, &arguments, span)?;
                    let binding = format!("__slot{depth}");
                    let mut slots: Vec<String> = (0..slot).map(|_| "_".to_string()).collect();
                    slots.push(binding.clone());
                    if slot + 1 < width {
                        slots.push("..".to_string());
                    }
                    let _ = write!(
                        out,
                        "match {borrow}{place} {{ {path}({}) => ",
                        slots.join(", ")
                    );
                    closers.push(", _ => None }");
                    reached = self.declared_under(&generics, &arguments, declared);
                    place = format!("(*{binding})");
                }
                // S3b: a position, `Vec::get` (a fixed array's slice `get`),
                // and an entry, the map table's lookup by the held hash —
                // neither creates the place.
                KeyLiteralStep::Position(_) | KeyLiteralStep::Entry(_) => {
                    let operand = format!("__kv{operand_at}");
                    operand_at += 1;
                    let get = if mutable { "get_mut" } else { "get" };
                    let lookup = match (*step, self.resolve(reached).cloned()) {
                        (KeyLiteralStep::Position(_), Some(Type::Array(element, _))) => {
                            reached = self.deeply_resolved(element);
                            format!("{place}.{get}({operand})")
                        }
                        (KeyLiteralStep::Position(_), Some(Type::Struct(_, arguments)))
                            if arguments.len() == 1 =>
                        {
                            reached = self.deeply_resolved(arguments[0]);
                            format!("{place}.{get}({operand})")
                        }
                        (KeyLiteralStep::Entry(_), Some(Type::Struct(map, arguments)))
                            if arguments.len() == 2 =>
                        {
                            let table = self
                                .program
                                .structs
                                .get(&map)
                                .and_then(|declaration| declaration.fields.first())
                                .map(|field| sanitize(field.name))
                                .ok_or_else(|| unsupported("a map step into no map", span))?;
                            reached = self.deeply_resolved(arguments[1]);
                            format!("{place}.{table}.{get}(&{operand})")
                        }
                        _ => {
                            return Err(unsupported(
                                "a value key step into no list, array or map",
                                span,
                            ));
                        }
                    };
                    let binding = format!("__slot{depth}");
                    let _ = write!(out, "match {lookup} {{ Some({binding}) => ");
                    closers.push(", None => None }");
                    place = format!("(*{binding})");
                }
            }
        }
        let _ = write!(out, "Some({borrow}{place})");
        for closer in closers.iter().rev() {
            out.push_str(closer);
        }
        Ok(out)
    }

    /// A field's or payload slot's declared type, under its declaration's
    /// `generics` bound to `arguments`, resolved.
    fn declared_under(
        &mut self,
        generics: &[TypeId],
        arguments: &[TypeId],
        declared: TypeId,
    ) -> TypeId {
        let entries = self.nominal_entries(generics, arguments);
        let saved = self.enter_substitution(entries);
        let resolved = self.deeply_resolved(declared);
        self.current_substitution = saved;
        resolved
    }

    /// A key's access from its path's POSITIONS alone (a `const` key) — each
    /// step's index, and a variant step's payload slot — walking the declared
    /// field and payload types down from the root, for the key struct `kind`
    /// (`Key` or `MaybeKey`).
    fn key_access_from_positions(
        &mut self,
        kind: Id,
        arguments: &[TypeId],
        positions: &[ConstKeyStep],
        span: Span,
    ) -> Result<String, Error> {
        let root = arguments
            .first()
            .copied()
            .ok_or_else(|| unsupported("a `Key` with no root type", span))?;
        let mut reached = self.deeply_resolved(root);
        let mut steps = Vec::new();
        // S3b: a value step's value, bound as the literal's operand would be.
        let mut bindings = String::new();
        for position in positions {
            let (index, slot) = match position {
                ConstKeyStep::Declared(index, slot) => (index, slot),
                ConstKeyStep::Position(at) => {
                    let _ = write!(bindings, "let __kv{} = {at}usize; ", steps_operands(&steps));
                    steps.push(KeyLiteralStep::Position(Id(0)));
                    reached = match self.resolve(reached).cloned() {
                        Some(Type::Array(element, _)) => self.deeply_resolved(element),
                        Some(Type::Struct(_, arguments)) if arguments.len() == 1 => {
                            self.deeply_resolved(arguments[0])
                        }
                        _ => return Err(unsupported("a `const` key position into no list", span)),
                    };
                    continue;
                }
                ConstKeyStep::Entry(hash) => {
                    let hash = const_hash(hash)
                        .ok_or_else(|| unsupported("a `const` key entry of no hash", span))?;
                    let _ = write!(bindings, "let __kv{} = {hash}; ", steps_operands(&steps));
                    steps.push(KeyLiteralStep::Entry(Id(0)));
                    reached = match self.resolve(reached).cloned() {
                        Some(Type::Struct(_, arguments)) if arguments.len() == 2 => {
                            self.deeply_resolved(arguments[1])
                        }
                        _ => return Err(unsupported("a `const` key entry into no map", span)),
                    };
                    continue;
                }
            };
            let (step, generics, arguments, declared) =
                match (self.resolve(reached).cloned(), slot) {
                    (Some(Type::Struct(struct_id, arguments)), None) => {
                        let declaration =
                            self.program.structs.get(&struct_id).ok_or_else(|| {
                                unsupported("a `const` key through a non-struct", span)
                            })?;
                        let field = declaration.fields.get(*index).ok_or_else(|| {
                            unsupported("a `const` key step past its struct's fields", span)
                        })?;
                        (
                            KeyLiteralStep::Field(struct_id, *index),
                            declaration.generic_parameter_constraint_ids.clone(),
                            arguments,
                            field.type_id,
                        )
                    }
                    (Some(Type::Enum(enum_id, arguments)), Some(slot)) => {
                        let declaration =
                            self.program.enums.get(&enum_id).ok_or_else(|| {
                                unsupported("a `const` key through a non-enum", span)
                            })?;
                        let payload = declaration
                            .variants
                            .get(*index)
                            .and_then(|variant| variant.data_type_ids.get(*slot))
                            .copied()
                            .ok_or_else(|| {
                                unsupported("a `const` key step past its variant's payload", span)
                            })?;
                        (
                            KeyLiteralStep::Variant(enum_id, *index, *slot),
                            declaration.generic_parameter_constraint_ids.clone(),
                            arguments,
                            payload,
                        )
                    }
                    _ => return Err(unsupported("a `const` key this backend cannot walk", span)),
                };
            steps.push(step);
            reached = self.declared_under(&generics, &arguments, declared);
        }
        if self.program.maybe_key_struct_id == Some(kind) {
            let access = self.maybe_key_literal_access(arguments, &steps, span)?;
            if bindings.is_empty() {
                return Ok(access);
            }
            return Ok(format!("{{ {bindings}{access} }}"));
        }
        let chain = self.key_field_chain(&steps, span)?;
        self.key_field_access(arguments, &chain, span)
    }

    /// A key LITERAL (`Task.meta.owner`, `Doc.shape::Rect.0`) as a value:
    /// `std::key`'s layout — the path that is its identity — and its access,
    /// two non-capturing functions over the field chain (with a `match` at
    /// each variant step for a `MaybeKey`).
    fn key_literal(
        &mut self,
        id: Id,
        steps: &[KeyLiteralStep],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let (kind, arguments) = self.key_type_arguments(id, span)?;
        self.key_literal_of(kind, &arguments, steps, depth, span)
    }

    /// [`Self::key_literal`] at a known key struct (`Key` or `MaybeKey`) and
    /// its `[S, F]`.
    fn key_literal_of(
        &mut self,
        kind: Id,
        arguments: &[TypeId],
        steps: &[KeyLiteralStep],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let key = self.ensure_struct(kind, arguments, span)?.name;
        let path_id = self
            .program
            .structs
            .get(&kind)
            .and_then(|declaration| declaration.fields.first())
            .and_then(|field| match self.resolve(field.type_id) {
                Some(Type::Struct(path_id, _)) => Some(*path_id),
                _ => None,
            })
            .ok_or_else(|| unsupported("a `Key` whose path is no struct", span))?;
        let step_id = self
            .program
            .structs
            .get(&path_id)
            .and_then(|declaration| declaration.fields.first())
            .and_then(|field| match self.resolve(field.type_id) {
                Some(Type::Struct(_, element)) => element.first().copied(),
                _ => None,
            })
            .and_then(|element| match self.resolve(element) {
                Some(Type::Struct(step_id, _)) => Some(*step_id),
                _ => None,
            })
            .ok_or_else(|| unsupported("a `KeyPath` whose steps are no list of structs", span))?;
        // `KeyStep`'s fourth field, std's `StepKind`.
        let step_kind_id = self
            .program
            .structs
            .get(&step_id)
            .and_then(|declaration| declaration.fields.get(3))
            .and_then(|field| match self.resolve(field.type_id) {
                Some(Type::Enum(kind_id, _)) => Some(*kind_id),
                _ => None,
            })
            .ok_or_else(|| unsupported("a `KeyStep` with no step kind", span))?;
        let path = self.ensure_struct(path_id, &[], span)?.name;
        let step = self.ensure_struct(step_id, &[], span)?.name;
        let mut parts = Vec::new();
        // S3b: a value step's operand, bound where the literal is written.
        let operands = self.key_operand_bindings(steps, depth)?;
        let mut operand_at = 0;
        for literal_step in steps {
            let (index, name, kind) = match *literal_step {
                KeyLiteralStep::Position(_) => {
                    let position = format!("__kv{operand_at}");
                    operand_at += 1;
                    (position, "", self.variant_path(step_kind_id, 2, &[], span)?)
                }
                KeyLiteralStep::Entry(_) => {
                    let hash = format!("__kv{operand_at}.clone()");
                    operand_at += 1;
                    let kind_path = self.variant_path(step_kind_id, 3, &[], span)?;
                    ("0usize".to_string(), "", format!("{kind_path}({hash})"))
                }
                KeyLiteralStep::Field(owner, index) => (
                    format!("{index}usize"),
                    self.program
                        .structs
                        .get(&owner)
                        .and_then(|declaration| declaration.fields.get(index))
                        .map_or("", |field| field.name),
                    self.variant_path(step_kind_id, 0, &[], span)?,
                ),
                KeyLiteralStep::Variant(owner, variant, slot) => {
                    let declared = self
                        .program
                        .enums
                        .get(&owner)
                        .and_then(|declaration| declaration.variants.get(variant));
                    let width = declared.map_or(1, |declared| declared.data_type_ids.len());
                    let kind_path = self.variant_path(step_kind_id, 1, &[], span)?;
                    (
                        format!("{variant}usize"),
                        declared.map_or("", |declared| declared.name),
                        format!("{kind_path}({slot}usize, {width}usize)"),
                    )
                }
            };
            let owner = literal_step
                .owner()
                .map(|owner| self.program.key_step_owner(owner))
                .unwrap_or_default();
            parts.push(format!(
                "{step} {{ owner: vilan_rt::str_new({}), index: {index}, name: vilan_rt::str_new({}), kind: {kind} }}",
                rust_literal(&owner),
                rust_literal(name),
            ));
        }
        let access = if self.program.maybe_key_struct_id == Some(kind) {
            self.maybe_key_literal_access(arguments, steps, span)?
        } else {
            let chain = self.key_field_chain(steps, span)?;
            self.key_field_access(arguments, &chain, span)?
        };
        let value = format!(
            "{key} {{ erased: {path} {{ parts: vec![{}] }}, {KEY_ACCESS}: {access} }}",
            parts.join(", ")
        );
        // S3b: a literal holding a value is built where it is written.
        if !operands.is_empty() {
            return Ok(format!("{{ {operands}{value} }}"));
        }
        // Built once per thread and copied where it is written, as the JS
        // emitter hoists one constant per distinct literal: evaluating a
        // literal is a copy (one allocation, the path's list; its strings are
        // counted and its access is two function pointers).
        if let Some(name) = self.key_literals.get(&value) {
            return Ok(format!("{name}()"));
        }
        let name = format!("__key_literal{}", self.key_literals.len());
        let slot = self.next_type_slot;
        self.next_type_slot += 1;
        // B711 S2b: the value lives once per thread, leaked so a door can be
        // LENT it (`{name}_lent()`, a `&'static`): what a field-syntax read
        // hands a `[field_syntax]` method's key, which copies nothing.
        let mut out = String::new();
        let _ = writeln!(out, "fn {name}_lent() -> &'static {key} {{");
        let _ = writeln!(
            out,
            "    thread_local! {{ static KEY: &'static {key} = Box::leak(Box::new({value})); }}"
        );
        let _ = writeln!(out, "    KEY.with(|key| *key)");
        let _ = writeln!(out, "}}");
        let _ = writeln!(out, "fn {name}() -> {key} {{");
        let _ = writeln!(out, "    {name}_lent().clone()");
        let _ = writeln!(out, "}}");
        self.types.insert(slot, out);
        self.key_literals.insert(value, name.clone());
        Ok(format!("{name}()"))
    }

    /// B711 S3b: `let __kv0 = ..; ` for each value step's operand of a key
    /// literal, in step order — a position's `usize`, an entry's `Hash` —
    /// evaluated once, where the literal is written. Empty for a literal of
    /// field and variant steps.
    fn key_operand_bindings(
        &mut self,
        steps: &[KeyLiteralStep],
        depth: usize,
    ) -> Result<String, Error> {
        let mut out = String::new();
        for (at, operand) in vilan_core::analyzer::key_operands(steps).enumerate() {
            let value = self.expecting_nothing(|emitter| emitter.value_of(operand, depth))?;
            let _ = write!(out, "let __kv{at} = {value}; ");
        }
        Ok(out)
    }

    /// B711 S2b: the lent form of a key literal's rendering (`__key_literal3()`
    /// is `__key_literal3_lent()`), or `None` when `text` is no literal's.
    fn lent_key_literal(&self, text: &str) -> Option<String> {
        let name = text.strip_suffix("()")?;
        self.key_literals
            .values()
            .any(|literal| literal == name)
            .then(|| format!("{name}_lent()"))
    }

    /// The access of the key literals std writes, `kind` the struct built
    /// (`Key` or `MaybeKey`): `then`'s `Key { erased =
    /// self.erased.then(next.erased) }` (and `MaybeKey`'s twin), whose access
    /// composes the same two keys' accesses in the same order, so path and
    /// access cannot disagree (K5); and `maybe()`'s `MaybeKey { erased =
    /// self.erased }`, a total key's access wrapped. A key built any other way
    /// has no access to give it, and is refused by name.
    fn composed_key_access(
        &mut self,
        kind: Id,
        fields: &[(usize, Id)],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let refused = || unsupported("a `Key` built other than by a key literal or `then`", span);
        let Some(&(_, erased)) = fields.iter().find(|(index, _)| *index == 0) else {
            return Err(refused());
        };
        let is_key = |struct_id: Id| {
            self.program.key_struct_id == Some(struct_id)
                || self.program.maybe_key_struct_id == Some(struct_id)
        };
        let partial = self.program.maybe_key_struct_id == Some(kind);
        // `maybe()`: the erased path of a total key, read as is.
        if partial
            && let Some(&Expr::Field(key, struct_id, 0)) = self.program.entity_map.get(&erased)
            && self.program.key_struct_id == Some(struct_id)
        {
            let key = self.expecting_nothing(|emitter| emitter.expression(key, depth))?;
            return Ok(format!(
                "vilan_rt::MaybeAccess::total(&({key}).{KEY_ACCESS})"
            ));
        }
        let Some(&Expr::Call(call_id)) = self.program.entity_map.get(&erased) else {
            return Err(refused());
        };
        let call = self
            .program
            .function_calls
            .get(&call_id)
            .ok_or_else(refused)?;
        let mut halves = Vec::new();
        for argument in call.argument_ids.clone() {
            let Some(&Expr::Field(key, struct_id, 0)) = self.program.entity_map.get(&argument)
            else {
                return Err(refused());
            };
            if !is_key(struct_id) {
                return Err(refused());
            }
            halves.push(self.expecting_nothing(|emitter| emitter.expression(key, depth))?);
        }
        let [first, next] = halves.as_slice() else {
            return Err(refused());
        };
        let access = if partial { "MaybeAccess" } else { "KeyAccess" };
        Ok(format!(
            "vilan_rt::{access}::then(&({first}).{KEY_ACCESS}, &({next}).{KEY_ACCESS})"
        ))
    }

    /// The field positions of a key subscript's index when it is written as a
    /// key LITERAL (`s[Task.meta.owner]`) — the place is then the plain field
    /// chain, as on JS. `None` for a key held in a value.
    fn key_literal_steps(&self, index: Id) -> Option<Vec<KeyLiteralStep>> {
        let mut current = index;
        while let Some(Expr::Ascribe(inner)) = self.program.entity_map.get(&current) {
            current = *inner;
        }
        match self.program.entity_map.get(&current) {
            Some(Expr::Key(steps)) if !self.program.const_results.contains_key(&current) => {
                Some(steps.clone())
            }
            _ => None,
        }
    }

    /// The access a subscript through a key HELD in a value reaches with: the
    /// temp a hoist settled it in, or the key's own. A WRITE takes a copy (two
    /// pointers or a count), so the place holds no borrow of the key while it
    /// borrows the subject mutably: `s[s.k] = v` writes a field of `s` through
    /// a key `s` holds.
    fn held_key_access(&mut self, index: Id, depth: usize, writes: bool) -> Result<String, Error> {
        if let Some(name) = self.hoisted.get(&index) {
            return Ok(name.clone());
        }
        // B711 S1c: a tuple key is its position, `Copy`: it is its own access.
        if self.program.tuple_key_subscripts.contains_key(&index) {
            return self.expecting_nothing(|emitter| emitter.value_of(index, depth));
        }
        let key = self.expecting_nothing(|emitter| emitter.expression(index, depth))?;
        if writes {
            return Ok(format!("({key}).{KEY_ACCESS}.clone()"));
        }
        Ok(format!("({key}).{KEY_ACCESS}"))
    }

    /// `s[k]` read, over the rendered subject: the field chain for a literal,
    /// the field borrowed through the access for a held key.
    fn key_subscript_read(
        &mut self,
        subject_text: &str,
        index: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(steps) = self.key_literal_steps(index) {
            return Ok(format!(
                "{subject_text}{}",
                self.key_field_chain(&steps, span)?
            ));
        }
        let access = self.held_key_access(index, depth, false)?;
        if let Some(element) = self.tuple_key_element(index) {
            return Ok(format!("(*({subject_text}).tuple_ref{element}({access}))"));
        }
        Ok(format!("(*vilan_rt::key_ref(&{access}, &{subject_text}))"))
    }

    /// `s[k]` as a place the program writes, over the rendered subject place.
    fn key_subscript_place(
        &mut self,
        subject: Id,
        index: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(steps) = self.key_literal_steps(index) {
            let subject_text = self.mutable_place(subject, depth)?;
            return Ok(format!(
                "{subject_text}{}",
                self.key_field_chain(&steps, span)?
            ));
        }
        let subject_text = self.mutable_receiver(subject, depth)?;
        let access = self.held_key_access(index, depth, true)?;
        if let Some(element) = self.tuple_key_element(index) {
            return Ok(format!("(*({subject_text}).tuple_mut{element}({access}))"));
        }
        Ok(format!(
            "(*vilan_rt::key_mut(&{access}, &mut {subject_text}))"
        ))
    }

    /// B711 S1c: for a subscript through a TUPLE key, the turbofish naming the
    /// element's Rust type under this instance (`::<i32>`) — empty where the
    /// type does not render, leaving it to rustc — and `None` for any other
    /// subscript. A tuple key reaches its element through `Any`
    /// (`vilan_rt::tuple_ref` / `tuple_mut`), because a key minted for `T` also
    /// indexes every tuple mapped from `T`, so no one typed accessor fits it.
    fn tuple_key_element(&mut self, index: Id) -> Option<String> {
        let subscript = *self.program.tuple_key_subscripts.get(&index)?;
        let span = self.span_of(subscript);
        Some(
            self.type_of(subscript)
                .map(|type_id| self.deeply_resolved(type_id))
                .filter(|type_id| self.is_grounded(*type_id))
                .and_then(|type_id| self.rust_type(type_id, span).ok())
                .map(|element| format!("::<{element}>"))
                .unwrap_or_default(),
        )
    }

    /// The hoist of a key subscript's index ahead of a write (B105's order):
    /// a held key's access is settled in a `let`; a literal settles nothing,
    /// its place being a field chain.
    fn hoist_key_index(
        &mut self,
        index: Id,
        prelude: &mut String,
        depth: usize,
    ) -> Result<Option<String>, Error> {
        if self.key_literal_steps(index).is_some() {
            return Ok(None);
        }
        let access = self.held_key_access(index, depth, true)?;
        let name = format!("__hoist{}", self.hoisted.len());
        let _ = write!(prelude, "let {name} = {access}; ");
        Ok(Some(name))
    }

    fn for_each(
        &mut self,
        id: Id,
        iterable: Id,
        item: Option<Id>,
        statements: &[Id],
        tail: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        // Only a `List` and a fixed array iterate natively in S1a. Anything
        // else is an `Iterator` impl, which is a monomorphised generic — S1b's.
        // The iterable may be written `&mut xs`, whose own id carries no type —
        // ask about the place it views.
        let iterable_place = match self.program.entity_map.get(&iterable) {
            Some(Expr::Reference(operand, _)) => *operand,
            _ => iterable,
        };
        let iterates_something_else = self
            .type_of(iterable_place)
            .and_then(|type_id| self.resolve(type_id))
            .is_some_and(|resolved| match resolved {
                Type::Array(_, _) => false,
                Type::Struct(struct_id, _) => self
                    .program
                    .structs
                    .get(struct_id)
                    .is_none_or(|declaration| declaration.name != "List"),
                // An unresolved iterable is not a refusal: a list LITERAL
                // carries no type on its own id, and refusing on silence would
                // refuse the commonest loop in the corpus.
                _ => false,
            });
        // F95: a `HashSet` iterates its members in INSERTION order on both
        // backends — std stores each value as a KEY of the set's `table`
        // (M191), and the JS backend's `__set_iter` walks that table's keys.
        // Natively the table is the runtime's insertion-ordered map, and
        // `keys()` is the walk: a copy of each member (rule 1's element copy),
        // taken before the body runs, as JS's array iterator takes it.
        if self.for_each_iterates_a_set(id) {
            let set_text = self.expression(iterable_place, depth)?;
            let binder = match item {
                Some(item) => self.binding_name(item),
                None => "_".to_string(),
            };
            let mut body = String::new();
            self.emit_block(statements, tail, &mut body, depth + 1)?;
            let pad = Self::indent(depth);
            return Ok(format!(
                "for {binder} in ({set_text}).table.keys().into_iter() {{\n{body}{pad}}}"
            ));
        }
        if iterates_something_else {
            return self.for_each_iterator(id, iterable, item, statements, tail, depth, span);
        }
        let iterable_text = self.expression(iterable, depth)?;
        let binder = match item {
            Some(item) => self.binding_name(item),
            None => "_".to_string(),
        };
        let mut body = String::new();
        self.emit_block(statements, tail, &mut body, depth + 1)?;
        let pad = Self::indent(depth);
        // A `for` over a place the loop does not own only READS it (spec §6.1's
        // "a temporary that only reads"), so it iterates a borrow. A `&mut`
        // iteration is recorded on `for_each_views`.
        // A `for` over a place the loop does not own binds VALUES (rule 1: the
        // element is a copy), which is `.clone().into_iter()` natively — the
        // borrow `&container` would bind `&T` and every use of the binder would
        // then be a reference where the program wrote a value. A `&mut`
        // iteration is the one that really binds views, and it is recorded on
        // `for_each_views`.
        let iteration = match self.program.for_each_views.get(&item.unwrap_or(Id(0))) {
            Some(true) => format!("({iterable_text}).iter_mut()"),
            Some(false) => format!("({iterable_text}).iter()"),
            // A read out of a cell — a boxed binding, or a spine over one or
            // over a `Shared` view — is already the copy (F103).
            None if self.boxed_root(iterable).is_some()
                || self.reads_through_a_shared_view(iterable) =>
            {
                format!("({iterable_text}).into_iter()")
            }
            None => format!("({iterable_text}).clone().into_iter()"),
        };
        Ok(format!("for {binder} in {iteration} {{\n{body}{pad}}}"))
    }

    /// A `for` over an **`Iterator` impl** — the largest refusal class this
    /// backend had (F18 slice 2; `std::range`'s `Range` is the one every
    /// counted loop in std goes through, and `Bytes::to_hex` is why the exit
    /// program needed it).
    ///
    /// The lowering is the JS emitter's, expressed in Rust's own `while let`:
    /// the analyzer records the loop's `next` member on `for_each_next`, so the
    /// protocol is not re-derived here — it is READ, from the same record the
    /// other backend reads, which is what keeps the two from having two
    /// opinions about which `next` a loop calls.
    ///
    /// ```text
    /// `for x in r { .. }`  →  `{ let mut it = r; while let Some(x) = next(&mut it) { .. } }`
    /// ```
    ///
    /// `next` takes `&mut self`, so the iterator is a `mut` binding of its own
    /// and the receiver is a borrow of it: the loop ADVANCES the iterator, and
    /// an iterator advanced through a copy would not terminate. The binding is
    /// scoped to a block so the name cannot collide with the body's.
    ///
    /// An iterator whose `next` resolves to an intrinsic or to a host binding
    /// is refused by name rather than guessed at — no `Iterator` impl in std is
    /// either, and one that were would need its own arm.
    /// F95: whether a `for` walks a `HashSet` — read off the loop's own
    /// recorded iterable type, as the JS transformer's
    /// `for_each_iterates_a_set` reads it.
    fn for_each_iterates_a_set(&self, for_each_id: Id) -> bool {
        self.program
            .for_each_iterable_types
            .get(&for_each_id)
            .map(|type_id| self.concrete(*type_id))
            .and_then(|type_id| self.resolve(type_id))
            .is_some_and(|resolved| match resolved {
                Type::Struct(struct_id, _) => self
                    .program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| declaration.name == "HashSet"),
                _ => false,
            })
    }

    /// F153: whether a `for .. in` over `iterable` borrows it rather than
    /// moving it into the loop's iterator — an OWNED binding this frame holds
    /// as a plain Rust place (a `let` in [`Emitter::for_each_resource_subjects`],
    /// or a parameter received by value) whose type, under this instance, is a
    /// `[resource]`. A loan, a view, a captured or boxed binding, a module
    /// binding and every temporary keep the move.
    fn for_each_borrows_its_subject(&self, iterable: Id) -> bool {
        let binding = match self.program.entity_map.get(&iterable) {
            Some(Expr::Local(binding)) => {
                if !self.for_each_resource_subjects.contains(binding) {
                    return false;
                }
                *binding
            }
            Some(Expr::Parameter(binding)) => *binding,
            _ => return false,
        };
        !self.boxed.contains(&binding)
            && !self.module_bindings.contains(&binding)
            && self.moves_an_owned_resource(iterable)
    }

    fn for_each_iterator(
        &mut self,
        id: Id,
        iterable: Id,
        item: Option<Id>,
        statements: &[Id],
        tail: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let Some(next_id) = self.program.for_each_next.get(&id).copied() else {
            return Err(unsupported(
                concat!(
                    "a `for` over anything but a `List` ",
                    "(an `Iterator` impl is a monomorphised generic)"
                ),
                span,
            ));
        };
        let iterable_place = match self.program.entity_map.get(&iterable) {
            Some(&Expr::Reference(place, _)) => place,
            _ => iterable,
        };
        let Some(subject) = self
            .type_of(iterable_place)
            .map(|type_id| self.concrete(type_id))
        else {
            return Err(unsupported(
                "a `for` over an iterator of unresolved type",
                span,
            ));
        };
        let preferred = self.program.bound_dispatch_traits.get(&id).cloned();
        // F95: the member the analyzer recorded — `next`, or `next_mut` for a
        // `for e in &mut c` loop — by its own name.
        let member = self
            .program
            .functions
            .get(&next_id)
            .map_or("next", |function| function.name);
        let Some(NativeDispatch::Call(next)) =
            self.resolve_dispatch(subject, member, &[], preferred, span)?
        else {
            return Err(unsupported(
                "a `for` over an iterator whose `next` is not an ordinary member",
                span,
            ));
        };
        // papers-54's F?3: an INHERENT `next` that awaits (`next(self):
        // Option<T>` whose body suspends — the shape `fs::Watcher` and
        // `BodyReader` pull by hand) is awaited at every step, as the JS
        // lowering awaits it (`for_each_next_dispatch`'s `async_functions`
        // answer). The trait form stays refused for an async `next` by the
        // `&mut`-across-suspension rule, so the recorded member is the one
        // asked.
        let awaits = self.program.async_functions.contains(&next_id);
        let step = |call: String| {
            if awaits { Self::awaited(&call) } else { call }
        };
        // papers-54's B?2: the context arguments the context pass threaded to
        // the loop's `next` (`Program::for_each_context_arguments`), after the
        // receiver — a hidden parameter's read, a `Some(..)` of one, `None`.
        // F168: each one stands at the `next` parameter after the receiver
        // in its position, and is passed only where the instance declares
        // that parameter — the rule of an ordinary call's arguments.
        let next_parameters: Vec<Id> = self
            .instance_target(&next)
            .and_then(|target| self.program.functions.get(&target))
            .map(|function| function.parameters.iter().skip(1).copied().collect())
            .unwrap_or_default();
        let mut context_arguments = String::new();
        for (position, argument_id) in self
            .program
            .for_each_context_arguments
            .get(&id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            if let Some(parameter) = next_parameters.get(position)
                && !self.instance_declares(Some(&next), *parameter)
            {
                continue;
            }
            context_arguments.push_str(", ");
            context_arguments.push_str(&self.value_of(argument_id, depth)?);
        }
        // F95: `for e in &mut c` drives `next_mut` on the container ITSELF —
        // each element a writable view into it — so the place is borrowed
        // for every step rather than copied.
        if let Some(&Expr::Reference(place, true)) = self.program.entity_map.get(&iterable) {
            let place_text = self.mutable_place(place, depth)?;
            let binder = match item {
                Some(item) => self.binding_name(item),
                None => "_".to_string(),
            };
            let mut body = String::new();
            self.emit_block(statements, tail, &mut body, depth + 1)?;
            let pad = Self::indent(depth);
            let next_step = step(format!("{next}(&mut {place_text}{context_arguments})"));
            return Ok(format!(
                "while let Some({binder}) = {next_step} {{\n{body}{pad}}}"
            ));
        }
        // F153: a `[resource]` PLACE the loop walks is LOANED to it — the
        // analyzer drops the binding after the loop (`std::mem::drop(ticks)`),
        // so a move into the iterator was a use after move (rustc E0382). The
        // place is borrowed for the loop and every step reborrows it; a
        // TEMPORARY subject (`for k in keys()`) still moves into the iterator.
        if self.for_each_borrows_its_subject(iterable) {
            let place_text = self.mutable_place(iterable, depth)?;
            let binder = match item {
                Some(item) => self.binding_name(item),
                None => "_".to_string(),
            };
            let mut body = String::new();
            self.emit_block(statements, tail, &mut body, depth + 2)?;
            let pad = Self::indent(depth);
            let inner = Self::indent(depth + 1);
            let next_step = step(format!("{next}(iterator{context_arguments})"));
            return Ok(format!(
                "{{\n{inner}let iterator = &mut {place_text};\n\
                 {inner}while let Some({binder}) = {next_step} {{\n{body}{inner}}}\n{pad}}}"
            ));
        }
        // The iterable is CONSUMED by the loop (the iterator is advanced), so a
        // read of a place copies — rule 1's answer at a consuming position.
        let iterable_text = self.consumed_value_of(iterable_place, depth)?;
        let binder = match item {
            Some(item) => self.binding_name(item),
            None => "_".to_string(),
        };
        let mut body = String::new();
        self.emit_block(statements, tail, &mut body, depth + 2)?;
        let pad = Self::indent(depth);
        let inner = Self::indent(depth + 1);
        let next_step = step(format!("{next}(&mut iterator{context_arguments})"));
        Ok(format!(
            "{{\n{inner}let mut iterator = {iterable_text};\n\
             {inner}while let Some({binder}) = {next_step} {{\n{body}{inner}}}\n{pad}}}"
        ))
    }

    fn closure(&mut self, closure_id: Id, depth: usize, span: Span) -> Result<String, Error> {
        let closure = self
            .program
            .closures
            .get(&closure_id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved closure", span))?;
        // J6: an `async` closure VALUE. Natively its type is different in kind
        // — a closure that answers a future, not a value — and a callee handed
        // one at one site and a synchronous closure at another is compiled TWICE
        // on the JS backend (async-polymorphism.md A.1's adapted instances,
        // which this emitter does not model: it monomorphizes on types, and
        // asyncness is not one). So it is named rather than emitted. The spawn
        // (`async <body>`) and the runtime helpers that take a body do NOT come
        // through here — they read the body directly and wrap it in a future.
        // F20: a DECLARED-async position takes a future-answering closure, and
        // that is exactly what this is — so the refusal below is lifted there.
        // What stays refused is the UNDECLARED case, which is the hard half
        // (F22's adapted instances): a callee taking an async closure at one
        // call site and a synchronous one at another is compiled twice on the JS
        // backend, and this emitter monomorphizes on types, of which asyncness
        // is not one.
        let wants_a_future = std::mem::take(&mut self.expects_async_value);
        // F22: a closure the analyzer marked async UNDER THIS INSTANCE's bits
        // — `|url| { sleep(1); url.len() }` handed to `map` is one, and the
        // instance it lands in is the async one.
        let adapted_async = self
            .current_instance
            .as_ref()
            .is_some_and(|instance| instance.async_closures.contains(&closure_id));
        let wants_a_future = wants_a_future || adapted_async;
        // F18 slice 2: an inferred-async closure at a position declared
        // SYNCHRONOUS and answering `void` is a FLOATING body, and that is not
        // an adapted instance — it is the shape node has when it drops the
        // promise a void callback returned. `std::http`'s `upgrade_handler` is
        // declared `|NodeRequest, NodeSocket, Bytes| void` while A40's
        // `authorize` hook inside it may await, which is exactly the case:
        // nothing observes the result on either backend, so the body is
        // SPAWNED and the closure answers `()`. An unhandled failure reports
        // through the unobserved-task path, which is what node does with a
        // rejected floating promise.
        //
        // The `void` test is the whole of the licence. A closure answering a
        // VALUE cannot have its future dropped — its caller reads the value —
        // and that one really is F22's adapted instance.
        let is_async_closure = self.program.async_functions.contains(&closure_id);
        let floats = is_async_closure && !wants_a_future && self.closure_answers_void(&closure);
        if is_async_closure && !wants_a_future && !floats {
            let rendered = self.host_gap(
                "an `async` closure as a VALUE (a callee taking one at one call site and a \
                 synchronous closure at another is an adapted instance)"
                    .to_string(),
                span,
            );
            // F29: a refused closure's BODY is the other half of what a census
            // loses at a refusal — `createServer`'s handler is one of these.
            self.census_walk(&[closure.return_], depth);
            return rendered;
        }
        // F74: a parameter the analyzer left untyped — `Shared::new(|_key| {})`
        // under `Shared<|Hash| void>`, where nothing in the literal constrains
        // `_key` and the annotation reaches the call's `T` only — takes the
        // position's: the closure type the literal is rendered into.
        let positioned: Vec<TypeId> =
            match self.expected_type.and_then(|type_id| self.resolve(type_id)) {
                Some(Type::Closure(expected, _, _, _))
                    if expected.len() == closure.parameters.len() =>
                {
                    expected.clone()
                }
                _ => Vec::new(),
            };
        let mut parameters = Vec::new();
        let mut signature = Vec::new();
        for (index, parameter_id) in closure.parameters.iter().enumerate() {
            let (binder, rendered) =
                self.parameter_parts_at(*parameter_id, positioned.get(index).copied(), span)?;
            parameters.push(format!("{binder}: {rendered}"));
            signature.push(rendered);
        }
        // F44: the literal IS the counted `dyn Fn` every closure type renders
        // as (F16), from the moment it is built — not an `Rc` of its own
        // anonymous closure type that coerces only where the position happens
        // to name the target. Where nothing names it, Rust's inference takes
        // the anonymous type: `Shared::new([])` pushed a closure became a
        // `Vec<Rc<{closure}>>`, so a second closure was "a different closure"
        // and one that READ the list it was pushed into was "a cyclic type of
        // infinite size" (the closure's type contained the list that contained
        // the closure). The parameter types are the literal's own, so a view
        // parameter keeps its higher-ranked `&mut`; the return is left to
        // inference, which the body answers.
        // F53: ...except where the body is erased to an OBJECT. The object is
        // then the answer, and a caller that dispatches through it
        // (`erase(r).get()`) needs the type before the body has settled it —
        // rustc will not resolve a method on `_`. A synchronous body only: an
        // async one answers a future of the object.
        let returns = match self.program.dyn_coercions.get(&closure.return_).cloned() {
            Some((subject, trait_id, arguments))
                if !is_async_closure
                    && !matches!(
                        self.type_entry(&self.concrete(subject)),
                        Some(Type::Dyn(..))
                    ) =>
            {
                let object = self.ensure_object_trait(trait_id, &arguments, span)?;
                format!("vilan_rt::Dyn<dyn {}>", object.name)
            }
            // A floating closure answers nothing: its body is spawned.
            _ if floats => "()".to_string(),
            _ => self.written_closure_return(&closure, wants_a_future, span)?,
        };
        let as_counted = format!(
            " as std::rc::Rc<dyn Fn({}) -> {returns}>",
            signature.join(", ")
        );
        // A `move` closure takes its captures by value, so a captured CELL has
        // to be a handle of its own — otherwise the binding outside is moved
        // into the closure and every later read of it is a use-after-move.
        //
        // The scan runs BEFORE the body is walked, because the body's own reads
        // of a capture need the set: see [`Emitter::closure_captures`].
        // The scan is given the BODY, so this closure's own parameters are
        // declared-inside by seeding rather than by the walk — and so are the
        // names a TUPLE PARAMETER's destructures bind (F18): `|(value, factor)|
        // value * factor` has one parameter, an unnamed tuple, and `value` and
        // `factor` are declared by `parameter_destructures`, which the body walk
        // never visits. Without them in the seed both read as captures and the
        // prelude cloned them before either existed.
        let declared_inside_seed: HashSet<Id> = self.closure_parameter_bindings(&closure);
        let mut declared_inside: HashSet<Id> = declared_inside_seed.clone();
        let mut referenced = HashSet::new();
        let mut visited = HashSet::new();
        self.scan_closure(
            closure.return_,
            &mut declared_inside,
            &mut referenced,
            &mut visited,
        );
        let captured: HashSet<Id> = referenced
            .iter()
            .filter(|binding| !declared_inside.contains(binding))
            .copied()
            .collect();
        let captures = self.closure_capture_handles(&captured);
        let saved_referenced = self.referenced_hidden.take();
        self.closure_captures.push(captured);
        let body = self.closure_body(&closure, depth);
        self.closure_captures.pop();
        let named_inside = self.referenced_hidden.replace(saved_referenced);
        self.referenced_hidden
            .borrow_mut()
            .extend(named_inside.iter().copied());
        let body = body?;
        // F168: a hidden context parameter the scan saw read but the body no
        // longer names — its one read was an argument the callee instance
        // does not declare — is not captured either, so the enclosing
        // instance need not declare it for the closure's sake.
        let captures: Vec<Id> = captures
            .into_iter()
            .filter(|binding| {
                !self.program.context_hidden_parameters.contains_key(binding)
                    || named_inside.contains(binding)
            })
            .collect();
        let prelude = self.capture_prelude_over(&captures, Some(closure.return_));
        // A future-answering closure answers `Boxed<R>` on every call, so its
        // body is an `async move` block behind `pin_future`. The captures are
        // cloned a SECOND time inside the closure: the block is `move` and takes
        // them, which would make the closure itself `FnOnce` and no
        // `Rc<dyn Fn>` at all.
        if wants_a_future {
            let inner = self.async_capture_prelude_declaring(
                closure.return_,
                &declared_inside_seed,
                Some(&named_inside),
            );
            return Ok(format!(
                "{{ {prelude}std::rc::Rc::new(move |{}| {{ {inner}vilan_rt::executor::pin_future(async move {{ {body} }}) }}){as_counted} }}",
                parameters.join(", ")
            ));
        }
        // The floating body: the same `async move` block, spawned rather than
        // handed back, so the closure's own type is the synchronous one the
        // position declares. The origin is the enclosing function's, as it is
        // for a written spawn.
        if floats {
            let inner = self.async_capture_prelude_declaring(
                closure.return_,
                &declared_inside_seed,
                Some(&named_inside),
            );
            let origin = rust_string(self.current_origin.unwrap_or("a floating handler"));
            return Ok(format!(
                "{{ {prelude}std::rc::Rc::new(move |{}| {{ {inner}vilan_rt::executor::spawn(async move {{ {body} }}, {origin}); }}){as_counted} }}",
                parameters.join(", ")
            ));
        }
        // F104: a body that DIVERGES — `|| panic("x")`, a block ending in a
        // `panic` — is typed `!` by rustc when the return is left to
        // inference, and a `!`-returning closure is no `dyn Fn() -> ()` (E0271).
        // Its return is written instead: the position's, which every path
        // that does not diverge would have answered.
        let written_return = if returns != "_"
            && vilan_core::analyzer::Divergence::of_program(self.program).expr(closure.return_)
        {
            format!(" -> {returns}")
        } else {
            String::new()
        };
        // F16: a closure VALUE is counted, because the emitter cannot see from
        // here whether the position it lands in stores it. `Rc::new` is the
        // shape the probe's R-1 finding forced.
        Ok(format!(
            "{{ {prelude}std::rc::Rc::new(move |{}|{written_return} {{ {body} }}){as_counted} }}",
            parameters.join(", ")
        ))
    }

    /// The bindings a `move` closure over `captured` takes a HANDLE of
    /// (`let name = name.clone();` ahead of it), in a stable order — shared by
    /// a closure literal and F96's synthesized continuation closures.
    fn closure_capture_handles(&self, captured: &HashSet<Id>) -> Vec<Id> {
        // Every capture gets a handle of its own, not only the boxed ones: a
        // `move` closure takes the whole binding whatever the body does with it
        // (Rust 2021 captures the PATH, and `&item` inside a `move` closure
        // still captures `item` by value), so the enclosing frame loses it —
        // `Owner::take` hands `item` to a cleanup closure and then RETURNS it.
        //
        // Two shapes are skipped because `.clone()` would change their type
        // rather than copy them: a parameter received by reference (a `&T` is
        // `Copy`, so the frame keeps it, and `(&T).clone()` derefs to `T`), and
        // a binding that holds a view, for the same reason.
        let mut captures: Vec<Id> = captured
            .iter()
            .copied()
            .filter(|binding| {
                // A module-level binding is read through its own `thread_local!`
                // cell and has no local name to shadow; a `Local` naming an enum
                // VARIANT is not a place at all.
                if self.module_bindings.contains(binding) {
                    return false;
                }
                if self.boxed.contains(binding) {
                    return true;
                }
                if self.binding_holds_a_view(*binding) {
                    return false;
                }
                if self.program.context_hidden_parameters.contains_key(binding) {
                    return true;
                }
                match self.program.parameters.get(binding) {
                    Some(parameter) => {
                        self.receiving_form(parameter) == Receiving::ByValue
                            || self.is_a_value_received_by_reference(parameter)
                    }
                    None => self.program.variables.contains_key(binding),
                }
            })
            .collect();
        captures.sort_by_key(|binding| binding.0);
        captures
    }

    /// The capture prelude for [`Self::closure_capture_handles`]' answer,
    /// counting the copies F50's census column reads.
    fn capture_prelude(&mut self, captures: &[Id]) -> String {
        self.capture_prelude_over(captures, None)
    }

    /// [`Self::capture_prelude`] for a closure whose body is `body`: a
    /// captured struct KEY the body reads only as a subscript's index
    /// (`held[key]`) is captured as its ACCESS alone (B711 S2b), a
    /// [`vilan_rt::KeyHeld`] — two function pointers or one count, where the
    /// whole key is a copy of its path's list. Every subscript reaches a held
    /// key through its `__access` field, which the holder keeps under the same
    /// name, so the body is emitted unchanged. What std's store handles hand
    /// their closures is exactly this: `|held, f| f(&held[key])`.
    fn capture_prelude_over(&mut self, captures: &[Id], body: Option<Id>) -> String {
        let access_only: HashSet<Id> = match body {
            Some(body) => captures
                .iter()
                .copied()
                .filter(|binding| self.captures_only_a_key_access(*binding, body))
                .collect(),
            None => HashSet::new(),
        };
        self.capture_copies += captures
            .iter()
            .filter(|binding| !access_only.contains(binding) && self.capture_is_a_copy(**binding))
            .count();
        captures
            .iter()
            .map(|binding| {
                let name = self.binding_name(*binding);
                if access_only.contains(binding) {
                    let holder = match self.binding_is_a_maybe_key(*binding) {
                        true => "MaybeKeyHeld",
                        false => "KeyHeld",
                    };
                    return format!(
                        "let {name} = vilan_rt::{holder} {{ {KEY_ACCESS}: {name}.{KEY_ACCESS}.clone() }}; "
                    );
                }
                // A plain `self` arrives as a `&T` natively, and a closure the
                // counted `Rc<dyn Fn>` stores cannot hold a borrow of the
                // caller's frame — `ListCell::set` hands `SignalCell::update` a
                // closure that records into `self.log`, and rustc refused the
                // `'static` it needs. The receiver is a VALUE in vilan (a bare
                // `self` is a copy), so the capture takes a copy of it, which is
                // what capturing a by-value parameter already does.
                //
                // `name.clone()` IS that copy for a `&T` (method lookup finds
                // `T::clone` at the by-value step, before it would autoref to
                // clone the reference) — and it stays right where an enclosing
                // `async move` block has ALREADY rebound the parameter to an
                // owned `T` ([`Emitter::async_capture_prelude`]), which the
                // `(*name).clone()` spelling this replaces could not be: a
                // closure handed to `reply_promise` inside
                // `SocketTransport::call`'s `async` body dereferenced an owned
                // `SocketTransport` and rustc refused it (F1 S1b).
                format!("let {name} = {name}.clone(); ")
            })
            .collect()
    }

    /// B711 S2b: whether `binding` holds std's `Key` and every read of it
    /// under `body` is the index of a key subscript — what lets a closure
    /// capture the key's access alone ([`Self::capture_prelude_over`]). A
    /// boxed binding (written after the closure is made) keeps its cell.
    ///
    /// B711 S3c: and its twin for std's `MaybeKey`, every read of which under
    /// `body` is the RECEIVER of one of its continuations (`key.view(held,
    /// f)`), which reach a held key through its `__access` field too.
    fn captures_only_a_key_access(&self, binding: Id, body: Id) -> bool {
        if self.boxed.contains(&binding) {
            return false;
        }
        let maybe = self.binding_is_a_maybe_key(binding);
        if !maybe && !self.binding_is_a_struct(binding, self.program.key_struct_id) {
            return false;
        }
        let names_it = |id: &Id| matches!(self.program.entity_map.get(id), Some(Expr::Local(read)) if *read == binding);
        // A continuation call whose receiver is the binding: its other
        // arguments are walked, its receiver is the access.
        let continuation_through = |id: Id| -> Option<Vec<Id>> {
            let Some(Expr::Call(call_id)) = self.program.entity_map.get(&id) else {
                return None;
            };
            let call = self.program.function_calls.get(call_id)?;
            let Some(Expr::Local(target)) = self.program.entity_map.get(&call.subject_id) else {
                return None;
            };
            let continuation = matches!(
                self.program.intrinsics.get(target),
                Some(
                    Intrinsic::MaybeKeyGet
                        | Intrinsic::MaybeKeyView
                        | Intrinsic::MaybeKeyChange
                        | Intrinsic::MaybeKeyPut
                )
            );
            let (receiver, rest) = call.argument_ids.split_first()?;
            (continuation && names_it(receiver)).then(|| rest.to_vec())
        };
        let mut pending = vec![body];
        let mut visited: HashSet<Id> = HashSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            if maybe && let Some(arguments) = continuation_through(id) {
                pending.extend(arguments);
                continue;
            }
            match self.program.entity_map.get(&id) {
                Some(Expr::Local(read)) if *read == binding => return false,
                Some(Expr::Index(subject, index))
                    if !maybe && self.program.key_subscripts.contains(&id) && names_it(index) =>
                {
                    pending.push(*subject);
                    continue;
                }
                Some(Expr::Variable(declared)) => {
                    if let Some(initial) = self
                        .program
                        .variables
                        .get(declared)
                        .and_then(|variable| variable.initial)
                    {
                        pending.push(initial);
                    }
                }
                _ => {}
            }
            pending.extend(vilan_core::captures::expression_children(self.program, id));
        }
        true
    }

    /// Whether `binding` (a variable or a parameter) holds the struct
    /// `struct_id` (std's `Key` or `MaybeKey`), at any arguments.
    fn binding_is_a_struct(&self, binding: Id, struct_id: Option<Id>) -> bool {
        let Some(struct_id) = struct_id else {
            return false;
        };
        let type_id = self
            .program
            .variables
            .get(&binding)
            .map(|variable| variable.type_id)
            .or_else(|| {
                self.program
                    .parameters
                    .get(&binding)
                    .map(|parameter| parameter.type_id)
            });
        type_id.is_some_and(|type_id| {
            matches!(self.resolve(type_id), Some(Type::Struct(id, _)) if *id == struct_id)
        })
    }

    /// B711 S3c: whether `binding` holds std's `MaybeKey`.
    fn binding_is_a_maybe_key(&self, binding: Id) -> bool {
        self.binding_is_a_struct(binding, self.program.maybe_key_struct_id)
    }

    /// Whether a closure's capture prelude COPIES `binding`'s value (F50's
    /// census column) rather than bumping a count: a boxed binding is its
    /// `Captured` cell, a closure an `Rc`, a context value and the counted host
    /// handles (`Shared`, `Weak`, the executor's) are handles, a `str` is an
    /// `Rc<str>`, and a scalar copies nothing worth counting.
    fn capture_is_a_copy(&self, binding: Id) -> bool {
        if self.boxed.contains(&binding)
            || self
                .program
                .context_hidden_parameters
                .contains_key(&binding)
        {
            return false;
        }
        let type_id = self
            .program
            .variables
            .get(&binding)
            .map(|variable| variable.type_id)
            .or_else(|| {
                self.program
                    .parameters
                    .get(&binding)
                    .map(|parameter| parameter.type_id)
            });
        let Some(type_id) = type_id else {
            return true;
        };
        if self.is_numeric_scalar(type_id) || self.is_str_type(type_id) {
            return false;
        }
        match self.resolve(type_id) {
            Some(Type::Closure(..)) => false,
            Some(Type::Enum(enum_id, _)) => self.program.bool_enum_id != Some(*enum_id),
            Some(Type::Struct(struct_id, _)) => {
                !self
                    .program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| {
                        declaration.external
                            && matches!(
                                declaration.name,
                                "Shared"
                                    | "Weak"
                                    | "Task"
                                    | "Nursery"
                                    | "CancelSignal"
                                    | "TimerHandle"
                            )
                    })
            }
            _ => true,
        }
    }

    /// The return type a closure literal's `dyn Fn` cast WRITES (F67), or
    /// `_` to leave it to Rust.
    ///
    /// Left to Rust, the `_` is settled by the first USE of the closure, and a
    /// use can come too late or settle it wrong: `make(1).name` reads a field
    /// off a call whose type is still `_` (E0282), and `i"{f()}"` with
    /// `f = || row.name` hands `str_concat` a `&_` that Rust settles as the
    /// unsized `str` (E0277). The closure's return is known: the position
    /// [`Self::closure_body`] rendered the body at, else the type the analyzer
    /// recorded for the literal. Written only when it is closed — for a
    /// future-answering closure as the future's output (B743) — and never for
    /// a body that hands back a VIEW (a reference whose lifetime the cast
    /// cannot name).
    fn written_closure_return(
        &mut self,
        closure: &vilan_core::analyzer::Closure,
        answers_a_future: bool,
        span: Span,
    ) -> Result<String, Error> {
        if self.reads_through_a_view(closure.return_) {
            return Ok("_".to_string());
        }
        let recorded = self
            .type_of(closure.id)
            .and_then(|type_id| match self.resolve(type_id) {
                Some(Type::Closure(_, returns, _, _)) => Some(*returns),
                _ => None,
            });
        match self
            .closure_return_position(closure)
            .or(recorded)
            .filter(|returns| self.is_grounded(*returns))
        {
            // B743: a future-answering closure names its future's output too.
            // Left to inference, the output is taken from the first READER, and
            // a reader that borrows (`&{ held() }` in an interpolation) settled
            // it as `str`, not `Rc<str>`.
            Some(returns) if answers_a_future => Ok(format!(
                "vilan_rt::executor::Boxed<{}>",
                self.rust_type(returns, span)?
            )),
            Some(returns) => self.rust_type(returns, span),
            None => Ok("_".to_string()),
        }
    }

    // ----------------------------------------------------------- async ----

    /// `async <body>` — the spawn (J6; `__task` is the contract).
    ///
    /// The JS helper takes the body as a CLOSURE and invokes it inside the
    /// constructor, which is how it is eager; natively the body is an `async`
    /// block and `spawn` polls it once before it answers, which is the same
    /// thing without an `Rc<dyn Fn>` in the middle. The origin is the enclosing
    /// function's name, as it is on the JS side, and the ambient nursery — when
    /// the context pass connected this spawn to one — is the third argument.
    fn async_spawn(
        &mut self,
        spawn_id: Id,
        spawned: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let Some(Expr::Closure(closure_id)) = self.program.entity_map.get(&spawned).cloned() else {
            return Err(unsupported(
                "an `async` spawn of something but a body",
                span,
            ));
        };
        let closure = self
            .program
            .closures
            .get(&closure_id)
            .cloned()
            .ok_or_else(|| unsupported("an `async` spawn whose body did not resolve", span))?;
        if !closure.parameters.is_empty() {
            return Err(unsupported(
                "an `async` spawn whose body takes a parameter",
                span,
            ));
        }
        let mut body = self.expression(closure.return_, depth)?;
        // F120: a body whose value is itself a HANDLE — `async { async { "s"
        // } }`, or a call answering a `Task` — is assimilated: the JS host's
        // promise adoption hands back the payload, and the analyzer types the
        // block by it (`assimilated_task_payload`). Natively each layer is
        // one more `.await` inside the block, as F107 awaits a written-async
        // call's declared handle.
        for _ in 0..self.task_layers(closure.return_) {
            body = Self::awaited(&body);
        }
        let origin = rust_string(self.current_origin.unwrap_or("top level"));
        let prelude = self.async_capture_prelude(closure.return_);
        let Some(&(source_entity, is_option)) = self.program.spawn_nursery_sources.get(&spawn_id)
        else {
            return Ok(format!(
                "{{ {prelude}vilan_rt::executor::spawn(async move {{ {body} }}, {origin}) }}"
            ));
        };
        // A safe holder carries `Option<Nursery>` and a covered one the nursery
        // itself; `spawn_in` takes the `Option`, so a bare source is wrapped
        // here exactly as `__nursery_of` unwraps the other way on the JS side.
        let source = self.expression(source_entity, depth)?;
        let nursery = if is_option {
            format!("({source}).clone()")
        } else {
            format!("Some(({source}).clone())")
        };
        // The handle is taken BEFORE the block, because the block is `async
        // move` and the body usually reads the very same threaded parameter —
        // `sleep` does, through `ambient_signal` — so taking it afterwards is a
        // read of a place the block has moved. A handle is counted; a copy of
        // one is the same nursery.
        let holder = format!("nursery_{}", spawn_id.0);
        Ok(format!(
            "{{ {prelude}let {holder} = {nursery}; vilan_rt::executor::spawn_in(async move {{ {body} }}, {origin}, {holder}) }}"
        ))
    }

    /// `await <operand>` — `.await` (J6).
    ///
    /// A `Task` read out of a BINDING is retained rather than moved: awaiting it
    /// twice is legal vilan (a task is a handle, and awaiting a settled one
    /// answers again), and `.await` on the binding itself would move out of a
    /// place the program may read later.
    /// One `.await`, plus the microtask hop JavaScript's `await` always costs
    /// (F20; `vilan_rt::executor::yield_now` says why).
    ///
    /// Rust continues in the same poll when the awaited future is already ready,
    /// so an `async fun` that suspends nowhere finished inside its own spawn
    /// natively and one turn later on the JS backend. Every `.await` this
    /// emitter writes goes through here, the written `await` and the one the
    /// async inference implies alike — both are `await` on the JS side.
    fn awaited(operand: &str) -> String {
        format!(
            "{{ let awaited = ({operand}).await; vilan_rt::executor::yield_now().await; awaited }}"
        )
    }

    fn await_of(&mut self, awaited: Id, depth: usize) -> Result<String, Error> {
        // `value_of` retains a handle read out of a binding (J6's rule for the
        // executor's handles), which is exactly what awaiting a task twice
        // needs: a task is a handle, and awaiting a settled one answers again.
        let operand = self.value_of(awaited, depth)?;
        // A call to an async callee is awaited by the CALL path already
        // ([`Emitter::call_awaits`] reads the two channels the JS emitter
        // reads), so `await tick()` on an `async fun tick()` was rendered
        // `((tick()).await).await` — and `()` is not a future.
        // `reactive-turns.vl` is the pin: it is the corpus's only program that
        // writes the prefix `await` over a call the inference had already
        // marked, and it did not reach rustc until F20 built `Hash`.
        if let Some(&Expr::Call(call_id)) = self.program.entity_map.get(&awaited)
            && self.call_awaits(awaited, call_id)
        {
            return Ok(operand);
        }
        Ok(Self::awaited(&operand))
    }

    /// The host bindings `vilan-rt`'s executor answers (J6).
    ///
    /// `std::task` and `std::time` reach the event loop through named runtime
    /// helpers (`__sleep`, `__timer`, the three nursery helpers) and
    /// `[extern(method, ..)]` methods on the handles those return, plus
    /// `Promise.all`/`Promise.race` on `Task<T>`. Each one below has a body in
    /// `vilan_rt::executor` written against the JS helper of the same name, so
    /// the mapping is a rename rather than a reimplementation. `Ok(None)` means
    /// "not one of ours", and the caller refuses by name — which is what every
    /// other host binding still gets.
    ///
    /// The four method symbols (`signal_of`, `cancel`, `is_cancelled`, `wait`)
    /// are unique in std: the only other `[extern(method)]` bindings are
    /// `encode`/`decode` on the text codecs and `exec`/`prepare` on the sqlite
    /// handle, so a name here cannot capture a stranger's method.
    ///
    /// Still NOT here, deliberately: `__with_finally_async`, which only
    /// `Debounce` reaches and which no program in the census does.
    fn runtime_host_binding(
        &mut self,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let Some(binding) = binding else {
            return Ok(None);
        };
        let rendered = match binding {
            ExternBinding::Function {
                module: None,
                symbol: "__sleep",
            } => format!(
                "vilan_rt::executor::sleep({}, {})",
                self.value_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "__timer",
            } => format!(
                "vilan_rt::executor::timer({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            // A173 S1: `std::process::read_line`'s host read, awaited like
            // `__sleep` and carrying the ambient signal the same way.
            ExternBinding::Function {
                module: None,
                symbol: "__stdin_line",
            } => {
                // F160: stdin's reader wakes the loop's readiness wait.
                self.reaches_poll = true;
                format!(
                    "vilan_rt::process::stdin_line({})",
                    self.value_argument(argument_ids, 0, depth)?
                )
            }
            // A173 S2: the byte read behind `process::Keys`, on the same
            // shared pump and carrying the signal the same way.
            ExternBinding::Function {
                module: None,
                symbol: "__stdin_bytes",
            } => {
                self.reaches_poll = true;
                format!(
                    "vilan_rt::process::stdin_bytes({}, {})",
                    self.value_argument(argument_ids, 0, depth)?,
                    self.value_argument(argument_ids, 1, depth)?
                )
            }
            ExternBinding::Function {
                module: None,
                symbol: "__nursery_new",
            } => format!(
                "vilan_rt::executor::nursery_new({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "__nursery_new_detached",
            } => "vilan_rt::executor::nursery_new_detached()".to_string(),
            // M92: whether a pipe run's nursery ever took a task.
            ExternBinding::Function {
                module: None,
                symbol: "__nursery_has_spawned",
            } => format!(
                "vilan_rt::executor::nursery_has_spawned(&({}))",
                self.place_argument(argument_ids, 0, depth)?
            ),
            // The join takes the body as a FUTURE where the JS helper takes a
            // closure it invokes: `await body()` there is `body.await` here, and
            // a `Pin<Box<dyn Future>>` is what lets the join hold it across the
            // drain without the emitted source ever naming `Pin`.
            // M165: `std::rpc`'s `guarded_async` — the body as a future, as the
            // join takes it; `Catch` at every poll is the native `try`/`catch`.
            ExternBinding::Function {
                module: None,
                symbol: "__guarded_async",
            } => format!(
                "vilan_rt::executor::guarded_async({})",
                self.pinned_body_argument(argument_ids, 0, depth, span)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "__nursery_run",
            } => format!(
                "vilan_rt::executor::nursery_run({}, {})",
                self.value_argument(argument_ids, 0, depth)?,
                self.pinned_body_argument(argument_ids, 1, depth, span)?
            ),
            // F20: `std::reactive`'s three glue bindings. They stand with the
            // executor's because the runtime already had bodies for two of them
            // (`guarded`, `with_finally`, written for S1a's `resource`) and the
            // third is one call into the microtask queue J6 built — and because
            // the reactive scheduler reaches all three on the way to any `set`,
            // which is what kept `board.vl` refused behind `Hash`.
            //
            // Each takes a `|| void` — an `Rc<dyn Fn() -> ()>` once emitted,
            // which is not itself `Fn()` (`Rc` implements no `Fn` trait), so the
            // handle is bound and CALLED inside a closure the runtime can take.
            ExternBinding::Function {
                module: None,
                symbol: "__guarded",
            } => format!(
                "{{ let body = {}; vilan_rt::guarded(move || body()).err() }}",
                self.value_argument(argument_ids, 0, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "__with_finally",
            } => format!(
                "{{ let body = {}; let after = {}; \
                 vilan_rt::with_finally(move || body(), move || after()) }}",
                self.value_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "queueMicrotask",
            } => format!(
                "{{ let callback = {}; \
                 vilan_rt::executor::queue_microtask(move || callback()) }}",
                self.value_argument(argument_ids, 0, depth)?
            ),
            // E257 S8: the reactive trace's seams (`std::reactive::trace`). A
            // line is stderr's, as `dbg`'s is; a native program has no host
            // task to tag a queued wake with (`console.createTask` is the JS
            // backend's), so the token names nothing and the wake runs as a
            // plain call — the lines stay byte-identical with node's.
            ExternBinding::Function {
                module: None,
                symbol: "__trace_line",
            } => format!(
                "{{ let line = {}; eprintln!(\"{{}}\", line) }}",
                self.value_argument(argument_ids, 0, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "__trace_task",
            } => format!(
                "{{ let _ = ({}, {}); }}",
                self.value_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "__trace_run",
            } => format!(
                "{{ let _ = {}; let body = {}; body() }}",
                self.value_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "Promise.all",
            } => format!(
                "vilan_rt::executor::settle_all({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            ExternBinding::Function {
                module: None,
                symbol: "Promise.race",
            } => format!(
                "vilan_rt::executor::race({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            // The methods on the handles. `[extern(method)]` defaults the host
            // name to the function's own, so the vilan name is consulted where
            // the attribute wrote none. A receiver is a PLACE, never a copy:
            // every one of these handles is counted, and a copy of a handle is
            // the same handle anyway.
            ExternBinding::Method { symbol } => match symbol.unwrap_or(name) {
                // `Nursery::signal_of` — `ambient_signal()` reaches this one for
                // every `sleep` inside a nursery's extent.
                "signal_of" => format!(
                    "({}).signal()",
                    self.place_argument(argument_ids, 0, depth)?
                ),
                "cancel" => format!(
                    "({}).cancel()",
                    self.place_argument(argument_ids, 0, depth)?
                ),
                "is_cancelled" => format!(
                    "({}).is_cancelled()",
                    self.place_argument(argument_ids, 0, depth)?
                ),
                // `TimerHandle::wait(self, signal)`.
                "wait" => format!(
                    "({}).wait({})",
                    self.place_argument(argument_ids, 0, depth)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(rendered))
    }

    /// The host bindings `vilan-rt`'s HTTP server answers (F18 slice 1).
    ///
    /// `std::http`'s raw `node:http` layer is nineteen bindings over five
    /// `external struct`s, and `vilan_rt::http` was written against those
    /// declarations, so — as with the executor — the mapping is a rename rather
    /// than a reimplementation.
    ///
    /// **The dispatch is keyed on the RECEIVER's host type, not on the symbol.**
    /// The executor's four method symbols were unique in std and could be
    /// matched by name alone; this surface is not remotely unique — `write`,
    /// `end`, `on`, `close`, `destroy`, `url`, `method`, `listen` and `port` are
    /// all names an unrelated `[extern(method)]` somewhere could carry, and two
    /// of these bindings (`write_text`/`write_bytes`, `end`/`end_bytes`) SHARE a
    /// host symbol and differ only in their vilan name. So the key is the pair
    /// (the host type the `self` parameter is declared at, the vilan name), both
    /// of which are static facts about the declaration.
    ///
    /// `Ok(None)` means "not one of ours" and the caller refuses by name, which
    /// is what the two bindings answering a `JsonValue` still get: the request's
    /// `headers` and the socket's `remoteAddress` need `std::json`'s host type,
    /// which is Order 40's.
    fn http_host_binding(
        &mut self,
        target: Id,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let Some(binding) = binding else {
            return Ok(None);
        };
        let Some(external) = self.program.external_functions.get(&target) else {
            return Ok(None);
        };
        let name = external.name;
        // The module-level entry points first: they have no receiver.
        match binding {
            ExternBinding::Function {
                module: Some("node:http"),
                symbol: "createServer",
            } => {
                // The handler answers a FUTURE: `std::http` declares this
                // parameter `|NodeRequest, NodeResponse| void`, synchronously,
                // and hands it a closure whose body awaits — it reads the
                // request body and then the application's `async` handler. On
                // the JS backend that is free (node ignores the promise its
                // callback returns); natively the closure has to answer one, so
                // the expectation is set HERE, at the one binding that takes
                // one, rather than read off a declared type that does not say
                // so. Cleared before the `?`, exactly as a call argument and a
                // struct field set it.
                self.expects_async_value = true;
                let handler = self.value_argument(argument_ids, 0, depth);
                self.expects_async_value = false;
                // F45: a program that serves stops gracefully on a termination
                // signal, which is `vilan-rt-signal`'s wire to the runtime.
                self.reaches_signal = true;
                self.reaches_poll = true;
                return Ok(Some(format!("vilan_rt::http::create_server({})", handler?)));
            }
            // M164: `std::http`'s lazy body. The read CONSUMES the two handles,
            // and the request is read again afterwards (`Request::bytes` may be
            // called twice, and `std::http`'s `answer` asks
            // `__http_body_left_unread` of the same handle). A handle is
            // RETAINED per use, exactly as J6 retains a `Task` read out of a
            // binding: `clone_sites` marks nothing, because on the JS backend a
            // handle is a class instance that `__clone` passes through.
            ExternBinding::Function {
                module: None,
                symbol: "__http_read_body",
            } => {
                let request = self.place_argument(argument_ids, 0, depth)?;
                let response = self.place_argument(argument_ids, 1, depth)?;
                let limit = self.value_argument(argument_ids, 2, depth)?;
                return Ok(Some(format!(
                    "vilan_rt::http::read_body(({request}).clone(), ({response}).clone(), {limit})"
                )));
            }
            // M176: the body as a stream — a future per piece, retained handles
            // as `__http_read_body`'s.
            ExternBinding::Function {
                module: None,
                symbol: "__http_body_next",
            } => {
                let request = self.place_argument(argument_ids, 0, depth)?;
                let response = self.place_argument(argument_ids, 1, depth)?;
                let limit = self.value_argument(argument_ids, 2, depth)?;
                let size = self.value_argument(argument_ids, 3, depth)?;
                return Ok(Some(format!(
                    "vilan_rt::http::body_next(({request}).clone(), ({response}).clone(), {limit}, \
                     {size})"
                )));
            }
            // M176: the one-way-of-reading claim, and the refusal `std::http`
            // answers a fault with (M177's malformed form too).
            ExternBinding::Function {
                module: None,
                symbol: "__http_claim_body",
            } => {
                let request = self.place_argument(argument_ids, 0, depth)?;
                let how = self.place_argument(argument_ids, 1, depth)?;
                return Ok(Some(format!(
                    "vilan_rt::http::claim_body(&({request}), &{how})"
                )));
            }
            ExternBinding::Function {
                module: None,
                symbol: "__http_refuse",
            } => {
                let request = self.place_argument(argument_ids, 0, depth)?;
                let response = self.place_argument(argument_ids, 1, depth)?;
                let status = self.value_argument(argument_ids, 2, depth)?;
                let message = self.place_argument(argument_ids, 3, depth)?;
                return Ok(Some(format!(
                    "vilan_rt::http::refuse(&({request}), &({response}), {status}, &{message})"
                )));
            }
            // M177: the multipart delimiter search.
            ExternBinding::Function {
                module: None,
                symbol: "__http_find",
            } => {
                let haystack = self.place_argument(argument_ids, 0, depth)?;
                let needle = self.place_argument(argument_ids, 1, depth)?;
                let from = self.value_argument(argument_ids, 2, depth)?;
                return Ok(Some(format!(
                    "vilan_rt::http::find_bytes(&({haystack}), &({needle}), {from})"
                )));
            }
            ExternBinding::Function {
                module: None,
                symbol: "__http_body_left_unread",
            } => {
                let request = self.place_argument(argument_ids, 0, depth)?;
                let limit = self.value_argument(argument_ids, 1, depth)?;
                return Ok(Some(format!("({request}).body_left_unread({limit})")));
            }
            // M164 + M179: one request's answer. The callback is already a
            // spawned task, where a cancellation settles quietly; the runtime's
            // `respond` answers a PANIC `500` (or cuts a started response off)
            // and raises it on, so the task reports it once, as node's helper
            // does (the call site awaits it).
            ExternBinding::Function {
                module: None,
                symbol: "__http_respond",
            } => {
                let response = self.place_argument(argument_ids, 0, depth)?;
                let body = self.pinned_body_argument(argument_ids, 1, depth, span)?;
                return Ok(Some(format!(
                    "vilan_rt::http::respond(({response}).clone(), {body})"
                )));
            }
            // `new TextDecoder()` / `new TextEncoder()` — both stateless for
            // the one encoding vilan has.
            // `new Uint8Array(size)` — `std::bytes`'s `alloc` (F33). Keyed on
            // the vilan NAME as well as the symbol, because `bytes_of_buffer`
            // is `new Uint8Array(buffer)` over an `ArrayBuffer`, which has no
            // native twin and stays refused by name.
            ExternBinding::New {
                module: None,
                symbol: "Uint8Array",
            } if name == "alloc" => {
                return Ok(Some(format!(
                    "vilan_rt::bytes::Bytes::alloc({})",
                    self.value_argument(argument_ids, 0, depth)?
                )));
            }
            // F156: `std::time`'s `host_date` — the `Date` `Instant::to_iso`
            // renders through.
            ExternBinding::New {
                module: None,
                symbol: "Date",
            } if name == "host_date" => {
                return Ok(Some(format!(
                    "vilan_rt::time::HostDate::new({})",
                    self.value_argument(argument_ids, 0, depth)?
                )));
            }
            ExternBinding::New {
                module: None,
                symbol: "DataView",
            } => {
                return Ok(Some(format!(
                    "vilan_rt::bytes::DataView::new({})",
                    self.value_argument(argument_ids, 0, depth)?
                )));
            }
            ExternBinding::New {
                module: None,
                symbol: "TextDecoder",
            } => return Ok(Some("vilan_rt::bytes::TextDecoder".to_string())),
            ExternBinding::New {
                module: None,
                symbol: "TextEncoder",
            } => return Ok(Some("vilan_rt::bytes::TextEncoder".to_string())),
            _ => {}
        }
        let Some(receiver) = self.host_receiver_type(target) else {
            return Ok(None);
        };
        let rendered = match (receiver, name) {
            // --- NodeServer ---
            ("NodeServer", "listen") => format!(
                "({}).listen({}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            // M168: `listen(port, host, cb)` — `ServerBuilder::host`'s bind.
            ("NodeServer", "listen_on") => format!(
                "({}).listen_on({}, &{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.place_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?
            ),
            ("NodeServer", "address") => {
                format!(
                    "({}).address()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            ("NodeServer", "on_upgrade") => format!(
                "({}).on_upgrade(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            ("NodeServer", "close") => format!(
                "({}).close({})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            // F152: node's three connection deadlines and its sweep interval,
            // which `std::http` sets before `listen` (the runtime ignores the
            // last: it checks every deadline on every turn).
            (
                "NodeServer",
                setter @ ("set_headers_timeout"
                | "set_request_timeout"
                | "set_keep_alive_timeout"
                | "set_connections_checking_interval"),
            ) => format!(
                "({}).{setter}({})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            // --- NodeAddress ---
            ("NodeAddress", "port") => {
                format!("({}).port()", self.place_argument(argument_ids, 0, depth)?)
            }
            // --- NodeRequest ---
            ("NodeRequest", "url") => {
                format!("({}).url()", self.place_argument(argument_ids, 0, depth)?)
            }
            ("NodeRequest", "method") => {
                format!(
                    "({}).method()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            // F18 slice 2: the two bindings that ANSWER a `JsonValue`, which is
            // why they waited for `vilan_rt::json`. `Request::header` reads
            // named entries out of the first with `std::json`'s accessors, and
            // `Socket::remote_address` flattens the second's `undefined`.
            ("NodeRequest", "headers") => {
                format!(
                    "({}).headers()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            // F163: the connection a request arrived on, which
            // `Request::peer_address` reads `remote_address_raw` off.
            ("NodeRequest", "socket") => {
                format!(
                    "({}).socket()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            ("NodeSocket", "remote_address_raw") => format!(
                "({}).remote_address_raw()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            // --- NodeResponse ---
            ("NodeResponse", "set_status_code") => format!(
                "({}).set_status_code({})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ("NodeResponse", "set_header_raw") => format!(
                "({}).set_header(&{}, &{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.place_argument(argument_ids, 2, depth)?
            ),
            ("NodeResponse", "end") => format!(
                "({}).end(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeResponse", "end_bytes") => format!(
                "({}).end_bytes(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeResponse", "write") => format!(
                "({}).write(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeResponse", "on_event") => format!(
                "({}).on_event(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            // --- NodeSocket ---
            ("NodeSocket", "write_text") => format!(
                "({}).write_text(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeSocket", "write_bytes") => format!(
                "({}).write_bytes(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeSocket", "on_bytes") => format!(
                "({}).on_bytes(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            ("NodeSocket", "on_signal") => format!(
                "({}).on_signal(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            ("NodeSocket", "set_timeout") => format!(
                "({}).set_timeout({})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ("NodeSocket", "destroy") => {
                format!(
                    "({}).destroy()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            // F18 slice 2: `std::bytes`'s READ accessors, and since F33 (RULED
            // (a)) the two that MUTATE in place. A `Uint8Array` is a mutable
            // reference type on the other backend and `vilan_rt::bytes::Bytes`
            // is the same thing natively — one shared buffer behind every
            // holder — so a write through one binding is seen through every
            // alias, and `fill` answers the SAME buffer (the host's `this`).
            // `fill` and `fill_u32` widen their value to `i64` so the runtime
            // takes the host's `ToUint8` (the low eight bits) from one width.
            ("Bytes", "fill" | "fill_u32") => format!(
                "({}).fill(({}) as i64, {}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?
            ),
            ("Bytes", "copy_into") => format!(
                "({}).copy_into(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            ("Bytes", "len") => {
                format!("({}).len()", self.place_argument(argument_ids, 0, depth)?)
            }
            ("Bytes", "get") => format!(
                "({}).at({})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ("Bytes", "get_u32") => format!(
                "(({}).at({}) as u32)",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            // F156: the buffer behind a native `Bytes` is that `Bytes`.
            ("Bytes", "buffer") => {
                format!("({}).clone()", self.place_argument(argument_ids, 0, depth)?)
            }
            ("DataView", "read_f64") => format!(
                "({}).read_f64({}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            ("DataView", "write_f64") => format!(
                "({}).write_f64({}, {}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?
            ),
            ("Bytes", "slice") => format!(
                "({}).slice({}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            ("TextDecoder", "decode") => format!(
                "({}).decode(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("TextEncoder", "encode") => format!(
                "({}).encode(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            // --- RawStat (`std::fs`'s `fs.Stats`) ---
            ("RawStat", "size") => {
                format!("({}).size()", self.place_argument(argument_ids, 0, depth)?)
            }
            ("RawStat", "mtime_ms") => format!(
                "({}).mtime_ms()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            ("RawStat", "is_directory") => format!(
                "({}).is_directory()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            // --- FsOptions / RawEntry (`std::fs`'s options object and
            // `Dirent`, F156) ---
            ("FsOptions", "set_recursive" | "set_force" | "set_with_file_types") => format!(
                "({}).{name}({})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            ("RawEntry", "name" | "is_directory" | "is_file" | "is_symlink") => {
                format!(
                    "({}).{name}()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            // --- HostDate (`std::time`'s `Date`, F156) ---
            ("HostDate", "to_iso_string") => format!(
                "({}).to_iso_string()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            // --- NodeHash (node:crypto, `std::rpc::server`'s handshake) ---
            ("NodeHash", "update") => format!(
                "({}).update(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeHash", "digest") => format!(
                "({}).digest(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("NodeSocket", "destroyed") => format!(
                "({}).destroyed()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            _ => return Ok(None),
        };
        Ok(Some(rendered))
    }

    /// The good/bad split one `?` step makes: a `match` on the step's own
    /// container that binds the payload as `binder` and runs `good`, and
    /// rebuilds the bad half — `None`, or `Err` around the same error — which
    /// is the JS emitter's "the result is the bad container as-is" in a
    /// language where the two halves are two types (the `!` assertion's
    /// reason, [`Emitter::try_assert`]).
    fn lift_split(
        &mut self,
        step: Id,
        binder: Id,
        good: String,
        fallback_enum: Option<Id>,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        // The step's own type, else the container the analyzer recorded for
        // the lift (a step read out of a cell carries no type of its own).
        let enum_id = match self.type_of(step).and_then(|type_id| self.resolve(type_id)) {
            Some(Type::Enum(enum_id, _)) => Some(*enum_id),
            _ => fallback_enum,
        };
        let is_result = match enum_id
            .and_then(|enum_id| self.program.enums.get(&enum_id))
            .map(|declaration| declaration.name)
        {
            Some("Option") => false,
            Some("Result") => true,
            Some(_) => return Err(unsupported("a `?` lift over a user `Lift` container", span)),
            None => {
                return Err(unsupported(
                    "a `?` lift over a subject of unknown type",
                    span,
                ));
            }
        };
        let subject = self.expression(step, depth)?;
        // A pattern over a PLACE binds by reference under Rust's default
        // binding modes; the payload is a copy by rule 1, as an `if let`'s is.
        let subject = self.copy_a_pattern_subject(step, subject);
        let name = self.binding_name(binder);
        Ok(if is_result {
            format!("match {subject} {{ Ok({name}) => {good}, Err(error) => Err(error) }}")
        } else {
            format!("match {subject} {{ Some({name}) => {good}, None => None }}")
        })
    }

    /// The good half's value: the continuation as-is where the lift FLATTENS
    /// (its value is already the container), else wrapped back into the
    /// container's good variant.
    /// The container a lift's dispatch names, where it names one.
    fn lift_enum(&self, id: Id) -> Option<Id> {
        match self.program.lift_dispatch.get(&id) {
            Some(vilan_core::analyzer::LiftDispatch::Std { enum_id, .. }) => Some(*enum_id),
            _ => None,
        }
    }

    fn lift_wrap(&self, id: Id, value: String) -> String {
        match self.program.lift_dispatch.get(&id) {
            Some(vilan_core::analyzer::LiftDispatch::Std {
                flatten: false,
                enum_id,
            }) => {
                let good = match self
                    .program
                    .enums
                    .get(enum_id)
                    .map(|declaration| declaration.name)
                {
                    Some("Result") => "Ok",
                    _ => "Some",
                };
                format!("{good}({value})")
            }
            _ => value,
        }
    }

    /// `subject?.continuation` over `Option`/`Result` (F34 — `flatten`'s
    /// `inner_subscription.read()?.dispose()`).
    fn std_lift(
        &mut self,
        id: Id,
        subject: Id,
        binder: Id,
        continuation: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(vilan_core::analyzer::LiftDispatch::Trait { .. }) =
            self.program.lift_dispatch.get(&id)
        {
            return self.user_lift(&[(subject, binder, true)], &[id], continuation, depth, span);
        }
        if !matches!(
            self.program.lift_dispatch.get(&id),
            Some(vilan_core::analyzer::LiftDispatch::Std { .. }) | None
        ) {
            return Err(unsupported("a `?` lift over a user `Lift` container", span));
        }
        // The binder is bound by the split's `match` arm, exactly as an `if
        // let`'s capture is, so a read of it inside the continuation names it.
        self.is_captures.insert(binder);
        let value = self.expecting_nothing(|emitter| emitter.expression(continuation, depth));
        self.is_captures.remove(&binder);
        let good = self.lift_wrap(id, value?);
        let fallback = self.lift_enum(id);
        self.lift_split(subject, binder, good, fallback, depth, span)
    }

    /// F96: a `?` lift over a USER `Lift` container — one step
    /// (`boxed? * 2`) or a region of them (`left? + right?`) — through the
    /// container's own `map`/`and_then` (try-and-lift.md §4's trait path):
    /// each split is a call to the member the analyzer chose, its receiver
    /// the step and its continuation a closure binding the step's element,
    /// the rest of the region nested inside, so a later receiver runs only
    /// when the container's member calls on. An EVAL step is a `let`.
    /// `dispatch_keys[i]` is where step `i`'s dispatch is recorded: the lift
    /// itself for one step, each split's binder in a region.
    fn user_lift(
        &mut self,
        steps: &[(Id, Id, bool)],
        dispatch_keys: &[Id],
        body: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        for (_, binder, _) in steps {
            self.is_captures.insert(*binder);
        }
        let rendered = self.user_lift_steps(steps, dispatch_keys, body, depth, span);
        for (_, binder, _) in steps {
            self.is_captures.remove(binder);
        }
        rendered
    }

    /// One step of [`Self::user_lift`], the rest inside it.
    fn user_lift_steps(
        &mut self,
        steps: &[(Id, Id, bool)],
        dispatch_keys: &[Id],
        body: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let Some((&(step, binder, is_split), rest)) = steps.split_first() else {
            return self.consumed_value_of(body, depth);
        };
        let rest_keys = dispatch_keys.get(1..).unwrap_or(&[]);
        if !is_split {
            let value = self.value_of(step, depth)?;
            let inner = self.user_lift_steps(rest, rest_keys, body, depth, span)?;
            return Ok(format!(
                "{{ let {} = {value}; {inner} }}",
                self.binding_name(binder)
            ));
        }
        let Some(vilan_core::analyzer::LiftDispatch::Trait {
            member_id,
            impl_subject,
            subject_type_id,
            own_generic_value,
        }) = dispatch_keys
            .first()
            .and_then(|key| self.program.lift_dispatch.get(key))
            .cloned()
        else {
            return Err(unsupported(
                "a `?` lift step with no recorded dispatch",
                span,
            ));
        };
        // The impl's parameters off the subject's type; the member's own
        // `U` off the analyzer's record.
        let subject_type = self.deeply_resolved(subject_type_id);
        let mut entries = Vec::new();
        self.bind_generics_against(impl_subject, subject_type, &mut entries);
        let member = self
            .program
            .functions
            .get(&member_id)
            .cloned()
            .ok_or_else(|| unsupported("a `Lift` member that did not resolve", span))?;
        if let Some(&own) = member.generic_parameter_constraint_ids.first() {
            let own_value = self.deeply_resolved(own_generic_value);
            entries.push((own, own_value));
        }
        let substitution: HashMap<TypeId, TypeId> = entries.into_iter().collect();
        let name = self.ensure_function(member_id, &substitution)?.name;
        // The continuation's closure type is the member's second parameter
        // under that binding: `|T| U` for `map`, `|T| Boxy<U>` for `and_then`.
        let continuation_type = member
            .parameters
            .get(1)
            .and_then(|parameter| self.program.parameters.get(parameter))
            .map(|parameter| parameter.type_id)
            .ok_or_else(|| unsupported("a `Lift` member with no continuation", span))?;
        let resolved_entries = self.resolved_entries(&substitution);
        let continuation_type = self.substituted(continuation_type, &resolved_entries);
        let continuation_type = self.deeply_resolved(continuation_type);
        let Some(Type::Closure(parameters, returns, _, _)) =
            self.resolve(continuation_type).cloned()
        else {
            return Err(unsupported(
                "a `Lift` member whose continuation is no closure",
                span,
            ));
        };
        let element = parameters
            .first()
            .copied()
            .ok_or_else(|| unsupported("a `Lift` continuation with no parameter", span))?;
        let element = self.rust_type(element, span)?;
        let answer = self.rust_type(returns, span)?;
        let receiver = self.receiver_argument(member_id, step, depth)?;
        // What the closure captures: everything its region reads that it does
        // not declare — the outer splits' binders among them, which are no
        // `let`s and so are named here rather than by the closure filter.
        let mut declared: HashSet<Id> = HashSet::from_iter([binder]);
        let mut referenced = HashSet::new();
        let mut visited = HashSet::new();
        let mut roots: Vec<Id> = rest.iter().map(|(step, _, _)| *step).collect();
        roots.push(body);
        for (_, inner_binder, _) in rest {
            declared.insert(*inner_binder);
        }
        for root in roots {
            self.scan_closure(root, &mut declared, &mut referenced, &mut visited);
        }
        let captured: HashSet<Id> = referenced
            .into_iter()
            .filter(|binding| !declared.contains(binding))
            .collect();
        let mut handles = self.closure_capture_handles(&captured);
        let mut outer_binders: Vec<Id> = captured
            .iter()
            .copied()
            .filter(|binding| self.is_captures.contains(binding) && !handles.contains(binding))
            .collect();
        outer_binders.sort_by_key(|binding| binding.0);
        handles.extend(outer_binders);
        self.closure_captures.push(captured);
        let inner = self.user_lift_steps(rest, rest_keys, body, depth, span);
        self.closure_captures.pop();
        let inner = inner?;
        let prelude = self.capture_prelude(&handles);
        let binder_name = self.binding_name(binder);
        Ok(format!(
            "{name}({receiver}, {{ {prelude}std::rc::Rc::new(move |{binder_name}: {element}| -> \
             {answer} {{ {inner} }}) as std::rc::Rc<dyn Fn({element}) -> {answer}> }})"
        ))
    }

    /// An expression-lifting region over `Option`/`Result`: its steps as
    /// nested splits (an EVAL step a plain `let`), the body in the innermost
    /// good arm, wrapped once.
    fn std_lift_region(
        &mut self,
        id: Id,
        steps: &[(Id, Id, bool)],
        body: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(vilan_core::analyzer::LiftDispatch::TraitRegion) =
            self.program.lift_dispatch.get(&id)
        {
            // Each split's own dispatch is recorded under its BINDER.
            let keys: Vec<Id> = steps.iter().map(|(_, binder, _)| *binder).collect();
            return self.user_lift(steps, &keys, body, depth, span);
        }
        if !matches!(
            self.program.lift_dispatch.get(&id),
            Some(vilan_core::analyzer::LiftDispatch::Std { .. }) | None
        ) {
            return Err(unsupported("a `?` lift over a user `Lift` container", span));
        }
        for (_, binder, _) in steps {
            self.is_captures.insert(*binder);
        }
        let value = self.expecting_nothing(|emitter| emitter.expression(body, depth));
        let mut rendered = match value {
            Ok(value) => self.lift_wrap(id, value),
            Err(error) => {
                for (_, binder, _) in steps {
                    self.is_captures.remove(binder);
                }
                return Err(error);
            }
        };
        let fallback = self.lift_enum(id);
        let rendered_steps = self.render_region_steps(steps, &mut rendered, fallback, depth, span);
        for (_, binder, _) in steps {
            self.is_captures.remove(binder);
        }
        rendered_steps?;
        Ok(rendered)
    }

    /// The region's steps around its already-rendered body, innermost last.
    fn render_region_steps(
        &mut self,
        steps: &[(Id, Id, bool)],
        rendered: &mut String,
        fallback: Option<Id>,
        depth: usize,
        span: Span,
    ) -> Result<(), Error> {
        for (step, binder, is_split) in steps.iter().rev() {
            let inner = std::mem::take(rendered);
            *rendered = if *is_split {
                self.lift_split(*step, *binder, inner, fallback, depth, span)?
            } else {
                let name = self.binding_name(*binder);
                let value = self.value_of(*step, depth)?;
                format!("{{ let {name} = {value}; {inner} }}")
            };
        }
        Ok(())
    }

    /// `expr!` — try-and-lift's assertion (`proposal/try-and-lift.md` §4), which
    /// `std::json`'s derived decoders are written in and which therefore stood
    /// between the JSON surface and a program that decodes anything.
    ///
    /// The JS emitter hoists the receiver, tests its tag and RETURNS THE
    /// RECEIVER ITSELF for the bad half — byte-identical at any success type,
    /// because a vilan enum there is `[tag, ..payload]` and `None` is `None`
    /// whatever the `Option` was over. Natively the two halves are two types, so
    /// the bad half is REBUILT (`return None`, `return Err(error)`) rather than
    /// passed through. The `match` evaluates its subject once, which is what the
    /// JS temp is for.
    ///
    /// Only the `Option`/`Result` dispatch is emitted. A user `Try` impl
    /// (`TryDispatch::Trait`) is refused by name: its `verdict`/`from_bad` pair
    /// is two more dispatches and no program on the native path writes one.
    fn try_assert(
        &mut self,
        id: Id,
        receiver: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if let Some(TryDispatch::Trait {
            verdict_id,
            from_bad_id,
            impl_subject,
            receiver_type_id,
        }) = self.program.try_dispatch.get(&id).cloned()
        {
            return self.user_try_assert(
                id,
                receiver,
                (verdict_id, from_bad_id),
                (impl_subject, receiver_type_id),
                depth,
                span,
            );
        }
        let Some(Type::Enum(enum_id, _)) = self
            .type_of(receiver)
            .map(|type_id| self.concrete(type_id))
            .and_then(|type_id| self.resolve(type_id))
            .cloned()
        else {
            return Err(unsupported(
                "a `!` assertion on an unresolved receiver",
                span,
            ));
        };
        let name = self
            .program
            .enums
            .get(&enum_id)
            .map(|declaration| declaration.name);
        // The binder carries the expression's own id, so a `!` inside the
        // receiver of another `!` cannot shadow the outer one's payload.
        let good = format!("try_good_{}", id.0);
        let bad = format!("try_bad_{}", id.0);
        let subject = self.consumed_value_of(receiver, depth)?;
        match name {
            Some("Option") => Ok(format!(
                "match {subject} {{ Some({good}) => {good}, None => return None }}"
            )),
            Some("Result") => Ok(format!(
                "match {subject} {{ Ok({good}) => {good}, Err({bad}) => return Err({bad}) }}"
            )),
            _ => Err(unsupported(
                "a `!` assertion on something that is neither an `Option` nor a `Result`",
                span,
            )),
        }
    }

    /// F96: `receiver!` through a USER `Try` impl — `verdict(receiver)`, the
    /// good half the value and the bad half returned through `from_bad`
    /// (try-and-lift.md §4), as the JS backend branches on the `Verdict`'s
    /// tag. The impl's own parameters are bound off the receiver's type.
    fn user_try_assert(
        &mut self,
        id: Id,
        receiver: Id,
        (verdict_id, from_bad_id): (Id, Id),
        (impl_subject, receiver_type): (TypeId, TypeId),
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let receiver_type = self.deeply_resolved(receiver_type);
        let mut entries = Vec::new();
        self.bind_generics_against(impl_subject, receiver_type, &mut entries);
        let substitution: HashMap<TypeId, TypeId> = entries.into_iter().collect();
        let verdict = self.ensure_function(verdict_id, &substitution)?.name;
        let from_bad = self.ensure_function(from_bad_id, &substitution)?.name;
        let verdict_type = self
            .program
            .functions
            .get(&verdict_id)
            .cloned()
            .and_then(|function| self.return_type_of(&function))
            .ok_or_else(|| unsupported("a `Try` impl whose `verdict` answers nothing", span))?;
        let verdict_type = self.substituted(verdict_type, &self.resolved_entries(&substitution));
        let verdict_type = self.deeply_resolved(verdict_type);
        let Some(Type::Enum(verdict_enum, arguments)) = self.resolve(verdict_type).cloned() else {
            return Err(unsupported(
                "a `Try` impl whose `verdict` answers no `Verdict`",
                span,
            ));
        };
        let good_path = self.variant_path(verdict_enum, 0, &arguments, span)?;
        let bad_path = self.variant_path(verdict_enum, 1, &arguments, span)?;
        let subject = self.receiver_argument(verdict_id, receiver, depth)?;
        let good = format!("try_good_{}", id.0);
        let bad = format!("try_bad_{}", id.0);
        Ok(format!(
            "match {verdict}({subject}) {{ {good_path}({good}) => {good}, \
             {bad_path}({bad}) => return {from_bad}({bad}) }}"
        ))
    }

    /// The receiver of a member called by an emitter-written call (F96's
    /// `verdict`, `map`, `and_then`), at the member's own convention for its
    /// first parameter: a value, or a borrow of the place.
    fn receiver_argument(
        &mut self,
        member: Id,
        receiver: Id,
        depth: usize,
    ) -> Result<String, Error> {
        let convention = self
            .program
            .functions
            .get(&member)
            .and_then(|function| function.parameters.first().copied())
            .and_then(|parameter| self.program.parameters.get(&parameter).cloned())
            .map(|parameter| self.receiving_form(&parameter));
        match convention {
            Some(Receiving::Ref) => Ok(format!("&{}", self.expression(receiver, depth)?)),
            Some(Receiving::RefMut) => Ok(format!("&mut {}", self.mutable_place(receiver, depth)?)),
            _ => self.consumed_value_of(receiver, depth),
        }
    }

    /// `std::db`'s host seams (F18 slice 2; Order 39's R1; M195's BLOB reader; M175's NULL).
    ///
    /// Keyed on the pair (host symbol, vilan name) for
    /// [`Emitter::json_host_binding`]'s reason, and here the second half does
    /// real work twice over: the four typed column readers SHARE the host helper
    /// `__db_column` and differ only in the vilan type they read the column
    /// AT, and `exec`/`prepare` are bare `[extern(method)]`s whose host name
    /// defaults to their own.
    ///
    /// Every arm names `vilan_rt_sqlite`, whose module header says what each
    /// one is a twin of and where the two genuinely differ (a statement is
    /// prepared at its first USE, through the connection's own cache).
    fn db_host_binding(
        &mut self,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let receiver = |emitter: &mut Self| emitter.place_argument(argument_ids, 0, depth);
        let rendered = match binding {
            // `new DatabaseSync(path)`.
            Some(ExternBinding::New {
                module: Some("node:sqlite"),
                symbol: "DatabaseSync",
            }) => format!(
                "vilan_rt_sqlite::Database::open({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            Some(ExternBinding::Method { symbol }) => match symbol.unwrap_or(name) {
                "exec" => format!(
                    "({}).exec({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                "prepare" => format!(
                    "({}).prepare({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                _ => return Ok(None),
            },
            Some(ExternBinding::Function {
                module: None,
                symbol,
            }) => match (*symbol, name) {
                // M175: `Option`'s `SqlValue` impl answers SQL's NULL for `None`.
                ("__db_null", _) => "vilan_rt::Any::Null".to_string(),
                ("__db_close", _) => format!("({}).close()", receiver(self)?),
                ("__db_run", _) => format!(
                    "({}).run({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_all", _) => format!(
                    "({}).all({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_get", _) => format!(
                    "({}).first({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_is_null", _) => format!(
                    "({}).is_null({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_exec_guarded", _) => format!(
                    "({}).exec_guarded({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_run_guarded", _) => format!(
                    "({}).run_guarded({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                // The three readers, told apart by the vilan name because the
                // host helper cannot tell them apart at all.
                ("__db_column", "column_text") => format!(
                    "({}).text({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_column", "column_integer") => format!(
                    "({}).integer({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_column", "column_big_integer") => format!(
                    "({}).big_integer({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_column", "column_real") => format!(
                    "({}).real({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                ("__db_bytes", _) => format!(
                    "({}).bytes({})",
                    receiver(self)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        self.reaches_sqlite = true;
        Ok(Some(rendered))
    }

    /// Every host table this backend has, in ONE order — the single answer to
    /// "does the runtime have a body for this binding".
    ///
    /// An external call reaches it two ways, directly and through a blanket
    /// impl's selected member ([`NativeDispatch::Host`]), and the two used to
    /// carry the table list twice, which is how a table added to one site and
    /// not the other would emit a binding one way and refuse it the other.
    /// `Ok(None)` means no table answered and the caller refuses by name.
    fn lowered_host_binding(
        &mut self,
        target: Id,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let parameter_types: Vec<TypeId> = self
            .program
            .external_functions
            .get(&target)
            .map(|external| external.parameters.clone())
            .unwrap_or_default()
            .iter()
            .filter_map(|parameter_id| self.program.parameters.get(parameter_id))
            .map(|parameter| parameter.type_id)
            .collect();
        let saved = std::mem::replace(&mut self.host_parameter_types, parameter_types);
        let rendered =
            self.lowered_host_binding_in(target, name, binding, argument_ids, depth, span);
        self.host_parameter_types = saved;
        rendered
    }

    /// [`Self::lowered_host_binding`] with the binding's parameter types in
    /// [`Self::host_parameter_types`].
    fn lowered_host_binding_in(
        &mut self,
        target: Id,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        // J6: the concurrency helpers have native bodies in
        // `vilan_rt::executor`.
        if let Some(rendered) =
            self.runtime_host_binding(name, binding, argument_ids, depth, span)?
        {
            return Ok(Some(rendered));
        }
        // F18: the HTTP surface has native bodies in `vilan_rt::http`.
        if let Some(rendered) =
            self.http_host_binding(target, binding, argument_ids, depth, span)?
        {
            return Ok(Some(rendered));
        }
        // F1 S1b: `std::rpc`'s WebSocket client in `vilan_rt::ws`.
        if let Some(rendered) = self.ws_host_binding(target, binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        // F18 slice 2: `std::json`'s host seams in `vilan_rt::json`, and
        // `std::number`/`std::string`'s in the runtime's scalar half.
        if let Some(rendered) = self.json_host_binding(name, binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        if let Some(rendered) =
            self.scalar_host_binding(target, name, binding, argument_ids, depth, span)?
        {
            return Ok(Some(rendered));
        }
        if let Some(rendered) =
            self.math_host_binding(target, binding, argument_ids, depth, span)?
        {
            return Ok(Some(rendered));
        }
        if let Some(rendered) = self.host_module_binding(name, binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        if let Some(rendered) = self.db_host_binding(name, binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        if let Some(rendered) = self.image_host_binding(binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        if let Some(rendered) = self.window_host_binding(binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        if let Some(rendered) = self.gfx_host_binding(binding, argument_ids, depth)? {
            return Ok(Some(rendered));
        }
        self.crypto_host_binding(target, name, binding, argument_ids, depth)
    }

    /// M185: `std::image`'s nine host helpers, each one call into
    /// `vilan-rt-image` — the glue over `vilan-image`, the codec core the JS
    /// backend runs as wasm — and each RECORDS the reach, so the generated
    /// manifest names the crate.
    ///
    /// Keyed on the host symbol alone: every one is a `__image_`-prefixed name
    /// only `std::image` declares (as [`Emitter::crypto_host_binding`]'s
    /// helpers are). A picture or a byte buffer the runtime only READS is
    /// passed by reference ([`Emitter::place_argument`]), so rule 1 owes no
    /// copy for it; the counts are `usize` on both sides, and `Format` and
    /// `Fit` arrive as the `i32` codes `image.vl` maps them to.
    fn image_host_binding(
        &mut self,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(ExternBinding::Function {
            module: None,
            symbol,
        }) = binding
        else {
            return Ok(None);
        };
        let rendered = match *symbol {
            "__image_decode" => format!(
                "vilan_rt_image::decode(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            "__image_sniff" => format!(
                "vilan_rt_image::sniff(&{})",
                self.place_argument(argument_ids, 0, depth)?
            ),
            "__image_from_rgba" => format!(
                "vilan_rt_image::from_rgba({}, {}, &{})",
                self.value_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.place_argument(argument_ids, 2, depth)?
            ),
            "__image_width" => {
                format!("({}).width()", self.place_argument(argument_ids, 0, depth)?)
            }
            "__image_height" => {
                format!(
                    "({}).height()",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            "__image_rgba" => format!("({}).rgba()", self.place_argument(argument_ids, 0, depth)?),
            "__image_resize" => format!(
                "({}).resized({}, {}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?
            ),
            "__image_crop" => format!(
                "({}).cropped({}, {}, {}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?,
                self.value_argument(argument_ids, 4, depth)?
            ),
            "__image_encode" => format!(
                "({}).encode({}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?
            ),
            _ => return Ok(None),
        };
        self.reaches_image = true;
        Ok(Some(rendered))
    }

    /// F1 M2: `std::window`'s two host helpers, each one call into
    /// `vilan-rt-webview`, and each RECORDS the reach — the manifest names the
    /// crate, and `main` hands the program to the desktop shell. Keyed on the
    /// host symbol alone, as [`Emitter::image_host_binding`] is: only
    /// `std::window` declares a `__window_`-prefixed name. A window is a plain
    /// `u32` id on the vilan side, so nothing crosses but strings and numbers.
    /// A window's I/O is a source of the program's loop, so it links the
    /// readiness wait too.
    fn window_host_binding(
        &mut self,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(ExternBinding::Function {
            module: None,
            symbol,
        }) = binding
        else {
            return Ok(None);
        };
        let rendered = match *symbol {
            "__window_open" => format!(
                "vilan_rt_webview::open(&{}, &{}, {}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?
            ),
            "__window_close" => format!(
                "vilan_rt_webview::close({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            _ => return Ok(None),
        };
        self.reaches_window = true;
        self.reaches_poll = true;
        Ok(Some(rendered))
    }

    /// native-ui.md P1 (R8): `main` for a program that reaches `std::gfx`.
    /// Three edits to the `main` every program gets, and nothing else: the
    /// host's `install` first (above the other installs, which it subsumes
    /// or sits beside), and the loop functions the emitted `main` already
    /// calls replaced by the host's twins — `vilan_rt::executor::run_pending`
    /// after a synchronous body, `vilan_rt::executor::block_on` around an
    /// async one. Both keep `main_guard` around them, so a root failure the
    /// host re-raises after the window loop ends is the program's failure,
    /// in node's shape.
    ///
    /// Refused by name: a program that also reaches `std::window` (each
    /// wants the main thread, for a different window system's loop), and a
    /// `main` answering its exit code (it exits the moment its body returns,
    /// as `process.exit(main())` does, so no window loop would ever run).
    fn hand_main_to_the_gfx_host(&self, main_body: String) -> Result<String, Error> {
        if self.reaches_window {
            return Err(Error {
                trace: Vec::new(),
                note: None,
                msg: "this program reaches both `std::window` and `std::gfx`, and each \
                      needs the main thread for its own window system's loop (a webview's, \
                      a GPU window's): one program opens one kind of window. Draw the page's \
                      content with `std::gfx`, or show it in `std::window`"
                    .to_string(),
                span: Span::new((), 0..0),
            });
        }
        const SYNC_LOOP: &str = "    vilan_rt::executor::run_pending();\n";
        const ASYNC_LOOP: &str = "vilan_rt::main_guard(|| vilan_rt::executor::block_on(";
        let hosted = if main_body.contains(SYNC_LOOP) {
            main_body.replacen(SYNC_LOOP, "    vilan_rt_gfx::host::run_pending();\n", 1)
        } else if main_body.contains(ASYNC_LOOP) {
            main_body.replacen(
                ASYNC_LOOP,
                "vilan_rt::main_guard(|| vilan_rt_gfx::host::block_on(",
                1,
            )
        } else {
            return Err(Error {
                trace: Vec::new(),
                note: None,
                msg: "this program reaches `std::gfx`, and its `main` answers an exit code: \
                      the process exits the moment `main` returns, so no window loop would \
                      run. Declare `fun main()` with no return type, and end the program by \
                      closing its last window"
                    .to_string(),
                span: Span::new((), 0..0),
            });
        };
        Ok(hosted.replacen(
            "fn main() {\n",
            "fn main() {\n    vilan_rt_gfx::host::install();\n",
            1,
        ))
    }

    /// native-ui.md P1: `std::gfx`'s host helpers, each one call into
    /// `vilan-rt-gfx`'s `host` module, and each RECORDS the reach — the
    /// manifest names the crate, `main` hands the program to the host
    /// ([`Emitter::hand_main_to_the_gfx_host`]), and the termination signals
    /// and the readiness wait are linked too: a GPU window stops on SIGTERM
    /// as a server does, and its program's sockets are waited on by the
    /// readiness wait's helper thread. Keyed on the host symbol alone, as
    /// [`Emitter::window_host_binding`] is: only `std::gfx` declares a
    /// `__gfx_`-prefixed name. A window crosses as its id, a frame as its
    /// token, everything else as numbers, strings, `Bytes`, `|| void`
    /// callbacks and the host values (`TextLayout`, `Texture`, `Path`,
    /// `PathBuilder`), which the runtime READS and so takes by reference. `std::ui`'s `__ui_*`
    /// helpers (P2) ride the same table and the same reach: its element
    /// handle (`Node`) is a third host value, read the same way.
    fn gfx_host_binding(
        &mut self,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(ExternBinding::Function {
            module: None,
            symbol,
        }) = binding
        else {
            return Ok(None);
        };
        let Some((function, places)) = gfx_host_function(symbol) else {
            return Ok(None);
        };
        let mut arguments = Vec::with_capacity(argument_ids.len());
        for index in 0..argument_ids.len() {
            arguments.push(if places.contains(&index) {
                format!("&{}", self.place_argument(argument_ids, index, depth)?)
            } else {
                self.value_argument(argument_ids, index, depth)?
            });
        }
        self.reaches_gfx = true;
        self.reaches_signal = true;
        self.reaches_poll = true;
        Ok(Some(format!(
            "vilan_rt_gfx::host::{function}({})",
            arguments.join(", ")
        )))
    }

    /// Whether an `external struct` is the host value read by `symbol`'s
    /// first parameter — `std::image::Image` by `__image_width`, `std::gfx`'s
    /// `TextLayout` by `__gfx_layout_number`, `Texture` by
    /// `__gfx_texture_size`, `Path` by `__gfx_path_number` and `PathBuilder`
    /// by `__gfx_path_segment`. Decided by the helper that READS the struct,
    /// never by its name: `Image`, `Texture` and `TextLayout` are names a
    /// program may well give a host class of its own (a DOM
    /// `HTMLImageElement`, say); [`Emitter::node_buffer_struct`] is the same
    /// rule.
    fn struct_read_by(&self, struct_id: Id, reader: &str) -> bool {
        if !self
            .program
            .structs
            .get(&struct_id)
            .is_some_and(|declaration| declaration.external)
        {
            return false;
        }
        self.program.external_functions.values().any(|external| {
            matches!(
                external.extern_binding,
                Some(ExternBinding::Function {
                    module: None,
                    symbol,
                }) if symbol == reader
            ) && external
                .parameters
                .first()
                .and_then(|first| self.program.parameters.get(first))
                .is_some_and(|parameter| {
                    matches!(
                        self.resolve(parameter.type_id),
                        Some(Type::Struct(id, _)) if *id == struct_id
                    )
                })
        })
    }

    /// Whether an `external struct` is `std::image::Image` — decided by the
    /// helper that READS it: the declared first parameter of a
    /// `[extern("__image_width")]`. `Image` is a name a program may well give
    /// a host class of its own (a DOM `HTMLImageElement`, say), so the name is
    /// never read; [`Emitter::node_buffer_struct`] is the same rule.
    fn image_struct(&self, struct_id: Id) -> bool {
        self.struct_read_by(struct_id, "__image_width")
    }

    /// F40 (RULED (a)): the bindings `vilan-rt-crypto` answers — OS
    /// randomness, the SHA-512 family, HMAC and PBKDF2 — each of which RECORDS
    /// the reach, so the generated manifest names the crate.
    ///
    /// Two surfaces. std's helpers are keyed on the host symbol alone, since
    /// each is a `__`-prefixed name only `std::crypto` declares (as
    /// [`Emitter::host_module_binding`]'s `__sha256` is). node:crypto's
    /// `pbkdf2Sync` is keyed on the MODULE and symbol and NOT on the vilan
    /// name, because a program binds it ITSELF — kolt's `store.vl` declares
    /// `pbkdf2_sync` beside an `external struct HashBuffer` of its own naming —
    /// and a program's name for it is its own business. The `Buffer` that
    /// answers is recognized the same way: by the binding that PRODUCES the
    /// struct, never by what the program called it
    /// ([`Emitter::node_buffer_struct`]).
    ///
    /// Numeric arguments are widened to `i64` at the call, so the runtime's
    /// signatures do not depend on the width a declaration happened to choose
    /// (std says `i32` today; a program may say `u53`).
    fn crypto_host_binding(
        &mut self,
        target: Id,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(binding) = binding else {
            return Ok(None);
        };
        let rendered = match binding {
            ExternBinding::Function {
                module: None,
                symbol,
            } => match *symbol {
                "__random_bytes" => format!(
                    "vilan_rt_crypto::random_bytes(({}) as i64)",
                    self.value_argument(argument_ids, 0, depth)?
                ),
                "crypto.randomUUID" => "vilan_rt_crypto::random_uuid()".to_string(),
                "__sha384" => format!(
                    "vilan_rt_crypto::sha384_bytes({})",
                    self.value_argument(argument_ids, 0, depth)?
                ),
                "__sha512" => format!(
                    "vilan_rt_crypto::sha512_bytes({})",
                    self.value_argument(argument_ids, 0, depth)?
                ),
                "__hmac_sha512" => format!(
                    "vilan_rt_crypto::hmac_sha512_bytes({}, {})",
                    self.value_argument(argument_ids, 0, depth)?,
                    self.value_argument(argument_ids, 1, depth)?
                ),
                "__pbkdf2_sha512" => format!(
                    "vilan_rt_crypto::pbkdf2_sha512_bytes({}, {}, ({}) as i64, ({}) as i64)",
                    self.value_argument(argument_ids, 0, depth)?,
                    self.value_argument(argument_ids, 1, depth)?,
                    self.value_argument(argument_ids, 2, depth)?,
                    self.value_argument(argument_ids, 3, depth)?
                ),
                _ => return Ok(None),
            },
            ExternBinding::Function {
                module: Some("node:crypto"),
                symbol: "pbkdf2Sync",
            } => format!(
                "vilan_rt_crypto::pbkdf2_sync(&{}, &{}, ({}) as i64, ({}) as i64, &{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?,
                self.value_argument(argument_ids, 2, depth)?,
                self.value_argument(argument_ids, 3, depth)?,
                self.place_argument(argument_ids, 4, depth)?
            ),
            // `buffer.toString(encoding)` on the `Buffer` `pbkdf2Sync`
            // answered. A plain `Uint8Array`'s `toString` is a different
            // function (it joins the elements with commas and ignores its
            // argument), which is why the receiver has to be a Buffer and not
            // any bytes.
            ExternBinding::Method { symbol }
                if symbol.unwrap_or(name) == "toString"
                    && argument_ids.len() == 2
                    && self
                        .host_receiver_struct(target)
                        .is_some_and(|receiver| self.node_buffer_struct(receiver)) =>
            {
                format!(
                    "({}).to_string_encoded(&{})",
                    self.place_argument(argument_ids, 0, depth)?,
                    self.place_argument(argument_ids, 1, depth)?
                )
            }
            _ => return Ok(None),
        };
        self.reaches_crypto = true;
        Ok(Some(rendered))
    }

    /// The struct an external member's `self` parameter is declared at — the
    /// id, where [`Emitter::host_receiver_type`] answers std's name for it.
    fn host_receiver_struct(&self, target: Id) -> Option<Id> {
        let external = self.program.external_functions.get(&target)?;
        let first = external.parameters.first()?;
        let parameter = self.program.parameters.get(first)?;
        match self.resolve(parameter.type_id)? {
            Type::Struct(id, _) => Some(*id),
            _ => None,
        }
    }

    /// Whether an `external struct` is node's `Buffer` — decided by the
    /// binding that PRODUCES it: the declared return type of a
    /// `[extern("node:crypto", "pbkdf2Sync")]`.
    ///
    /// A program names the host class whatever it likes (kolt says
    /// `HashBuffer`), so the name is no evidence and is never read; what the
    /// program cannot choose is what node hands back from that call. Only
    /// `external` declarations qualify — a vilan struct is never a host class,
    /// which is the rule [`Emitter::nominal_struct`]'s name table keeps too.
    fn node_buffer_struct(&self, struct_id: Id) -> bool {
        if !self
            .program
            .structs
            .get(&struct_id)
            .is_some_and(|declaration| declaration.external)
        {
            return false;
        }
        self.program.external_functions.values().any(|external| {
            matches!(
                external.extern_binding,
                Some(ExternBinding::Function {
                    module: Some("node:crypto"),
                    symbol: "pbkdf2Sync",
                })
            ) && matches!(
                self.resolve(external.return_type_id),
                Some(Type::Struct(id, _)) if *id == struct_id
            )
        })
    }

    /// The plain `node:fs/promises` set and `std::crypto`'s digest (F18
    /// slice 2).
    ///
    /// Keyed on the pair (module + host symbol, vilan name) for
    /// [`Emitter::json_host_binding`]'s reason, and here it is load-bearing in
    /// a second way: `readFile` and `writeFile` each back TWO declarations that
    /// differ only in whether the payload is text or bytes
    /// (`read_file_encoded`/`read_bytes`, `write_file`/`write_bytes`), exactly
    /// as `std::http`'s socket writes do.
    ///
    /// The `FsOptions` forms joined with F156 (`vilan_rt::fs::FsOptions`);
    /// `sha384`/`sha512` are absent, the SHA-512 block function this slice did
    /// not need, and stay refused BY NAME.
    fn host_module_binding(
        &mut self,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(ExternBinding::Function { module, symbol }) = binding else {
            return Ok(None);
        };
        let one = |emitter: &mut Self, path: &str| {
            Ok(Some(format!(
                "vilan_rt::{path}({})",
                emitter.value_argument(argument_ids, 0, depth)?
            )))
        };
        let two = |emitter: &mut Self, path: &str| {
            let first = emitter.value_argument(argument_ids, 0, depth)?;
            let second = emitter.value_argument(argument_ids, 1, depth)?;
            Ok(Some(format!("vilan_rt::{path}({first}, {second})")))
        };
        match (*module, *symbol, name) {
            (None, "__sha256", _) => one(self, "crypto::sha256_bytes"),
            // F18 slice 3: the two seams `std::rpc::server` reaches beyond
            // `Bytes` — `std::time`'s host clock (the handshake rate limit
            // stamps each attempt) and node:crypto's `createHash`, whose SHA-1
            // is the WebSocket accept key. The hash's two methods are
            // receiver-keyed in [`Emitter::http_host_binding`].
            // `std::fs::stat`'s host glue: `require_build` probes the build
            // manifest with it before reading, so `serve_build` reaches it at
            // boot. The three `RawStat` getters are receiver-keyed in
            // [`Emitter::http_host_binding`].
            (None, "__fs_stat", "raw_stat") => one(self, "fs::stat"),
            // M168: `std::build`'s "beside the running module" probe. A native
            // binary is not written into the build's output folder (it lives
            // under `dist/native/<name>/target/`), so nothing is beside it to
            // find: the empty answer sends `build_of` to the working folder,
            // which is where a native server always looked.
            (None, "__module_dir", "module_dir") => Ok(Some("vilan_rt::str_new(\"\")".to_string())),
            (None, "Date.now", "now_millis") => {
                Ok(Some("vilan_rt::time::now_millis()".to_string()))
            }
            // F?4: `std::process`'s host bindings, each one call into
            // `vilan_rt::process` (`env` and `args` are intrinsics, below).
            (None, "process.exit", "exit") => one(self, "process::exit"),
            (None, "process.cwd", "cwd") => Ok(Some("vilan_rt::process::cwd()".to_string())),
            // A173 S2: `process::keys()`'s terminal mode is FFI, so it is
            // `vilan-rt-term`'s, and naming it is what links that crate.
            (None, "__term_enter", _) => {
                self.reaches_term = true;
                Ok(Some("vilan_rt_term::enter()".to_string()))
            }
            (None, "__term_leave", _) => {
                self.reaches_term = true;
                Ok(Some("vilan_rt_term::leave()".to_string()))
            }
            // M181: `std::url`'s percent-encoding pair, hand-written in
            // `vilan_rt::url` to JavaScript's rules (the JS backend's
            // `__percent_encode`/`__percent_decode` helpers).
            (None, "__percent_encode", _) => Ok(Some(format!(
                "vilan_rt::url::percent_encode(&{})",
                self.place_argument(argument_ids, 0, depth)?
            ))),
            (None, "__percent_decode", _) => Ok(Some(format!(
                "vilan_rt::url::percent_decode(&{})",
                self.place_argument(argument_ids, 0, depth)?
            ))),
            // A173 S1 / E?5: `prompt`'s unterminated, flushed write.
            // B687: `std::http`'s declined-body instrument.
            (None, "__http_refused_body_census", _) => {
                Ok(Some("vilan_rt::http::refused_body_census()".to_string()))
            }
            (None, "__stdout_write", _) => Ok(Some(format!(
                "vilan_rt::process::stdout_write(&{})",
                self.place_argument(argument_ids, 0, depth)?
            ))),
            (Some("node:crypto"), "createHash", "create_hash") => Ok(Some(format!(
                "vilan_rt::crypto::create_hash(&{})",
                self.place_argument(argument_ids, 0, depth)?
            ))),
            (Some("node:fs/promises"), "readFile", "read_bytes") => one(self, "fs::read_bytes"),
            (Some("node:fs/promises"), "readFile", "read_file_encoded") => {
                two(self, "fs::read_text")
            }
            (Some("node:fs/promises"), "writeFile", "write_file") => two(self, "fs::write_text"),
            (Some("node:fs/promises"), "writeFile", "write_bytes") => two(self, "fs::write_bytes"),
            (Some("node:fs/promises"), "appendFile", _) => two(self, "fs::append"),
            (Some("node:fs/promises"), "copyFile", _) => two(self, "fs::copy"),
            (Some("node:fs/promises"), "rename", _) => two(self, "fs::rename"),
            (Some("node:fs/promises"), "unlink", _) => one(self, "fs::remove"),
            (Some("node:fs/promises"), "readdir", "read_dir") => one(self, "fs::read_dir"),
            (Some("node:fs/promises"), "mkdir", "create_dir") => one(self, "fs::create_dir"),
            (Some("node:fs/promises"), "rmdir", _) => one(self, "fs::remove_dir"),
            // F156: the four calls that take `std::fs`'s options object, and
            // the object itself (`Object()` under `new_fs_options` alone: the
            // symbol is any fresh `{}`).
            (None, "Object", "new_fs_options") => {
                Ok(Some("vilan_rt::fs::FsOptions::new()".to_string()))
            }
            (Some("node:fs/promises"), "mkdir", "mkdir_with") => two(self, "fs::mkdir_with"),
            (Some("node:fs/promises"), "rm", "rm_with") => two(self, "fs::rm_with"),
            (Some("node:fs/promises"), "readdir", "raw_scan_dir") => two(self, "fs::scan_dir"),
            (Some("node:fs/promises"), "cp", "cp_with") => {
                let from = self.value_argument(argument_ids, 0, depth)?;
                let to = self.value_argument(argument_ids, 1, depth)?;
                let options = self.value_argument(argument_ids, 2, depth)?;
                Ok(Some(format!(
                    "vilan_rt::fs::cp_with({from}, {to}, {options})"
                )))
            }
            (None, "__fs_read_dir_all", "read_dir_all") => one(self, "fs::read_dir_all"),
            _ => Ok(None),
        }
    }

    /// The Rust scalar one `[extern("Number")]` binding of `std::number` labels
    /// its argument with — read off the DECLARED RETURN TYPE, not off the
    /// binding's name.
    ///
    /// The name is a hint and it lies: `label_i64(value: f64): i53` is the
    /// vilan width `i53`, whose native width is `i64`, and a read of the name
    /// answered "there is no `i64`" and refused `numeric-types.vl`. The
    /// declaration is where the vilan type is said, which is the same reason
    /// [`Emitter::math_host_binding`] casts from it.
    ///
    /// `str` is excluded — `Number` never answers one — and so is anything that
    /// is not a scalar primitive, which is how a `BigInt` receiver falls
    /// through to the arm above it.
    fn scalar_label_target(
        &mut self,
        target: Id,
        span: Span,
    ) -> Result<Option<&'static str>, Error> {
        let Some(external) = self.program.external_functions.get(&target) else {
            return Ok(None);
        };
        let returns = external.return_type_id;
        let Some(Type::Struct(struct_id, _)) = self.resolve(returns) else {
            return Ok(None);
        };
        let Some(declaration) = self.program.structs.get(struct_id) else {
            return Ok(None);
        };
        let _ = span;
        Ok(scalar_type(declaration.name).filter(|rendered| *rendered != "vilan_rt::Str"))
    }

    /// Whether a call's receiver is a `BigInt` — the one width
    /// [`Emitter::scalar_host_binding`]'s `Number` family cannot cast.
    fn receiver_is_bigint(&self, argument_ids: &[Id]) -> bool {
        let Some(&receiver) = argument_ids.first() else {
            return false;
        };
        let Some(Type::Struct(struct_id, _)) = self
            .type_of(receiver)
            .and_then(|type_id| self.resolve(type_id))
        else {
            return false;
        };
        self.program
            .structs
            .get(struct_id)
            .is_some_and(|declaration| declaration.external && declaration.name == "BigInt")
    }

    /// `std::number`'s `Math.*` family (F18 slice 2).
    ///
    /// Almost all of it is the `f64` method of the same name, so the table is
    /// the exceptions plus a list. The three that are NOT a rename:
    ///
    /// - `Math.round` rounds a half UP where Rust's rounds away from zero
    ///   (`Math.round(-2.5)` is `-2`), and `Math.sign` passes both zeros and
    ///   `NaN` through where `signum` answers `±1` for them. Both go to
    ///   `vilan_rt`, which states the divergence at each.
    /// - `Math.pow` computes in DOUBLE even where the declaration labels the
    ///   result an integer, so the integer widths go through `f64` and cast
    ///   back rather than through `i32::pow`, which panics on an overflow the
    ///   other backend simply widens through.
    ///
    /// The result is cast to the DECLARED return type, which is the whole of
    /// what makes one table serve `f64`, `f32` and the six integer widths: JS
    /// has one number type and the declaration is where the vilan one is said.
    fn math_host_binding(
        &mut self,
        target: Id,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let Some(ExternBinding::Function {
            module: None,
            symbol,
        }) = binding
        else {
            return Ok(None);
        };
        let Some(method) = symbol.strip_prefix("Math.") else {
            return Ok(None);
        };
        let Some(external) = self.program.external_functions.get(&target) else {
            return Ok(None);
        };
        let returns = self.rust_type(external.return_type_id, span)?;
        if scalar_type(&returns).is_none() && !is_integer_type(&returns) && returns != "f64" {
            return Ok(None);
        }
        let receiver = self.value_argument(argument_ids, 0, depth)?;
        // Every arm computes in `f64` and casts back, because that is what the
        // other backend does: a JS number IS an `f64`, and the vilan width is a
        // label on the result. The cast is a no-op where the declaration says
        // `f64`, which is most of this family.
        let subject = format!("(({receiver}) as f64)");
        let unary = |body: String| Ok(Some(format!("(({body}) as {returns})")));
        match method {
            "abs" => unary(format!("{subject}.abs()")),
            "sqrt" => unary(format!("{subject}.sqrt()")),
            "cbrt" => unary(format!("{subject}.cbrt()")),
            "floor" => unary(format!("{subject}.floor()")),
            "ceil" => unary(format!("{subject}.ceil()")),
            "trunc" => unary(format!("{subject}.trunc()")),
            "exp" => unary(format!("{subject}.exp()")),
            "log" => unary(format!("{subject}.ln()")),
            "log10" => unary(format!("{subject}.log10()")),
            "log2" => unary(format!("{subject}.log2()")),
            "sin" => unary(format!("{subject}.sin()")),
            "cos" => unary(format!("{subject}.cos()")),
            "tan" => unary(format!("{subject}.tan()")),
            "asin" => unary(format!("{subject}.asin()")),
            "acos" => unary(format!("{subject}.acos()")),
            "atan" => unary(format!("{subject}.atan()")),
            "round" => unary(format!("vilan_rt::js_math_round({subject})")),
            "sign" => unary(format!("vilan_rt::js_math_sign({subject})")),
            "pow" | "min" | "max" | "atan2" | "hypot" => {
                let other = self.value_argument(argument_ids, 1, depth)?;
                let other = format!("(({other}) as f64)");
                let body = match method {
                    "pow" => format!("{subject}.powf({other})"),
                    "min" => format!("{subject}.min({other})"),
                    "max" => format!("{subject}.max({other})"),
                    "atan2" => format!("{subject}.atan2({other})"),
                    _ => format!("{subject}.hypot({other})"),
                };
                unary(body)
            }
            _ => Ok(None),
        }
    }

    /// The host bindings `std::number` and `std::string` declare over
    /// JavaScript's global coercions (F18 slice 2).
    ///
    /// Three shapes, and none of them is a conversion natively:
    ///
    /// - `label_i32(value: f64): i32` and its eleven siblings are `Number(v)`
    ///   over an `f64` that `fold_signed`/`fold_unsigned` has ALREADY folded
    ///   into the target's range. `Number` is the identity there; the vilan
    ///   type is the whole of what the call says. So the emission is the cast,
    ///   and it is exact because the value is already in range and integral.
    /// - `as_f64(self): f64` on each integer width, on `f32` and on `BigInt` is
    ///   `Number(x)`, which is again the identity: a JS number IS an `f64`.
    /// - `code_at` is `charCodeAt`, the one binding here that is a real
    ///   function — `vilan_rt::str_code_at` indexes the same UTF-16 code units
    ///   `str_len` counts.
    ///
    /// Keyed on the pair (host symbol, vilan name), for
    /// [`Emitter::json_host_binding`]'s reason: `Number` is `std::json`'s
    /// symbol too, and there the receiver is a `JsonValue` and the emission is
    /// a coercion rather than a cast.
    fn scalar_host_binding(
        &mut self,
        target: Id,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let rendered = match binding {
            // `BigInt::as_f64` is `Number(big)`, and a `BigInt` is a NEWTYPE
            // natively (F32), so it converts through its own method where
            // every other width is an `as` cast.
            Some(ExternBinding::Function {
                module: None,
                symbol: "Number",
            }) if name == "as_f64" && self.receiver_is_bigint(argument_ids) => format!(
                "({}).to_f64()",
                self.value_argument(argument_ids, 0, depth)?
            ),
            Some(ExternBinding::Function {
                module: None,
                symbol: "Number",
            }) if let Some(scalar) = self.scalar_label_target(target, span)? => format!(
                "(({}) as {scalar})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            // debugging.md S0: `Location::text` is `String(location)` on JS,
            // where a location IS its text. The pair is std's alone: the other
            // `String` binding is `std::json`'s `coerce_str`.
            Some(ExternBinding::Function {
                module: None,
                symbol: "String",
            }) if name == "text" => {
                format!(
                    "vilan_rt::str_new(({}).0)",
                    self.value_argument(argument_ids, 0, depth)?
                )
            }
            // F100: `f64::is_finite` is `Number.isFinite(x)`, which over a
            // number is exactly Rust's `is_finite` (neither NaN nor ±∞).
            Some(ExternBinding::Function {
                module: None,
                symbol: "Number.isFinite",
            }) if name == "is_finite" => format!(
                "(({}) as f64).is_finite()",
                self.value_argument(argument_ids, 0, depth)?
            ),
            Some(ExternBinding::Method {
                symbol: Some("charCodeAt"),
            }) if name == "code_at" => format!(
                "vilan_rt::str_code_at(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            // F156: `str::index_of`/`last_index_of`'s raw halves — the host's
            // `indexOf`/`lastIndexOf`, `-1` for absence, counted in UTF-16 code
            // units as `substring` is (`vilan_rt::str_index_of` says how).
            Some(ExternBinding::Method {
                symbol: Some("indexOf"),
            }) if name == "raw_index_of" => format!(
                "vilan_rt::str_index_of(&{}, &{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            Some(ExternBinding::Method {
                symbol: Some("lastIndexOf"),
            }) if name == "raw_last_index_of" => format!(
                "vilan_rt::str_last_index_of(&{}, &{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            _ => return Ok(None),
        };
        Ok(Some(rendered))
    }

    /// The host bindings `vilan-rt`'s JSON value answers (F18 slice 2).
    ///
    /// **The key is the pair (host symbol, vilan name)**, for the reason
    /// [`Emitter::http_host_binding`] keys on its own pair and more sharply:
    /// three of these symbols are `String`, `Boolean` and `Number`, which
    /// `std::number` also binds — `label_i32(value: f64)` is `[extern("Number")]`
    /// and is not a JSON coercion at all. A symbol alone would claim it and
    /// emit a method no `f64` has. Both halves of the key are static facts
    /// about the declaration, so nothing at a call site can confuse them.
    ///
    /// `Ok(None)` means "not one of ours" and the caller refuses by name.
    fn json_host_binding(
        &mut self,
        name: &str,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(ExternBinding::Function {
            module: None,
            symbol,
        }) = binding
        else {
            return Ok(None);
        };
        let rendered = match (*symbol, name) {
            // TRUSTING, as `std::json` documents it: malformed text is a host
            // exception, which natively is the abort every host throw takes.
            // The guarded parse is the `TryParseJson` INTRINSIC, not this.
            ("JSON.parse", "parse_json_value") => {
                format!(
                    "vilan_rt::json::parse(&{})",
                    self.place_argument(argument_ids, 0, depth)?
                )
            }
            // `JSON.stringify(value)` under whatever name declared it:
            // `impl i32 with Json`'s `to_json`, `std::debug`'s `debug`, and a
            // DERIVED struct's `to_json` calling the scalar one per field.
            // `vilan_rt::Json` is that rendering and already existed — it is
            // what `canonical_hash` keys on (F20) — so this arm is a rename
            // rather than a second stringifier, and keying it on the SYMBOL
            // rather than on one vilan name is the point: every declaration of
            // it means the same function.
            ("JSON.stringify", _) if argument_ids.len() == 1 => format!(
                "vilan_rt::str_new(&vilan_rt::Json::json(&{}))",
                self.place_argument(argument_ids, 0, depth)?
            ),
            // F158: `JsonValue::keys`'s host half, reached only past its object
            // check.
            ("Object.keys", "json_object_keys") => {
                format!("({}).keys()", self.place_argument(argument_ids, 0, depth)?)
            }
            ("Object.hasOwn", "has_json_field") => format!(
                "({}).has_field(&{})",
                self.place_argument(argument_ids, 0, depth)?,
                self.place_argument(argument_ids, 1, depth)?
            ),
            ("String", "coerce_str") => format!(
                "({}).coerce_str()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            ("Boolean", "coerce_bool") => format!(
                "({}).coerce_bool()",
                self.place_argument(argument_ids, 0, depth)?
            ),
            // The twelve `Number` coercions differ only in the vilan type they
            // label the result with, and `json.vl` reaches every one of them
            // only past a `kind() == Number` check — so the cast is over a
            // number that is already a number.
            ("Number", _) if let Some(scalar) = json_coercion_target(name) => format!(
                "(({}).coerce_number() as {scalar})",
                self.place_argument(argument_ids, 0, depth)?
            ),
            _ => return Ok(None),
        };
        Ok(Some(rendered))
    }

    /// Whether `id` — a declaration — is std's own, which is what lets a host
    /// table key on a common NAME without claiming an app's declaration of it.
    fn std_declared(&self, id: Id) -> bool {
        self.program
            .source_of(id)
            .is_some_and(|source| self.program.std_sources.contains(&source))
    }

    /// The host bindings `vilan_rt::ws` answers (F1 S1b): `std::rpc`'s
    /// WebSocket client — the constructor, the seven methods and setters on
    /// the socket, the message event's three reads of `data`, the
    /// `ArrayBuffer` view and the class oracle that tell a binary message from
    /// a text one, the two `new Promise` one-shots a socket event settles, the
    /// dial's abort listener, and the HMR hooks a native build has no shim
    /// for.
    ///
    /// Every arm is gated on std's declaration ([`Emitter::std_declared`]):
    /// `new WebSocket`, `close`, `data` and `new Promise` are all host names
    /// an app's own binding could carry with a different meaning. The methods
    /// are keyed on the receiver's host type and the vilan name, as the HTTP
    /// table's are, because two pairs share a host symbol (`send`, `data`).
    fn ws_host_binding(
        &mut self,
        target: Id,
        binding: Option<&ExternBinding<'src>>,
        argument_ids: &[Id],
        depth: usize,
    ) -> Result<Option<String>, Error> {
        let Some(binding) = binding else {
            return Ok(None);
        };
        if !self.std_declared(target) {
            return Ok(None);
        }
        let Some(external) = self.program.external_functions.get(&target) else {
            return Ok(None);
        };
        let name = external.name;
        let rendered = match (binding, name) {
            (
                ExternBinding::New {
                    module: None,
                    symbol: "WebSocket",
                },
                _,
            ) => {
                // F160: a dialed socket is a source the loop waits on.
                self.reaches_poll = true;
                format!(
                    "vilan_rt::ws::WebSocket::connect(&{}, &{})",
                    self.place_argument(argument_ids, 0, depth)?,
                    self.place_argument(argument_ids, 1, depth)?
                )
            }
            // `dial_promise` and `reply_promise`: a task its executor's
            // resolver settles, first call wins.
            (
                ExternBinding::New {
                    module: None,
                    symbol: "Promise",
                },
                "dial_promise" | "reply_promise",
            ) => format!(
                "vilan_rt::executor::promise({})",
                self.value_argument(argument_ids, 0, depth)?
            ),
            // `new Uint8Array(buffer)` over a whole `ArrayBuffer`: natively
            // the buffer already IS the shared byte buffer, so the view is the
            // same handle.
            (
                ExternBinding::New {
                    module: None,
                    symbol: "Uint8Array",
                },
                "bytes_of_buffer",
            ) => format!("({}).clone()", self.place_argument(argument_ids, 0, depth)?),
            (
                ExternBinding::Function {
                    module: None,
                    symbol: "Object.prototype.toString.call",
                },
                _,
            ) => format!(
                "vilan_rt::json::host_kind(&{})",
                self.place_argument(argument_ids, 0, depth)?
            ),
            (
                ExternBinding::Function {
                    module: None,
                    symbol: "__dial_on_abort",
                },
                _,
            ) => format!(
                "vilan_rt::executor::on_abort(&{}, {})",
                self.place_argument(argument_ids, 0, depth)?,
                self.value_argument(argument_ids, 1, depth)?
            ),
            // HMR is the JS backend's dev loop (`--watch`); a native build has
            // no shim, so the guard answers `false` — exactly what it answers
            // in a JS build run without one — and the registration it guards
            // is never reached.
            (
                ExternBinding::Function {
                    module: None,
                    symbol: "__hmr_active",
                },
                _,
            ) => "false".to_string(),
            (
                ExternBinding::Function {
                    module: None,
                    symbol: "__hmr_register_teardown",
                },
                _,
            ) => format!(
                "{{ let _ = {}; }}",
                self.value_argument(argument_ids, 0, depth)?
            ),
            _ => {
                let Some(receiver) = self.host_receiver_type(target) else {
                    return Ok(None);
                };
                match (receiver, name) {
                    ("WebSocket", "transmit") => format!(
                        "({}).transmit(&{})",
                        self.place_argument(argument_ids, 0, depth)?,
                        self.place_argument(argument_ids, 1, depth)?
                    ),
                    ("WebSocket", "transmit_bytes") => format!(
                        "({}).transmit_bytes(&{})",
                        self.place_argument(argument_ids, 0, depth)?,
                        self.place_argument(argument_ids, 1, depth)?
                    ),
                    ("WebSocket", "set_binary_type") => format!(
                        "({}).set_binary_type(&{})",
                        self.place_argument(argument_ids, 0, depth)?,
                        self.place_argument(argument_ids, 1, depth)?
                    ),
                    ("WebSocket", "set_on_message" | "set_on_close" | "set_on_error") => {
                        format!(
                            "({}).{name}({})",
                            self.place_argument(argument_ids, 0, depth)?,
                            self.value_argument(argument_ids, 1, depth)?
                        )
                    }
                    ("WebSocket", "close") => {
                        format!("({}).close()", self.place_argument(argument_ids, 0, depth)?)
                    }
                    ("SocketMessage", "data" | "data_value" | "data_buffer") => format!(
                        "({}).{name}()",
                        self.place_argument(argument_ids, 0, depth)?
                    ),
                    ("AbortHook", "detach") => {
                        format!(
                            "({}).detach()",
                            self.place_argument(argument_ids, 0, depth)?
                        )
                    }
                    _ => return Ok(None),
                }
            }
        };
        Ok(Some(rendered))
    }

    /// The host type an `[extern(method|get|set)]`'s RECEIVER is declared at —
    /// the discriminator [`Emitter::http_host_binding`] keys on.
    ///
    /// Read off the declaration's own `self` parameter rather than off the
    /// receiver EXPRESSION at the call site, so it is a static fact about the
    /// binding and cannot be confused by a generic call or by an inference that
    /// has not landed.
    fn host_receiver_type(&self, target: Id) -> Option<&'src str> {
        let external = self.program.external_functions.get(&target)?;
        let first = external.parameters.first()?;
        let parameter = self.program.parameters.get(first)?;
        match self.resolve(parameter.type_id)? {
            Type::Struct(id, _) => self
                .program
                .structs
                .get(id)
                .filter(|declaration| declaration.external)
                .map(|declaration| declaration.name),
            _ => None,
        }
    }

    /// An `async || T` argument as a pinned future — the shape the executor's
    /// join takes.
    ///
    /// The argument is a closure LITERAL at every call site std writes (the
    /// helper exists to be handed one), and what the future needs is its BODY,
    /// not an `Rc<dyn Fn>` wrapping it. Anything else is refused rather than
    /// wrapped, because a body this cannot see through is a body the join cannot
    /// await.
    fn pinned_body_argument(
        &mut self,
        argument_ids: &[Id],
        index: usize,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let Some(&argument) = argument_ids.get(index) else {
            return Err(unsupported("a runtime helper called with no body", span));
        };
        let Some(Expr::Closure(closure_id)) = self.program.entity_map.get(&argument).cloned()
        else {
            return Err(unsupported(
                "a runtime helper whose body is not written as a closure at the call site",
                span,
            ));
        };
        let closure = self
            .program
            .closures
            .get(&closure_id)
            .cloned()
            .ok_or_else(|| unsupported("a runtime helper whose body did not resolve", span))?;
        if !closure.parameters.is_empty() {
            return Err(unsupported(
                "a runtime helper whose body takes a parameter",
                span,
            ));
        }
        let body = self.expression(closure.return_, depth)?;
        let prelude = self.async_capture_prelude(closure.return_);
        Ok(format!(
            "{{ {prelude}vilan_rt::executor::pin_future(async move {{ {body} }}) }}"
        ))
    }

    /// The `let x = x.clone();` run that goes BEFORE an `async move` block the
    /// emitter writes (J6).
    ///
    /// The block is `move`, so it takes every binding it mentions — and the
    /// enclosing frame almost always reads the same ones afterwards (`sleep`
    /// reads the threaded nursery the spawn then hands to `spawn_in`, and
    /// `nursery`'s join reads the nursery it also passes as an argument). The
    /// clones are bound in a fresh scope OUTSIDE the block and shadow the
    /// originals, so the block moves copies and the frame keeps its own. Every
    /// value a vilan program can capture is `Clone` by construction: rule 1
    /// already says a capture is a copy, and a handle's copy is the same
    /// handle.
    fn async_capture_prelude(&mut self, body: Id) -> String {
        self.async_capture_prelude_declaring(body, &HashSet::new(), None)
    }

    /// [`Emitter::async_capture_prelude`] with names the CALLER knows are
    /// declared inside and the body walk cannot see — a tuple parameter's
    /// destructured binders (F18).
    ///
    /// F168: `named` is the set of hidden context parameters a closure
    /// literal's body names, when this is that literal's inner prelude: one it
    /// does not name is not captured by the literal ([`Self::closure`]), so the
    /// block does not take it either.
    fn async_capture_prelude_declaring(
        &mut self,
        body: Id,
        seed: &HashSet<Id>,
        named: Option<&HashSet<Id>>,
    ) -> String {
        let mut declared_inside = seed.clone();
        let mut referenced = HashSet::new();
        let mut visited = HashSet::new();
        self.scan_closure(body, &mut declared_inside, &mut referenced, &mut visited);
        let mut captures: Vec<Id> = referenced
            .into_iter()
            .filter(|binding| {
                !declared_inside.contains(binding)
                    // A `Local` naming an enum VARIANT is not a place, and a
                    // module-level binding is read through its own cell.
                    && !self.module_bindings.contains(binding)
                    && (self.program.variables.contains_key(binding)
                        || self.program.parameters.contains_key(binding)
                        || (self
                            .program
                            .context_hidden_parameters
                            .contains_key(binding)
                            && named.is_none_or(|named| named.contains(binding))))
            })
            .collect();
        captures.sort_by_key(|binding| binding.0);
        captures
            .iter()
            .map(|binding| {
                let name = self.binding_name(*binding);
                format!("let {name} = {name}.clone(); ")
            })
            .collect()
    }

    /// A closure literal applied at its own call site, as a block binding the
    /// parameters (J6).
    ///
    /// `Some` when the shape is one this can take, `None` when the caller should
    /// fall back to building the closure and calling it — which is the honest
    /// answer for a body that `ret`urns, since a `return` inside the block would
    /// leave the ENCLOSING function rather than the closure.
    fn applied_closure(
        &mut self,
        closure_id: Id,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<Option<String>, Error> {
        let closure = self
            .program
            .closures
            .get(&closure_id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved closure", span))?;
        if closure.parameters.len() != argument_ids.len()
            || !closure.parameter_destructures.is_empty()
            || self.body_returns(closure.return_)
        {
            return Ok(None);
        }
        let mut bindings = String::new();
        for (parameter_id, argument) in closure.parameters.iter().zip(argument_ids) {
            // The parameter binding CONSUMES the argument, exactly as a real
            // closure call would — see [`Emitter::copy_a_consumed_place_read`].
            let value = self.consumed_value_of(*argument, depth)?;
            let _ = write!(
                bindings,
                "let {} = {value}; ",
                self.binding_name(*parameter_id)
            );
        }
        let body = self.expression(closure.return_, depth)?;
        Ok(Some(format!("{{ {bindings}{body} }}")))
    }

    /// Whether an expression tree contains a `ret` — the one thing that makes
    /// inlining a closure body into its caller's frame observable.
    fn body_returns(&self, expr_id: Id) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return true;
        };
        if matches!(
            self.program.entity_map.get(&expr_id),
            Some(Expr::FunctionReturn(_))
        ) {
            return true;
        }
        self.children_of(expr_id)
            .into_iter()
            .any(|child| self.body_returns(child))
    }

    /// Whether a call site awaits — the union of the two channels the JS emitter
    /// reads (J2, async-polymorphism.md A.1): a call to an async callee, and a
    /// call the async inference recorded as awaiting because its subject is not
    /// a plain binding (an async field, an async-returning call, an adapted
    /// parameter).
    fn call_awaits(&self, call_expr_id: Id, call_id: Id) -> bool {
        if self.program.awaited_calls.contains(&call_expr_id)
            || self.program.awaited_calls.contains(&call_id)
        {
            return true;
        }
        // F22: this instance's own await set — a call that is awaited BECAUSE
        // the callee was emitted as an async adapted instance, which the
        // declaration cannot say.
        if self
            .current_instance
            .as_ref()
            .is_some_and(|instance| instance.awaited_calls.contains(&call_expr_id))
        {
            return true;
        }
        let Some(call) = self.program.function_calls.get(&call_id) else {
            return false;
        };
        let Some(Expr::Local(target)) = self.program.entity_map.get(&call.subject_id) else {
            return false;
        };
        self.program.async_functions.contains(target) || self.program.async_values.contains(target)
    }

    // ----------------------------------------------------------- the call --

    /// F108: a refusal raised inside a function's BODY carries the file its
    /// span indexes, as the note the CLI attributes a refusal by (E190's
    /// channel): a span into std rendered against the entry printed one bare
    /// `Error:` line, no file and no line. Only the innermost body says so —
    /// an error that already names its file is passed through.
    fn locate_refusal(&self, mut error: Error, function: Id) -> Error {
        if error.note.is_some() {
            return error;
        }
        let Some(source) = self.program.note_source_of(function) else {
            return error;
        };
        if source == vilan_core::analyzer::SourceId(0) {
            return error;
        }
        let name = self
            .program
            .functions
            .get(&function)
            .map_or("a function", |function| function.name);
        error.note = Some(vilan_core::error::Note {
            span: error.span,
            msg: format!("in `{name}`'s body"),
            source: Some(source),
        });
        error
    }

    /// F108: a refusal located in a LIBRARY file (std, a dependency) that a
    /// call in the user's own code reached, re-anchored AT that call: the
    /// library's line is not one the reader can act on, and the call that
    /// instantiated it is — `names.push_many([])` on a `List<str>`, whose `[]`
    /// stays open (`List<unknown>`) and is refused as a value of an
    /// unresolved type inside `push_many`. The sentence gains where the
    /// construct was found (the body and its file).
    fn anchor_refusal_at_call(&self, mut error: Error, call_expr_id: Id) -> Error {
        let Some(note) = &error.note else {
            return error;
        };
        let Some(found_in) = note.source else {
            return error;
        };
        let is_library = |source: vilan_core::analyzer::SourceId| {
            self.program
                .source_layers
                .get(source.0 as usize)
                .is_some_and(|layer| layer.containing.is_some())
        };
        let Some(call_source) = self.program.note_source_of(call_expr_id) else {
            return error;
        };
        if !is_library(found_in) || is_library(call_source) {
            return error;
        }
        let file = self
            .program
            .source_path(found_in)
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "a library file".to_string());
        let call_span = self.span_of(call_expr_id);
        let found = format!("{} (`{file}`)", note.msg);
        error.msg = format!(
            "{} The construct is {found}, which this call instantiates.",
            error.msg
        );
        error.note = Some(vilan_core::error::Note {
            span: call_span,
            msg: format!("{found}, reached from this call"),
            source: Some(call_source),
        });
        error.span = call_span;
        error
    }

    /// One call, plus the `.await` an async callee owes (J6).
    fn call(
        &mut self,
        call_expr_id: Id,
        call_id: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        // A closure LITERAL applied right here — which is what
        // `Context::run(value, body)` lowers to (`body(value)`, the literal as
        // the call's own subject). It becomes a BLOCK binding the parameters
        // rather than an `Rc<dyn Fn>` built and called in one breath: one fewer
        // allocation, and — the reason it is not just a tidy-up — an `await` in
        // the body then sits inside the enclosing `async fn` instead of inside a
        // non-async closure, which is the only way `nursery`'s own body
        // compiles. It takes no `.await` of its own: the awaits are already in
        // the body where the closure wrote them.
        if let Some(call) = self.program.function_calls.get(&call_id).cloned()
            && let Some(Expr::Closure(closure_id)) =
                self.program.entity_map.get(&call.subject_id).cloned()
            && let Some(rendered) =
                self.applied_closure(closure_id, &call.argument_ids, depth, span)?
        {
            return Ok(rendered);
        }
        let rendered = self
            .call_expression(call_expr_id, call_id, depth, span)
            .map_err(|error| self.anchor_refusal_at_call(error, call_expr_id))?;
        if self.call_awaits(call_expr_id, call_id) {
            // B725: an awaited call back into the function being emitted —
            // directly or around a cycle — would make its future contain
            // itself (rustc E0733), so the call's future is boxed.
            let rendered = if self.calls_back_into_itself(call_id) {
                format!("Box::pin({rendered})")
            } else {
                rendered
            };
            let mut awaited = Self::awaited(&rendered);
            for _ in 0..self.assimilated_task_layers(call_id) {
                awaited = Self::awaited(&awaited);
            }
            return Ok(awaited);
        }
        Ok(rendered)
    }

    /// B725: whether `call_id` calls a function that reaches the function
    /// being emitted — a self-call, or one edge of a mutual recursion. An
    /// `async fn`'s future holds the futures it awaits, so an awaited call
    /// around such a cycle is a future of infinite size until one edge is
    /// boxed; boxing every edge of the cycle is the simple sufficient rule.
    /// A closure's calls count as its enclosing body's (an inline-awaited
    /// closure's future is part of it), which over-approximates harmlessly.
    fn calls_back_into_itself(&mut self, call_id: Id) -> bool {
        let Some(current) = self.current_function else {
            return false;
        };
        let Some(Expr::Local(target)) = self
            .program
            .function_calls
            .get(&call_id)
            .and_then(|call| self.program.entity_map.get(&call.subject_id))
        else {
            return false;
        };
        let target = *target;
        if !self.program.functions.contains_key(&target) {
            return false;
        }
        if target == current {
            return true;
        }
        if !self.reachable_functions.contains_key(&target) {
            let reached = self.functions_reached_from(target);
            self.reachable_functions.insert(target, reached);
        }
        self.reachable_functions[&target].contains(&current)
    }

    /// Every function `start`'s body (its closures included) reaches through
    /// direct calls, transitively.
    fn functions_reached_from(&self, start: Id) -> HashSet<Id> {
        let graph = self.program.call_graph();
        let mut reached = HashSet::new();
        let mut pending = vec![start];
        let mut walked = HashSet::new();
        while let Some(node) = pending.pop() {
            if !walked.insert(node) {
                continue;
            }
            for call in graph.calls_of(node) {
                if let vilan_core::call_graph::CallTarget::Function(callee) = call.target
                    && reached.insert(callee)
                {
                    pending.push(callee);
                }
            }
            if let Some(children) = graph.closure_children_of(node) {
                pending.extend(children.iter().copied());
            }
        }
        reached
    }

    /// F107 (B149's native half): a call to a function WRITTEN `async` whose
    /// signature returns a `Task` — the payload the call answers, and how
    /// many `Task` layers its awaited future hands back beyond it. `async fun
    /// make(): Task<i32>` answers a `Task<i32>` when its future is awaited,
    /// and the JS host ASSIMILATES that handle — the caller's `await` adopts
    /// the promise the body returned — so the call types as the `i32`
    /// (`assimilated_task_payload`, the analyzer's reading of the same
    /// layers). Natively each layer is one more `.await` of the handle. A
    /// function async only by inference keeps its declared type, as the
    /// analyzer does, and owes none.
    fn assimilated_return(&self, call_id: Id, returned: TypeId) -> (TypeId, usize) {
        let written_async = self
            .program
            .function_calls
            .get(&call_id)
            .and_then(|call| match self.program.entity_map.get(&call.subject_id) {
                Some(Expr::Local(target)) => self.program.functions.get(target),
                _ => None,
            })
            .is_some_and(|function| function.is_async);
        if !written_async {
            return (returned, 0);
        }
        let mut layers = 0;
        let mut seen = HashSet::new();
        let mut current = returned;
        while seen.insert(current) {
            match self.resolve(current) {
                Some(Type::Struct(struct_id, arguments))
                    if self
                        .program
                        .structs
                        .get(struct_id)
                        .is_some_and(|declaration| declaration.name == "Task") =>
                {
                    let Some(&inner) = arguments.first() else {
                        break;
                    };
                    layers += 1;
                    current = inner;
                }
                _ => break,
            }
        }
        (current, layers)
    }

    /// F120: how many `Task` layers wrap the value `id` answers — the
    /// handles an `async` block's body owes an `.await` each. An `async`
    /// block nested as the value carries no type of its own, and is one.
    fn task_layers(&self, id: Id) -> usize {
        let tail = self.value_tail(id);
        if matches!(self.program.entity_map.get(&tail), Some(Expr::Async(_))) {
            return 1;
        }
        let Some(type_id) = self.type_of(tail).or_else(|| self.type_of(id)) else {
            return 0;
        };
        let mut layers = 0;
        let mut seen = HashSet::new();
        let mut current = type_id;
        while seen.insert(current) {
            match self.resolve(current) {
                Some(Type::Struct(struct_id, arguments))
                    if self
                        .program
                        .structs
                        .get(struct_id)
                        .is_some_and(|declaration| {
                            declaration.name == "Task" && declaration.external
                        }) =>
                {
                    let Some(&inner) = arguments.first() else {
                        break;
                    };
                    layers += 1;
                    current = inner;
                }
                _ => break,
            }
        }
        layers
    }

    /// The expression whose value a block answers — its tail, through nested
    /// blocks — or `id` itself.
    fn value_tail(&self, id: Id) -> Id {
        let mut current = id;
        let mut seen = HashSet::new();
        while seen.insert(current) {
            match self.program.entity_map.get(&current) {
                Some(Expr::Block((_, tail))) => current = *tail,
                _ => break,
            }
        }
        current
    }

    /// [`Self::assimilated_return`]'s layer count for a call — the `.await`s
    /// its handle owes beyond the call's own.
    fn assimilated_task_layers(&self, call_id: Id) -> usize {
        self.signature_return_type(call_id)
            .map_or(0, |returned| self.assimilated_return(call_id, returned).1)
    }

    fn call_expression(
        &mut self,
        call_expr_id: Id,
        call_id: Id,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let function_call = self
            .program
            .function_calls
            .get(&call_id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved call", span))?;
        let Some(Expr::Local(target)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            // A value call — `(h.f)()`. The subject is a counted closure.
            let subject = self.expression(function_call.subject_id, depth)?;
            let callee_type = self.type_of(function_call.subject_id);
            // A subject that runs code is evaluated before its arguments, and
            // nothing moves ahead of it: the arguments keep their places.
            let mut prelude = String::new();
            let arguments = self.closure_call_arguments(
                callee_type,
                &function_call.argument_ids,
                depth,
                self.runs_no_code(function_call.subject_id)
                    .then_some(&mut prelude),
            )?;
            return Ok(Self::with_argument_prelude(
                prelude,
                format!("({subject})({})", arguments.join(", ")),
            ));
        };
        let target = *target;

        // A variant constructor builds the value directly.
        if let Some(Expr::EnumVariant(enum_id, index)) = self.program.entity_map.get(&target) {
            let (enum_id, index) = (*enum_id, *index);
            // A VIEW inside an enum payload (`Option<&mut T>`, the shape behind
            // a view-returning `Arena::get`). The type system has no reference
            // form — a payload's type is its POINTEE's, and viewness is
            // recorded beside it — so the emitted variant takes a value and
            // `Some(&mut x)` does not typecheck. Named rather than emitted:
            // carrying the viewness into the payload type is its own slice.
            if function_call.argument_ids.iter().any(|argument| {
                matches!(
                    self.program.entity_map.get(argument),
                    Some(Expr::Reference(_, _))
                )
            }) {
                let arguments = self.variant_arguments(
                    call_expr_id,
                    enum_id,
                    index,
                    &function_call.argument_ids,
                );
                let path = self.variant_path(enum_id, index, &arguments, span)?;
                let mut rendered = Vec::new();
                for argument in &function_call.argument_ids {
                    rendered.push(self.expression(*argument, depth)?);
                }
                return Ok(format!("{path}({})", rendered.join(", ")));
            }
            let arguments =
                self.variant_arguments(call_expr_id, enum_id, index, &function_call.argument_ids);
            let path = self.variant_path(enum_id, index, &arguments, span)?;
            if function_call.argument_ids.is_empty() {
                return Ok(path);
            }
            // Each payload is a POSITION, so a constructor nested in it closes
            // from it the way it would under a `let`'s annotation (F76):
            // `Some(Maybe::Nothing)` under `Option<Maybe<i32>>`. The payload
            // types are read off the position's own expectation, never off the
            // arguments the site recorded — inside a generic instance those
            // can name the wrong parameter (F66), and an expectation is
            // something a literal or a struct obeys. Only a CLOSED payload type
            // is handed down: an open one says nothing, and an `any` one would
            // wrap the value.
            let payload_types = match self.expected_type.and_then(|type_id| self.resolve(type_id)) {
                Some(Type::Enum(expected, expected_arguments))
                    if *expected == enum_id
                        && expected_arguments
                            .iter()
                            .all(|argument| self.is_grounded(*argument)) =>
                {
                    let expected_arguments = expected_arguments.clone();
                    self.variant_payload_types(enum_id, index, &expected_arguments)
                }
                _ => Vec::new(),
            };
            let mut rendered = Vec::new();
            for (slot, argument) in function_call.argument_ids.iter().enumerate() {
                let expecting = payload_types
                    .get(slot)
                    .copied()
                    .filter(|payload_type| self.is_grounded(*payload_type));
                rendered.push(match expecting {
                    Some(_) => self.consumed_value_of_expecting(*argument, expecting, depth)?,
                    None => self.consumed_value_of(*argument, depth)?,
                });
            }
            return Ok(format!("{path}({})", rendered.join(", ")));
        }

        // A124 R3: `o.member(..)` where `o` is a trait OBJECT — a slot call.
        if let Some(member) = self.program.dyn_method_calls.get(&call_id).copied() {
            // B605: the receiver's type as THIS call site settles it — a
            // generic call's `dyn Pipe<Option<P>>` read under the call's own
            // binding (`pipe_of(a).effect(..)`), where the record alone names
            // the callee's `P`.
            let receiver_type = function_call
                .argument_ids
                .first()
                .copied()
                .and_then(|receiver| self.settled_value_type(receiver))
                .ok_or_else(|| {
                    unsupported("a call through an object whose receiver has no type", span)
                })?;
            return self.object_call(
                receiver_type,
                member,
                &function_call.argument_ids,
                depth,
                span,
            );
        }

        // `T::member(..)` inside a monomorphized body, and `value.method()` on
        // a value whose type IS a bounded `T`: the analyzer could not pin the
        // callee, so it recorded how to re-resolve it at each instantiation.
        // Both are keyed by the CONSTRAINT, one against the accessor and one
        // against the call (the JS emitter reads the same two places).
        for keyed_on in [function_call.subject_id, call_id] {
            if let Some(GenericDispatch::OnConstraint(constraint_id, member)) =
                self.program.generic_dispatch.get(&keyed_on).copied()
                && let Some(&bound) = self.current_substitution.get(&constraint_id)
            {
                let concrete = self.concrete(bound);
                let own_values = self
                    .program
                    .own_generic_call_bindings
                    .get(&call_id)
                    .cloned()
                    .unwrap_or_default();
                let preferred = self
                    .program
                    .bound_dispatch_traits
                    .get(&call_id)
                    .or_else(|| {
                        self.program
                            .bound_dispatch_traits
                            .get(&function_call.subject_id)
                    })
                    .cloned();
                if let Some(dispatch) =
                    self.resolve_dispatch(concrete, member, &own_values, preferred, span)?
                {
                    self.intrinsic_call = Some(call_expr_id);
                    return self.emit_dispatch(dispatch, &function_call.argument_ids, depth, span);
                }
                return Err(unsupported(
                    &format!(
                        "a call to `{member}` through a generic parameter that resolves to no \
                         member of the concrete type"
                    ),
                    span,
                ));
            }
        }
        // A trait method re-dispatched to the receiver's concrete type: an
        // inherited default called on a concrete value, or a `self`-call inside
        // a default body (no type recorded — it dispatches on the type the
        // default is being specialized for).
        if let Some(GenericDispatch::OnType(recorded, member)) =
            self.program.generic_dispatch.get(&call_id).copied()
            && let Some(type_id) = recorded.or(self.current_self_type)
        {
            let concrete = self.concrete(type_id);
            let preferred = self.program.bound_dispatch_traits.get(&call_id).cloned();
            let own_values = self
                .program
                .own_generic_call_bindings
                .get(&call_id)
                .cloned()
                .unwrap_or_default();
            if let Some(dispatch) =
                self.resolve_dispatch(concrete, member, &own_values, preferred, span)?
            {
                self.intrinsic_call = Some(call_expr_id);
                return self.emit_dispatch(dispatch, &function_call.argument_ids, depth, span);
            }
            return Err(unsupported(
                &format!("a trait call to `{member}` that resolves to no member of the receiver"),
                span,
            ));
        }

        if Some(target) == self.program.dbg_fn_id {
            return self.dbg_call(call_id, &function_call.argument_ids, depth, span);
        }
        if Some(target) == self.program.dbg_stack_fn_id {
            return self.dbg_stack_call(call_id, &function_call.argument_ids, depth, span);
        }
        if Some(target) == self.program.print_fn_id {
            if let Some(printed) =
                self.printed_aggregate(&function_call.argument_ids, depth, span)?
            {
                return Ok(printed);
            }
            self.refuse_unprintable(&function_call.argument_ids, span)?;
            let value = self.place_argument(&function_call.argument_ids, 0, depth)?;
            return Ok(format!("vilan_rt::print(&({value}))"));
        }
        if Some(target) == self.program.panic_fn_id {
            let value = self.place_argument(&function_call.argument_ids, 0, depth)?;
            // debugging.md S0: the site (or the forwarded caller), appended by
            // `track_caller` as the second argument.
            let location =
                self.caller_location_argument(&function_call.argument_ids, 1, call_id, depth)?;
            return Ok(format!("vilan_rt::panic_at(&({value}), {location})"));
        }
        if Some(target) == self.program.caller_fn_id {
            return self.caller_location_argument(&function_call.argument_ids, 0, call_id, depth);
        }
        if Some(target) == self.program.list_new_fn_id {
            return Ok("Vec::new()".to_string());
        }
        if Some(target) == self.program.list_push_fn_id {
            // A MUTATING receiver, so a boxed binding reaches its cell — see
            // [`Emitter::mutable_place`]. The ITEM is rendered first when the
            // receiver lives in a cell, for the reason
            // [`Emitter::emit_intrinsic`] states: the borrow outlives the call
            // and a read of the same binding inside the item would meet it.
            // The item is STORED, so it is a consuming position (see
            // [`Emitter::consumed_value_of_expecting`]), and its position is
            // the receiver's ELEMENT type: `ops.push(Delta::Reset(current))`
            // on a `List<Delta<K, T>>` is where `Reset`'s `K` — which its
            // payload does not mention — is closed, exactly as a `let`'s
            // annotation closes it ([`Emitter::variant_arguments`]).
            let element_type = function_call
                .argument_ids
                .first()
                .and_then(|receiver| self.type_of(*receiver))
                .and_then(|type_id| self.resolve(type_id))
                .and_then(|resolved| match resolved {
                    Type::Struct(_, arguments) => arguments.first().copied(),
                    _ => None,
                });
            let item = match function_call.argument_ids.get(1) {
                Some(argument) => {
                    self.consumed_value_of_expecting(*argument, element_type, depth)?
                }
                None => "()".to_string(),
            };
            let receiver = match function_call.argument_ids.first() {
                Some(argument) => self.mutable_receiver(*argument, depth)?,
                None => "()".to_string(),
            };
            if function_call
                .argument_ids
                .first()
                .is_some_and(|receiver| self.place_lives_in_a_cell(*receiver))
            {
                return Ok(format!(
                    "{{ let __borrowed1 = {item}; {receiver}.push(__borrowed1) }}"
                ));
            }
            return Ok(format!("{receiver}.push({item})"));
        }
        if let Some(intrinsic) = self.program.intrinsics.get(&target).copied() {
            self.intrinsic_call = Some(call_expr_id);
            return self.emit_intrinsic(intrinsic, &function_call.argument_ids, depth, span);
        }
        if let Some(external) = self.program.external_functions.get(&target) {
            let name = external.name;
            let binding = external.extern_binding.clone();
            if let Some(rendered) = self.lowered_host_binding(
                target,
                name,
                binding.as_ref(),
                &function_call.argument_ids,
                depth,
                span,
            )? {
                return Ok(rendered);
            }
            let what = format!(
                "the host binding `{name}`{}",
                match binding {
                    Some(ExternBinding::Function { symbol, .. }) => format!(" (`{symbol}`)"),
                    _ => String::new(),
                }
            );
            let rendered = self.host_gap(what, span);
            // F29: the census goes on into the arguments — this is the call
            // that hid nine bindings inside `createServer`'s handler.
            self.census_walk(&function_call.argument_ids, depth);
            return rendered;
        }

        // A named BINDING that holds a closure — `g()` where `g` is a
        // parameter or a local. The subject is a place, not a definition, so it
        // is called as a value; an `Rc<dyn Fn>` derefs to the call.
        if self.program.parameters.contains_key(&target)
            || self.program.variables.contains_key(&target)
        {
            let callee_type = self.type_of(function_call.subject_id);
            let mut prelude = String::new();
            let arguments = self.closure_call_arguments(
                callee_type,
                &function_call.argument_ids,
                depth,
                Some(&mut prelude),
            )?;
            let callee = self.read_module_binding_or_local(target, span)?;
            return Ok(Self::with_argument_prelude(
                prelude,
                format!("({callee})({})", arguments.join(", ")),
            ));
        }

        // An ordinary call, monomorphized against whatever binds it.
        let mut substitution =
            self.call_substitution(call_id, target, &function_call.generic_argument_ids);
        self.close_open_bindings_from_position(&mut substitution, target);
        self.close_open_bindings_from_arguments(
            &mut substitution,
            target,
            &function_call.argument_ids,
        );
        // F21: an `Option` whose payload is a VIEW is a `&`/`&mut` natively,
        // and a `match` subject carries it as one, the leg binding the
        // reference and reading through it. F99: a by-value or `&` argument
        // that consumes a SHARED one where it stands reads its payload out
        // (`arena.get(a).unwrap_or(-1)`: `unwrap_or` is monomorphised at the
        // pointee, `Option<i32>`), which is rule 1's copy of a view read as a
        // value, taken at the only moment the view is read. Anywhere else —
        // a `let` holding it, a `&mut` payload — it is named rather than
        // emitted; the general answer is a monomorphisation keyed on
        // viewness, which is its own slice.
        let carries_a_payload_view = self
            .program
            .functions
            .get(&target)
            .is_some_and(|function| self.payload_view_of(function).is_some());
        let payload_view = self
            .program
            .functions
            .get(&target)
            .and_then(|function| self.payload_view_of(function));
        let copies_the_payload =
            payload_view == Some(false) && std::mem::take(&mut self.copying_a_payload_view);
        if carries_a_payload_view
            && !copies_the_payload
            && !std::mem::take(&mut self.matching_the_subject)
        {
            return self.host_gap(
                "an `Option` with a VIEW payload held anywhere but where it is read at once \
                 (a `match` subject, or a by-value or `&` argument of a shared view: the \
                 payload is a reference natively, and a generic over it monomorphises at the \
                 pointee)"
                    .to_string(),
                span,
            );
        }
        // F22: the instance this call must reach — the async bits this
        // instance recorded for it, which are empty for every call in a
        // program that writes no async closure.
        let bits = self.callee_bits(call_expr_id);
        let name = self
            .ensure_function_with_bits(target, &substitution, &bits)?
            .name;
        self.refuse_unthreaded_context(target, &name, &function_call.argument_ids, span)?;
        let mut prelude = String::new();
        self.argument_substitution = Some(substitution.clone());
        let arguments = self.call_arguments_adapting(
            target,
            Some(&name),
            &function_call.argument_ids,
            depth,
            &mut prelude,
            &bits,
        );
        self.argument_substitution = None;
        let arguments = arguments?;
        let rendered =
            Self::with_argument_prelude(prelude, format!("{name}({})", arguments.join(", ")));
        // F99: the option is consumed where it stands, so its payload is read
        // out now — the copy rule 1 owes a view read as a value — and the
        // option is the pointee's (`arena.get(a).unwrap_or(-1)`).
        if copies_the_payload {
            return Ok(format!("({rendered}).cloned()"));
        }
        Ok(rendered)
    }

    // ------------------------------------------------- arguments by position --

    /// One call's arguments, rendered per POSITION against the callee's own
    /// conventions: a by-value parameter takes a VALUE (rule 1's copy where the
    /// analyzer recorded one), a `&`/`&mut` parameter takes a PLACE.
    ///
    /// The distinction is not cosmetic, and getting it wrong was a live
    /// miscompile: every argument used to be rendered as a value, so a loaned
    /// parameter handed on to a `&mut` position became `&mut (xs).clone()` —
    /// `xs.push(1)` inside `fun bump(xs: &mut List<i32>)` pushed into a
    /// temporary and `side-effect-let.vl` printed `0 0` where the JS backend
    /// printed `1 2`. A borrow is by definition not a copy, so a reference
    /// position never takes one.
    /// With the `let`s a cell-resident `&mut` argument owes written into
    /// `prelude` (F30).
    ///
    /// A `&mut` argument naming a boxed or module-level binding BORROWS its
    /// cell, and the borrow lives to the end of the statement — so a read of
    /// the same binding in a LATER argument meets it and panics, where the JS
    /// backend (whose `&mut` is a plain reference) prints an answer. The
    /// by-value arguments are hoisted ahead of the borrow, which is the order
    /// JS has for free. Reference arguments are left where they are: hoisting
    /// one would name a borrow rather than a value, and two loans of ONE
    /// binding where either is mutable is what rule 4 refuses anyway.
    ///
    /// F168: `instance` names the callee instance where the call has one, and
    /// an argument at a hidden context parameter the instance does not declare
    /// is not passed ([`Self::instance_declares`]).
    fn call_arguments(
        &mut self,
        target: Id,
        instance: Option<&str>,
        argument_ids: &[Id],
        depth: usize,
        prelude: &mut String,
    ) -> Result<Vec<String>, Error> {
        self.call_arguments_adapting(target, instance, argument_ids, depth, prelude, &[])
    }

    /// [`Self::call_arguments`], told which of the callee's parameters this
    /// call hands an ASYNC closure (F22).
    fn call_arguments_adapting(
        &mut self,
        target: Id,
        instance: Option<&str>,
        argument_ids: &[Id],
        depth: usize,
        prelude: &mut String,
        callee_bits: &[Id],
    ) -> Result<Vec<String>, Error> {
        let declared: Vec<vilan_core::analyzer::Parameter<'src>> = self
            .program
            .functions
            .get(&target)
            .map(|function| function.parameters.clone())
            .unwrap_or_default()
            .iter()
            .filter_map(|parameter_id| self.program.parameters.get(parameter_id).cloned())
            .collect();
        let conventions: Vec<Receiving> = declared
            .iter()
            .map(|parameter| self.receiving_form(parameter))
            .collect();
        // Taken, not read: the arguments below are walked under the CALLER's
        // substitution, and a call nested inside one sets its own.
        let callee_substitution = self.argument_substitution.take();
        // Whether any argument will take a borrow of a cell that the arguments
        // after it must not be evaluated under.
        let borrows_a_cell = argument_ids.iter().enumerate().any(|(index, argument)| {
            matches!(conventions.get(index), Some(Receiving::RefMut))
                && self.place_lives_in_a_cell(*argument)
        });
        // F35: the same hoist for a `&mut` argument whose PLACE a later
        // by-value argument reads — a trait default's `self.splice(self.size(),
        // 0, [value])` over `&mut self`. JS evaluates the reads first for free;
        // Rust's two-phase borrow covers only an autoref METHOD receiver, and
        // the emitted call is a free function handed `&mut *this`, so the read
        // met a live mutable borrow and rustc refused it (E0502). Taking the
        // place has no effect of its own, so evaluating the values ahead of it
        // is the order the program already had.
        //
        // B705: and a `&mut place` the source WROTE as the argument
        // (`grow(&mut xs, xs.len())`), whose borrow is the same live one.
        let borrows_a_read_place = argument_ids.iter().enumerate().any(|(index, argument)| {
            let place = match self.program.entity_map.get(argument) {
                Some(&Expr::Reference(place, true)) => Some(place),
                _ if matches!(conventions.get(index), Some(Receiving::RefMut)) => Some(*argument),
                _ => None,
            };
            place
                .and_then(|place| {
                    self.place_spine(place)
                        .map(|(root, _)| root)
                        // B711 S1b: a place through a held key borrows its
                        // whole root for the call, as it is chosen at run time.
                        .or_else(|| {
                            self.place_reaches_through_a_held_key(place)
                                .then(|| self.root_binding_of_place(place))
                                .flatten()
                        })
                })
                .is_some_and(|root| {
                    argument_ids
                        .iter()
                        .enumerate()
                        .skip(index + 1)
                        .any(|(later, read)| {
                            matches!(conventions.get(later), None | Some(Receiving::ByValue))
                                && self.reads_binding(*read, root)
                        })
                })
        });
        // F49: a `&` argument over a BOXED binding is a VIEW of its cell for
        // the call (see [`Emitter::cell_view_place`]), taken after every
        // by-value argument has been evaluated — the same hoist.
        // M191: a callee that hands back a VIEW (`map.slot(key)`) of a receiver
        // living in a cell keeps the cell's borrow for as long as the view
        // lives, so its arguments cannot be settled in a block ahead of the
        // borrow (F30/F49/F129): the block would drop the borrow the view is
        // made of. They are evaluated in place instead, receiver first.
        let returns_a_view = self
            .program
            .functions
            .get(&target)
            .is_some_and(|function| function.returns_view || function.returns_mut_view);
        let views_allowed =
            !self.no_cell_views && !returns_a_view && self.views_its_arguments(target, callee_bits);
        // F123: a std lookup that runs no user code (`HashSet::contains`,
        // `HashMap::get`/`contains_key` over a key whose `hash` is std's)
        // reads a `Shared` view's field receiver through the cell, as F114's
        // reading intrinsics do, instead of copying the collection out — unless
        // the key argument writes the cell (F135: the read is a copy taken
        // where it stands, spec §6.7, which the analyzer's `clone_sites` marks
        // for the JS backend too).
        let reads_a_shared_receiver = views_allowed
            && matches!(conventions.first(), Some(Receiving::Ref))
            && self.std_lookup_runs_no_user_code(target, argument_ids)
            && argument_ids.first().is_some_and(|receiver| {
                self.is_a_cell_read_place(*receiver)
                    && !self.copy_applies(self.program.clone_sites.get(receiver))
            });
        let takes_a_view: Vec<bool> = argument_ids
            .iter()
            .enumerate()
            .map(|(index, argument)| {
                views_allowed
                    && matches!(conventions.get(index), Some(Receiving::Ref))
                    && (self.takes_a_cell_view(argument_ids, index, *argument)
                        || (index == 0 && reads_a_shared_receiver))
            })
            .collect();
        let views_a_cell = takes_a_view.contains(&true);
        // F129: an argument that COPIES out of a captured binding's cell — a
        // spine over a boxed binding, of a type the JS backend hands on by
        // reference — while a later argument runs code is copied LAST, after
        // the other arguments are settled, so a later argument that writes
        // the binding in place is seen by the callee as on JS (spec §6.9's
        // native note, the order F49's views have). A `Shared` read is copied
        // where it stands (F135: spec §6.7).
        let defers_a_copy: Vec<bool> = (0..argument_ids.len())
            .map(|index| {
                !returns_a_view
                    && self.defers_its_cell_copy(&conventions, argument_ids, &takes_a_view, index)
            })
            .collect();
        let defers_copies = defers_a_copy.contains(&true);
        // F143: a `&mut` argument over a MODULE-LEVEL binding borrows its
        // `thread_local!` cell for the call, taken where the call is made —
        // so a `&` argument that runs code (`both(&mut global, &reset())`,
        // `reset` re-binding `global`) is settled ahead of it as the by-value
        // ones are, rather than evaluated under the borrow (the runtime's
        // reentrancy stop; JS reads `global` after `reset()`).
        let borrows_a_module_cell = argument_ids.iter().enumerate().any(|(index, argument)| {
            matches!(conventions.get(index), Some(Receiving::RefMut))
                && self
                    .module_place_subscripts_run_code(match self.program.entity_map.get(argument) {
                        Some(&Expr::Reference(operand, _)) => operand,
                        _ => *argument,
                    })
                    .is_some()
        });
        let borrows_a_cell = if returns_a_view {
            borrows_a_read_place
        } else {
            borrows_a_cell || borrows_a_read_place || views_a_cell || defers_copies
        };
        let mut deferred_copies = String::new();
        let mut view_borrows = String::new();
        let mut views = 0;
        self.refuse_a_closure_beside_a_cell_view(&conventions, argument_ids)?;
        self.refuse_two_loans_of_one_promoted_root(&conventions, argument_ids)?;
        self.refuse_two_loans_through_a_held_key(&conventions, argument_ids)?;
        // The callee's WHOLE parameter list, hidden context parameters
        // included (they have no `parameters` record, so `declared` omits
        // them). A call can carry MORE arguments than that: the context pass
        // threads a hidden argument at a trait call when SOME impl of the
        // member needs the context, and the impl this instance dispatched to
        // (`SignalCell::sub`, from `keyed_forward`'s `source.sub(..)`) declares
        // none. JavaScript drops a surplus argument; a Rust call cannot take
        // one, and a surplus argument can only be the pass's (the analyzer
        // refuses a written one), so it is dropped here too.
        let arity = self
            .program
            .functions
            .get(&target)
            .map(|function| function.parameters.len());
        if let Some(span) = self.reentrant_view_read(&declared, argument_ids) {
            return Err(unsupported(
                "a closure handed a `&mut` view of a value that reads the same place again \
                 inside it (`cell.update(|&mut list| cell.get())`: a read that aliases a live \
                 write, which the JS backend answers with the in-progress value and safe Rust \
                 cannot express)",
                span,
            ));
        }
        let parameter_ids: Vec<Id> = self
            .program
            .functions
            .get(&target)
            .map(|function| function.parameters.clone())
            .unwrap_or_default();
        let mut rendered = Vec::new();
        for (index, argument) in argument_ids.iter().enumerate() {
            if arity.is_some_and(|arity| index >= arity) {
                break;
            }
            // F168: a hidden context argument the callee instance does not
            // declare — its body names the parameter nowhere — is not passed.
            // It is the pass's read of a context value, so leaving it
            // unevaluated changes nothing else.
            if let Some(parameter) = parameter_ids.get(index)
                && !self.instance_declares(instance, *parameter)
            {
                continue;
            }
            // F20: an argument standing in a `lazy` parameter is a cell, not a
            // value — see [`Emitter::lazy_argument`].
            if let Some(cell) = self.lazy_argument(*argument, depth) {
                rendered.push(cell?);
                continue;
            }
            if takes_a_view.get(index).copied().unwrap_or(false)
                && let Some(path) = self.cell_view_place(
                    *argument,
                    depth,
                    prelude,
                    &mut view_borrows,
                    &mut views,
                    index == 0 && reads_a_shared_receiver,
                )?
            {
                rendered.push(format!("&{path}"));
                continue;
            }
            let wants_a_place = !matches!(conventions.get(index), None | Some(Receiving::ByValue));
            // A `&mut` parameter (a `&mut self` receiver among them) takes a
            // place the callee WRITES, so a binding that lives in a cell has to
            // reach the cell — see [`Emitter::mutable_place`]. A `&` parameter
            // deliberately does NOT: a shared loan cannot write, so the value
            // read is indistinguishable from the place and costs no borrow that
            // could collide with another read in the same statement.
            let wants_a_mutable_place = matches!(conventions.get(index), Some(Receiving::RefMut));
            let expecting = declared.get(index).map(|parameter| {
                self.argument_position(parameter.type_id, callee_substitution.as_ref())
            });
            // A parameter declared `async |T| U` takes a future-answering
            // closure, so a sync literal at the call site is wrapped.
            // F22: an argument standing in a parameter this INSTANCE adapts is
            // a future-answering closure too, which the declaration does not
            // say (`fun run(f: || i32)` is declared sync and reached with an
            // async closure at one of its two call sites).
            self.expects_async_value = declared.get(index).is_some_and(|parameter| {
                self.program.async_values.contains(&parameter.id)
                    || callee_bits.contains(&parameter.id)
            });
            // F99: an argument that IS a call handing back an `Option<&T>`,
            // at a position that reads it (by value, or by `&`), takes the
            // option with its payload read out ([`Emitter::copying_a_payload_view`]).
            let copies_a_payload =
                !wants_a_mutable_place && self.hands_back_a_shared_payload_view(*argument);
            let saved_copying =
                std::mem::replace(&mut self.copying_a_payload_view, copies_a_payload);
            let text = if wants_a_place {
                // The declared type is threaded even for a PLACE, because a
                // numeric LITERAL at a `&`/`&mut` position still has to be
                // written at the width the signature names — `as_f32(self)`
                // takes `&f64` and `number-math.vl` hands it `0f`, whose own
                // record is `f32` (see [`Emitter::number_literal`]).
                let saved = std::mem::replace(&mut self.expected_type, expecting);
                let place = if wants_a_mutable_place {
                    self.mutable_place(*argument, depth)
                } else {
                    self.expression(*argument, depth)
                };
                self.expected_type = saved;
                self.expects_async_value = false;
                place
            } else {
                // A by-value parameter CONSUMES its argument, so a plain read
                // of a place copies — see [`Emitter::copy_a_consumed_place_read`].
                let saved_erasing = std::mem::replace(
                    &mut self.erasing_argument,
                    callee_substitution
                        .clone()
                        .map(|binding| (*argument, binding)),
                );
                let value = self.value_of_expecting(*argument, expecting, depth);
                self.erasing_argument = saved_erasing;
                self.expects_async_value = false;
                value.map(|value| self.copy_a_consumed_place_read(*argument, value))
            };
            self.copying_a_payload_view = saved_copying;
            let mut text = text?;
            // H9: a `mut` parameter of aggregate type is copied at BODY ENTRY
            // on the JS backend (`parameter_entry_clones`), because there the
            // callee and the caller share one array and the copy has to happen
            // somewhere. Natively the argument is MOVED into the callee, so the
            // one place the copy can happen is here — `grow(list)` followed by
            // `list.len()` was a borrow-after-move on a program the JS backend
            // runs. The same copy, at the only seam Rust offers for it.
            if declared.get(index).is_some_and(|parameter| {
                self.program.parameter_entry_clones.contains(&parameter.id)
            }) {
                text = format!("({text}).clone()");
            }
            // The receiver of a loaned `self` arrives as a place in the IR and
            // as a reference natively, so the `&`/`&mut` the source never wrote
            // is synthesized here — unless the source DID write one, or the
            // argument is a `borrows` call whose value already IS one (M191:
            // `map.slot(key).is_some()` over a captured `map`, whose hoisted
            // block would otherwise borrow the reference it answers).
            let already_a_reference = self
                .program
                .entity_map
                .get(argument)
                .is_some_and(|expr| matches!(expr, Expr::Reference(_, _)))
                || self.is_a_view_call(*argument);
            // F129: the deferred copy is taken after every hoisted argument,
            // and a `&` argument that computes a value (`&mark(cell)`) is
            // settled in order with the by-value ones, ahead of it.
            let lent = matches!(conventions.get(index), Some(Receiving::Ref));
            let lends = lent && !already_a_reference;
            // B711 S2b: a key literal lent to a door's key is the literal's
            // own `thread_local!` value, never a copy of it.
            if lends && let Some(name) = self.lent_key_literal(&text) {
                rendered.push(name);
                continue;
            }
            if defers_a_copy[index]
                || ((defers_copies || borrows_a_module_cell)
                    && lent
                    && !self.runs_no_code(*argument))
            {
                let name = if defers_a_copy[index] {
                    format!("__copied{index}")
                } else {
                    format!("__borrowed{index}")
                };
                let target = if defers_a_copy[index] {
                    &mut deferred_copies
                } else {
                    &mut *prelude
                };
                let _ = write!(target, "let {name} = {text}; ");
                rendered.push(if lends { format!("&{name}") } else { name });
                continue;
            }
            // A binding that is ALREADY a `&mut` loan is reborrowed, not
            // borrowed again: `&mut counter` of a `counter: &mut Counter` is a
            // `&mut &mut Counter`, which rustc only takes from a `mut` binding —
            // and a parameter forwarding its loan (`fun forward(c: &mut
            // Counter) { step(c) }`, a `&mut self` method calling another, and
            // `[derive(Wire)]`'s `describe` handing its serializer on) was a
            // refused build. `&mut *loan` is the reborrow, and it ends where
            // the call does.
            let text = match conventions.get(index) {
                Some(Receiving::Ref) if !already_a_reference => format!("&{text}"),
                Some(Receiving::RefMut)
                    if !already_a_reference && self.names_a_mutable_loan(*argument) =>
                {
                    format!("&mut *{text}")
                }
                Some(Receiving::RefMut) if !already_a_reference => format!("&mut {text}"),
                _ => text,
            };
            if borrows_a_cell
                && matches!(conventions.get(index), None | Some(Receiving::ByValue))
                && !already_a_reference
            {
                let name = format!("__borrowed{index}");
                let _ = write!(prelude, "let {name} = {text}; ");
                rendered.push(name);
                continue;
            }
            rendered.push(text);
        }
        prelude.push_str(&deferred_copies);
        prelude.push_str(&view_borrows);
        Ok(rendered)
    }

    /// F102 (closure-captures.md Q3, RULED: refused at compile time, as F39
    /// was): a call that holds a `&mut` view of a boxed binding's cell while
    /// another of its arguments carries a closure that reaches the same
    /// binding.
    ///
    /// A `&mut` argument over a boxed binding (a `&mut self` receiver among
    /// them) holds the cell's `borrow_mut` for the call, so a closure the
    /// callee runs that READS or WRITES the binding meets it — `apply(&mut n,
    /// || { n += 1; })` and `c.bump_then(poke)` with `poke` writing `c.n` died
    /// with the runtime's reentrancy sentence, where the JS backend (whose view
    /// is a plain reference) answers the in-progress value. Safe Rust has no
    /// second path to a place under a live `&mut`, so the shape is refused by
    /// name, the span the offending touch inside the closure. The closures
    /// seen are the literals written in the other arguments and the
    /// `let`-bound closures they name (aliases followed, as F39 follows them),
    /// each walked through the closures it calls by name, and the closures a
    /// `let`-bound value holds (`Hook { run = || .. }`); a closure that
    /// arrives any other way — a parameter, a list it was pushed into — still
    /// stops at run time with the sentence.
    ///
    /// A `&` view (F49) is never refused: a call whose other arguments carry a
    /// closure that WRITES the binding hands the callee a copy, as before F49
    /// ([`Self::takes_a_cell_view`]).
    fn refuse_a_closure_beside_a_cell_view(
        &self,
        conventions: &[Receiving],
        argument_ids: &[Id],
    ) -> Result<(), Error> {
        for (index, argument) in argument_ids.iter().enumerate() {
            if !matches!(conventions.get(index), Some(Receiving::RefMut)) {
                continue;
            }
            let Some(binding) = self.boxed_place_root(*argument) else {
                continue;
            };
            let Some(touch) = self.carried_closure_touch(argument_ids, index, binding, false)
            else {
                continue;
            };
            let name = self
                .program
                .variables
                .get(&binding)
                .map(|variable| variable.name)
                .or_else(|| {
                    self.program
                        .parameters
                        .get(&binding)
                        .map(|parameter| parameter.name)
                })
                .unwrap_or("the binding");
            return Err(unsupported(
                &format!(
                    "a closure that reaches `{name}` handed to a call that holds a `&mut` view \
                     of `{name}` (natively a captured `mut` binding is a cell, the view borrows \
                     it for the whole call, and the closure's touch is a second path to it; the \
                     JS backend answers the in-progress value, and safe Rust cannot)"
                ),
                self.span_of(touch),
            ));
        }
        Ok(())
    }

    /// The boxed binding a place argument (or the place a `&`/`&mut` the
    /// source wrote names) is rooted at, through its fields, tuple slots and
    /// subscripts.
    fn boxed_place_root(&self, id: Id) -> Option<Id> {
        let place = match self.program.entity_map.get(&id) {
            Some(&Expr::Reference(operand, _)) => operand,
            _ => id,
        };
        match self.cell_spine(place)? {
            (CellRoot::Boxed(binding), _) => Some(binding),
            (CellRoot::View(_), _) => None,
        }
    }

    /// The first touch of `binding` — with `writes_only`, the first write —
    /// inside a closure that one of a call's arguments other than `index`
    /// carries ([`Self::closure_touch`]).
    fn carried_closure_touch(
        &self,
        argument_ids: &[Id],
        index: usize,
        binding: Id,
        writes_only: bool,
    ) -> Option<Id> {
        argument_ids
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .find_map(|(_, carried)| {
                self.closure_touch(*carried, binding, writes_only, &mut HashSet::new(), false)
            })
    }

    /// The first place inside a closure carried by `id` that touches
    /// `binding` — any read or write, or with `writes_only` a write alone
    /// ([`Self::writes_binding_at`]) — for F102's refusal. `inside` is whether
    /// the walk is already in a closure's body: outside one, only closure
    /// literals and the closures `let`-bound names hold are entered, since an
    /// argument's other reads are evaluated before the view is taken.
    fn closure_touch(
        &self,
        id: Id,
        binding: Id,
        writes_only: bool,
        visited: &mut HashSet<Id>,
        inside: bool,
    ) -> Option<Id> {
        if !visited.insert(id) {
            return None;
        }
        match self.program.entity_map.get(&id)? {
            Expr::Closure(closure_id) => {
                let body = self.program.closures.get(closure_id)?.return_;
                return self.closure_touch(body, binding, writes_only, visited, true);
            }
            &Expr::Local(named) => {
                if inside && named == binding && !writes_only {
                    return Some(id);
                }
                // A `let` hands on what its initializer built: a closure, or
                // a value holding closures (`Hook { run = || .. }`). The
                // initializer itself ran before the call, so only the
                // closures in it are entered.
                let initial = self
                    .program
                    .variables
                    .get(&named)
                    .and_then(|variable| variable.initial)?;
                return self.closure_touch(initial, binding, writes_only, visited, false);
            }
            Expr::Parameter(named) if inside && *named == binding && !writes_only => {
                return Some(id);
            }
            &Expr::Variable(declared) if inside => {
                let initial = self.program.variables.get(&declared)?.initial?;
                return self.closure_touch(initial, binding, writes_only, visited, inside);
            }
            _ => {}
        }
        if inside && writes_only && self.writes_binding_at(id, binding) {
            return Some(id);
        }
        self.children_of(id)
            .into_iter()
            .find_map(|child| self.closure_touch(child, binding, writes_only, visited, inside))
    }

    /// Whether the expression `id` itself WRITES a place rooted at `binding`:
    /// an assignment to it, a `&mut` of it the source wrote, a `&mut`
    /// argument (a `&mut self` receiver among them) or a mutating intrinsic's
    /// receiver over it. A call whose conventions cannot be read is taken as
    /// writing what it is handed, which can only refuse.
    fn writes_binding_at(&self, id: Id, binding: Id) -> bool {
        let rooted = |place: Id| {
            let place = match self.program.entity_map.get(&place) {
                Some(&Expr::Reference(operand, _)) => operand,
                _ => place,
            };
            matches!(self.cell_spine(place), Some((CellRoot::Boxed(root), _)) if root == binding)
        };
        match self.program.entity_map.get(&id) {
            Some(&Expr::Assignment(target, _)) => rooted(target),
            Some(&Expr::Reference(operand, true)) => rooted(operand),
            Some(Expr::Call(call_id)) => {
                let Some(call) = self.program.function_calls.get(call_id) else {
                    return false;
                };
                let target = match self.program.entity_map.get(&call.subject_id) {
                    Some(Expr::Local(target)) => Some(*target),
                    _ => None,
                };
                if let Some(intrinsic) =
                    target.and_then(|target| self.program.intrinsics.get(&target))
                {
                    let mutating = mutates_its_receiver(*intrinsic)
                        || matches!(
                            intrinsic,
                            Intrinsic::ListPush | Intrinsic::OptionTake | Intrinsic::OptionReplace
                        );
                    return mutating
                        && call
                            .argument_ids
                            .first()
                            .is_some_and(|receiver| rooted(*receiver));
                }
                let declared = target.and_then(|target| self.program.functions.get(&target));
                call.argument_ids
                    .iter()
                    .enumerate()
                    .any(|(index, argument)| {
                        if !rooted(*argument) {
                            return false;
                        }
                        let Some(function) = declared else {
                            return true;
                        };
                        function
                            .parameters
                            .get(index)
                            .and_then(|parameter| self.program.parameters.get(parameter))
                            .is_none_or(|parameter| {
                                self.receiving_form(parameter) == Receiving::RefMut
                            })
                    })
            }
            _ => false,
        }
    }

    /// F99: whether `id` is a call to a function whose return carries a
    /// SHARED view in its payload (`Option<&T>`, `Arena::get`).
    fn hands_back_a_shared_payload_view(&self, id: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&id) else {
            return false;
        };
        let Some(call) = self.program.function_calls.get(call_id) else {
            return false;
        };
        let Some(Expr::Local(target)) = self.program.entity_map.get(&call.subject_id) else {
            return false;
        };
        self.program
            .functions
            .get(target)
            .is_some_and(|function| self.payload_view_of(function) == Some(false))
    }

    /// Whether a call to `target` may take its `&` arguments over boxed
    /// bindings as cell VIEWS (F49): the borrow must end when the call
    /// returns, so the callee hands back an owned value — no view, no
    /// projection of one (`borrows`) — and answers it now, not as a future
    /// that would carry the borrow past the call's block.
    fn views_its_arguments(&self, target: Id, callee_bits: &[Id]) -> bool {
        callee_bits.is_empty()
            && !self.program.async_functions.contains(&target)
            && !self.program.async_values.contains(&target)
            && self.program.functions.get(&target).is_some_and(|function| {
                !function.is_async
                    && function.borrows.is_empty()
                    && !function.returns_view
                    && !function.returns_mut_view
            })
    }

    /// F123: whether a call to `target` is one of std's keyed LOOKUPS —
    /// `HashSet::contains`, `HashMap::get`, `HashMap::contains_key` — over a
    /// key whose `hash` runs no user code, so nothing the call runs can reach
    /// a cell through another handle while the receiver is borrowed (F39's
    /// runtime half). Their bodies run `key.hash()` and the table's own
    /// lookup, nothing else; the key is a by-value argument evaluated before
    /// the borrow is taken.
    fn std_lookup_runs_no_user_code(&mut self, target: Id, argument_ids: &[Id]) -> bool {
        let Some(function) = self.program.functions.get(&target) else {
            return false;
        };
        if !matches!(function.name, "contains" | "get" | "contains_key") {
            return false;
        }
        let in_std = |id: Id| {
            self.program
                .source_of(id)
                .is_some_and(|source| self.program.std_sources.contains(&source))
        };
        if !in_std(target) {
            return false;
        }
        let owner = function.parameters.first().and_then(|receiver| {
            let parameter = self.program.parameters.get(receiver)?;
            if parameter.name != "self" {
                return None;
            }
            match self.resolve(parameter.type_id)? {
                Type::Struct(struct_id, _) => self.program.structs.get(struct_id),
                _ => None,
            }
        });
        let Some(owner) = owner else {
            return false;
        };
        let (owner_id, owner_name) = (owner.id, owner.name);
        let curated = matches!(
            (owner_name, function.name),
            ("HashSet", "contains") | ("HashMap", "get" | "contains_key")
        );
        if !curated || !in_std(owner_id) || argument_ids.len() != 2 {
            return false;
        }
        // The key's type is the receiver's first argument (`HashSet<T>`'s
        // `T`, `HashMap<K, V>`'s `K`): a literal key records none of its own.
        let key = self
            .settled_value_type(argument_ids[0])
            .and_then(|receiver| match self.resolve(receiver) {
                Some(Type::Struct(_, arguments)) => arguments.first().copied(),
                _ => None,
            });
        key.is_some_and(|key| self.hashes_without_user_code(key))
    }

    /// F123: whether a key of `type_id` hashes by std's impls alone — a
    /// scalar, `str`, `BigInt`, `bool`, or a tuple, fixed array or `List` of
    /// those. A user type (whose `Hashable` may be written, and may write a
    /// cell) is not, nor (for now) any other std type.
    fn hashes_without_user_code(&self, type_id: TypeId) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        match self.resolve(type_id) {
            Some(Type::Struct(struct_id, arguments)) => {
                let arguments = arguments.clone();
                self.program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| {
                        declaration.external
                            && match declaration.name {
                                "BigInt" => true,
                                "List" => arguments
                                    .iter()
                                    .all(|argument| self.hashes_without_user_code(*argument)),
                                name => scalar_type(name).is_some(),
                            }
                    })
            }
            Some(Type::Enum(enum_id, _)) => self.program.bool_enum_id == Some(*enum_id),
            Some(Type::Tuple(elements, _)) => {
                let elements = elements.clone();
                elements
                    .iter()
                    .all(|element| self.hashes_without_user_code(*element))
            }
            Some(Type::Array(element, _)) => self.hashes_without_user_code(*element),
            _ => false,
        }
    }

    /// Whether `id` (or the place a `&` the source wrote names) is a place
    /// over a BOXED binding whose value is not `Copy` — what a `&` position
    /// reads through the cell instead of copying out (F49). A `Copy` value
    /// costs nothing to copy, and is left as it was.
    fn is_a_cell_view_place(&self, id: Id) -> bool {
        let place = match self.program.entity_map.get(&id) {
            Some(&Expr::Reference(operand, false)) => operand,
            _ => id,
        };
        !self.is_natively_copy(place) && self.boxed_place_root(place).is_some()
    }

    /// [`Self::is_a_cell_view_place`] widened to a spine over a `Shared` VIEW
    /// call (F114) — the receiver a reading intrinsic reads through the cell
    /// instead of copying out.
    fn is_a_cell_read_place(&self, id: Id) -> bool {
        let place = match self.program.entity_map.get(&id) {
            Some(&Expr::Reference(operand, false)) => operand,
            _ => id,
        };
        !self.is_natively_copy(place) && self.cell_spine(place).is_some()
    }

    /// F129: whether the argument at `index` is a copy out of a captured
    /// `mut` binding's cell that the call takes LAST — after every other
    /// argument has been settled — rather than where it stands.
    ///
    /// A spine over a boxed binding (`log.lines`, the binding itself) is
    /// natively a copy out of the cell's scoped borrow (F62, F103), and the
    /// copy had been taken in argument order: a LATER argument that wrote the
    /// binding in place (`words.measured(more())`, `more` pushing into
    /// `words.items`) was not seen by the callee, where the JS backend —
    /// whose argument is the binding's object itself — printed the written
    /// answer. Taking the copy after the later arguments is the order spec
    /// §6.9's native note gives a view of the binding.
    ///
    /// A spine through a `Shared` view is NOT deferred (F135, R-a door (1)):
    /// it is a `read()`, which copies where it is evaluated (spec §6.7), and
    /// the JS backend copies such an argument when a later one writes the
    /// cell (the analyzer's `clone_sites`).
    ///
    /// The copy waits only where the wait is the JS answer and changes no
    /// other: the value is one JS hands on BY REFERENCE (a struct, a `List`,
    /// a map, a set, a fixed array, a trait object — a scalar, `str`, `bool`,
    /// an enum or a tuple is read where it stands there too), the JS backend
    /// takes no copy of it at the call (`clone_sites`), a later argument runs
    /// code, and every other argument that runs code can be settled ahead of
    /// it in its own order: a by-value one, a `&` one that computes its value,
    /// or a view. Each subscript index must run no code, so deferring the
    /// read moves nothing but the copy itself.
    fn defers_its_cell_copy(
        &self,
        conventions: &[Receiving],
        argument_ids: &[Id],
        takes_a_view: &[bool],
        index: usize,
    ) -> bool {
        let argument = argument_ids[index];
        let by_value = matches!(conventions.get(index), None | Some(Receiving::ByValue));
        if takes_a_view[index]
            || !(by_value || matches!(conventions.get(index), Some(Receiving::Ref)))
        {
            return false;
        }
        let place = match self.program.entity_map.get(&argument) {
            Some(&Expr::Reference(operand, false)) => operand,
            _ => argument,
        };
        // F143: a spine over a MODULE-LEVEL `mut` binding is a copy out of its
        // `thread_local!` cell, and any call a later argument makes can reach
        // the binding — so it waits as a captured binding's copy does. It is
        // never a view (`takes_a_cell_view`): a callee reaching the binding
        // would meet the borrow.
        let (module_root, subscripts_run_code) = match self.cell_spine(place) {
            // F135 (R-a, door (1)): a spine through a `Shared` view is a
            // `read()`, which COPIES where it is evaluated (spec §6.7) — on
            // JS too, which copies such an argument when a later one writes
            // the cell (the analyzer's `clone_sites`) — so it is read where
            // it stands.
            Some((CellRoot::View(_), _)) => return false,
            Some((CellRoot::Boxed(_), steps)) => (
                false,
                steps.iter().any(|step| {
                    matches!(step, Step::Index(_, subscript) | Step::Key(subscript)
                        if !self.runs_no_code(*subscript))
                }),
            ),
            None => match self.module_place_subscripts_run_code(place) {
                Some(subscripts_run_code) => (true, subscripts_run_code),
                None => return false,
            },
        };
        // A `&` of a scalar place (a number, `bool`, `str`) is a `(base, key)`
        // pair on JS, read through when the callee reads it — after the later
        // arguments, as spec §6.9's view of the binding is — so it waits as an
        // aggregate does. (A `&` of an enum or a tuple is the value JS held
        // when it was evaluated, as natively — save over a module-level
        // binding, whose `&` the JS backend reads after the later arguments
        // whatever its type, F143.)
        let read_late_on_js = (!by_value && module_root)
            || self.type_of(place).is_some_and(|type_id| {
                self.aliases_on_the_js_backend(type_id)
                    || (!by_value && self.views_as_a_pair_on_the_js_backend(type_id))
            });
        if subscripts_run_code
            || !read_late_on_js
            || (by_value && self.copy_applies(self.program.clone_sites.get(&argument)))
        {
            return false;
        }
        let a_later_argument_runs_code = argument_ids
            .iter()
            .skip(index + 1)
            .any(|later| !self.runs_no_code(*later));
        a_later_argument_runs_code
            && argument_ids.iter().enumerate().all(|(other, other_id)| {
                other == index
                    || takes_a_view.get(other).copied().unwrap_or(false)
                    || self.runs_no_code(*other_id)
                    || match conventions.get(other) {
                        None | Some(Receiving::ByValue) => true,
                        Some(Receiving::Ref) => self.computes_a_value(*other_id),
                        Some(Receiving::RefMut) => false,
                    }
            })
    }

    /// F143: whether `place` is a spine — fields, tuple slots, subscripts —
    /// over a module-level `mut` binding (a `thread_local!` cell, F30), and
    /// then whether any of its subscripts runs code. `None` for any other
    /// place.
    fn module_place_subscripts_run_code(&self, place: Id) -> Option<bool> {
        let mut subscripts_run_code = false;
        let mut current = place;
        loop {
            match *self.program.entity_map.get(&current)? {
                Expr::Field(subject, _, _) | Expr::TupleIndex(subject, _, _) => current = subject,
                Expr::Index(subject, subscript) => {
                    subscripts_run_code |= !self.runs_no_code(subscript);
                    current = subject;
                }
                Expr::Local(binding)
                    if self.module_bindings.contains(&binding)
                        && self
                            .program
                            .variables
                            .get(&binding)
                            .is_some_and(|variable| variable.mutable) =>
                {
                    return Some(subscripts_run_code);
                }
                _ => return None,
            }
        }
    }

    /// F129: whether the JS backend hands a value of `type_id` on BY REFERENCE
    /// — an object a later write in place shows through — rather than as a
    /// value read where it stands: a struct other than a scalar, `str`,
    /// `BigInt` or a `Shared` handle (whose cell is the same either way), a
    /// fixed array and a trait object. An enum (`bool` among them) and a
    /// tuple (flattened into its slots) are read where they stand.
    fn aliases_on_the_js_backend(&self, type_id: TypeId) -> bool {
        match self.resolve(type_id) {
            Some(Type::Struct(struct_id, _)) => {
                self.program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| {
                        !(declaration.external
                            && (scalar_type(declaration.name).is_some()
                                || matches!(declaration.name, "BigInt" | "Shared")))
                    })
            }
            Some(Type::Array(..) | Type::Dyn(..)) => true,
            _ => false,
        }
    }

    /// Whether the JS backend's `&` of a place of `type_id` is a `(base, key)`
    /// PAIR over the place, read through when it is read — the scalar
    /// primitives (`SCALAR_PRIMITIVE_NAMES`, `str` among them) and `bool`,
    /// the transformer's `resolves_to_scalar_view_pointee`.
    fn views_as_a_pair_on_the_js_backend(&self, type_id: TypeId) -> bool {
        match self.resolve(type_id) {
            Some(Type::Struct(struct_id, _)) => {
                self.program
                    .structs
                    .get(struct_id)
                    .is_some_and(|declaration| {
                        vilan_core::type_::SCALAR_PRIMITIVE_NAMES.contains(&declaration.name)
                    })
            }
            Some(Type::Enum(enum_id, _)) => self.program.bool_enum_id == Some(*enum_id),
            _ => false,
        }
    }

    /// F129: whether evaluating `id` runs no code that could write anything —
    /// a literal, a binding read, a closure being made (its body runs later),
    /// and the fields, slots, subscripts, references and aggregates of those.
    /// A call, an operator (an impl may be the user's) or any compound
    /// expression may.
    fn runs_no_code(&self, id: Id) -> bool {
        let Some(_guard) = vilan_core::util::RecursionGuard::enter() else {
            return false;
        };
        match self.program.entity_map.get(&id) {
            Some(
                Expr::Bool(_)
                | Expr::Number(..)
                | Expr::String(_)
                | Expr::MultilineString(_)
                | Expr::Null
                | Expr::Void
                | Expr::Local(_)
                | Expr::Parameter(_)
                | Expr::Closure(_)
                | Expr::Function(_)
                | Expr::LengthValue(_),
            ) => true,
            Some(
                &Expr::Field(subject, _, _)
                | &Expr::TupleIndex(subject, _, _)
                | &Expr::Reference(subject, _)
                | &Expr::Dereference(subject)
                | &Expr::Ascribe(subject),
            ) => self.runs_no_code(subject),
            Some(&Expr::Index(subject, subscript)) => {
                self.runs_no_code(subject) && self.runs_no_code(subscript)
            }
            Some(Expr::List(elements) | Expr::Tuple(elements)) => {
                elements.iter().all(|element| self.runs_no_code(*element))
            }
            Some(Expr::StructInitializer(_, fields)) => {
                fields.values().all(|field| self.runs_no_code(*field))
            }
            _ => false,
        }
    }

    /// F129: whether a `&` argument COMPUTES its value rather than naming a
    /// place — a call, an operator, a block, or a `&` written over one — so
    /// settling it in a `let` ahead of the call and lending the `let` is the
    /// same argument (a `let` of a written `&temporary` keeps the temporary
    /// alive with it).
    fn computes_a_value(&self, id: Id) -> bool {
        if let Some(&Expr::Reference(operand, false)) = self.program.entity_map.get(&id) {
            return self.computes_a_value(operand);
        }
        !self.is_a_view_call(id)
            && !matches!(
                self.program.entity_map.get(&id),
                Some(
                    Expr::Local(_)
                        | Expr::Parameter(_)
                        | Expr::Variable(_)
                        | Expr::Field(..)
                        | Expr::TupleIndex(..)
                        | Expr::Index(..)
                        | Expr::Dereference(_)
                        | Expr::Reference(..)
                ) | None
            )
    }

    /// Whether the `&` argument at `index` is taken as a VIEW of its boxed
    /// binding's cell (F49): it is a cell view place, and no other argument
    /// carries a closure that WRITES the binding — that write would meet the
    /// view's borrow, so the callee is handed a copy taken at the call, which
    /// is what every `&` argument over a boxed binding was handed before.
    fn takes_a_cell_view(&self, argument_ids: &[Id], index: usize, argument: Id) -> bool {
        self.is_a_cell_view_place(argument)
            && self.boxed_place_root(argument).is_some_and(|binding| {
                self.carried_closure_touch(argument_ids, index, binding, true)
                    .is_none()
            })
    }

    /// The type a call's argument is rendered at: its parameter's declared
    /// type under the CALL's substitution.
    ///
    /// [`Self::concrete`] resolves the head only, so a closure parameter `f:
    /// |T| U` of `apply<T, U>` stayed `|T| U` — the CALLEE's generics, which
    /// the caller's body cannot resolve — and a literal handed there without a
    /// written return (`apply(4, |k| Maybe::Just(k * 10))`) had no closed
    /// return to build its constructor at, and was refused as instantiated at
    /// `any` (F85). The whole type is rebuilt under the call's bindings
    /// ([`Self::substituted`]) and taken when that closes it — the position the
    /// call already resolved. An open rebuild says no more than the head did,
    /// so the head stands there.
    fn argument_position(
        &mut self,
        declared: TypeId,
        callee_substitution: Option<&HashMap<TypeId, TypeId>>,
    ) -> TypeId {
        let Some(callee) = callee_substitution else {
            return self.concrete(declared);
        };
        let saved = self.enter_substitution(callee.clone().into_iter().collect());
        let head = self.concrete(declared);
        self.current_substitution = saved;
        let entries = self.resolved_entries(callee);
        let rebuilt = self.substituted(declared, &entries);
        if rebuilt != declared && self.is_grounded(rebuilt) {
            return rebuilt;
        }
        head
    }

    /// The other direction of [`Self::call_arguments_adapting`]'s surplus rule:
    /// a call that threads FEWER context arguments than the callee's instance
    /// declares.
    ///
    /// The context pass mints a hidden parameter per FUNCTION and threads it
    /// at a call only from a caller that holds the value, so a caller with no
    /// owner threads nothing to a function some other binding of which reads
    /// one — `blanket-impl.vl`'s `main` calls `badge("static")`, and the
    /// checker accepts it because the call's own binding selects an impl that
    /// reads nothing (B737's per-entry resolution). JavaScript passes
    /// `undefined` for the gap. Natively the INSTANCE that call reaches
    /// declares only the hidden parameters its body names (F168,
    /// [`Self::instance_declares`]), so a gap at a parameter it does not
    /// declare is no gap. A gap at one it DOES declare has no value to stand
    /// in — there is no `Owner` to invent — and is refused by name.
    fn refuse_unthreaded_context(
        &mut self,
        target: Id,
        instance: &str,
        argument_ids: &[Id],
        span: Span,
    ) -> Result<(), Error> {
        let Some(function) = self.program.functions.get(&target) else {
            return Ok(());
        };
        let name = function.name;
        let missing: Vec<Id> = function
            .parameters
            .iter()
            .skip(argument_ids.len())
            .copied()
            .collect();
        let mut unthreaded = false;
        for parameter in missing {
            if self
                .program
                .context_hidden_parameters
                .contains_key(&parameter)
                && self.instance_declares(Some(instance), parameter)
            {
                unthreaded = true;
            }
        }
        if unthreaded {
            return Err(unsupported(
                &format!(
                    "a call to `{name}` that threads fewer context arguments than its instance \
                     declares (the JS backend passes `undefined` for the missing one)"
                ),
                span,
            ));
        }
        Ok(())
    }

    /// A rendered call, wrapped in the block its argument prelude needs (F30).
    fn with_argument_prelude(prelude: String, rendered: String) -> String {
        if prelude.is_empty() {
            return rendered;
        }
        format!("{{ {prelude}{rendered} }}")
    }

    /// Every argument as a VALUE — a closure call and a variant constructor,
    /// both of which consume what they are handed.
    ///
    /// Neither has a `clone_sites` decision behind it (F20): rule 1's marking is
    /// made against a NAMED callee's parameter modes, and a closure's parameter
    /// has none recorded — so a read of a binding handed to one was a move, and
    /// `Context::run(fresh, body)` lowers to exactly that (`body(fresh)`, with
    /// `fresh` read again by the two statements after it). A consumed argument
    /// that reads a place copies, which is what rule 1 says a value read into a
    /// call or an aggregate does anyway.
    /// A `[track_caller]` lowering's location (debugging.md S0): the argument
    /// at `position` the pass appended — the site, or the forwarded caller —
    /// and, for a call the pass did not reach, the site of `anchor` itself.
    fn caller_location_argument(
        &mut self,
        argument_ids: &[Id],
        position: usize,
        anchor: Id,
        depth: usize,
    ) -> Result<String, Error> {
        match argument_ids.get(position) {
            Some(argument) => self.expression(*argument, depth),
            None => Ok(format!(
                "vilan_rt::Location({})",
                rust_literal(&self.program.site_location(anchor))
            )),
        }
    }

    /// The location a checked subscript's bounds panic reports: its own site,
    /// or — inside a `[track_caller]` function's own body — the caller's.
    fn subscript_location(&mut self, index_id: Id, depth: usize) -> Result<String, Error> {
        match self
            .program
            .index_location_arguments
            .get(&index_id)
            .copied()
        {
            Some(argument) => self.expression(argument, depth),
            None => Ok(format!(
                "vilan_rt::Location({})",
                rust_literal(&self.program.site_location(index_id))
            )),
        }
    }

    fn value_arguments(&mut self, argument_ids: &[Id], depth: usize) -> Result<Vec<String>, Error> {
        let mut rendered = Vec::new();
        for argument in argument_ids {
            rendered.push(self.consumed_value_of(*argument, depth)?);
        }
        Ok(rendered)
    }

    /// A call that hands a closure LITERAL a `&mut` view (a parameter whose
    /// closure type writes `|&mut T| ..`) while that closure reads the call's
    /// RECEIVER place again — `SignalCell::update(|&mut list| { ..
    /// todos.get() .. })` over `todos`. On the JS backend the read sees the
    /// in-progress value, because the view and the cell are one object;
    /// natively the view is a live `RefMut` of the cell and the read a second
    /// borrow of it, which safe Rust answers with a panic. So the shape is
    /// refused by name at compile time — the span is the offending read.
    ///
    /// The test is the receiver's exact place (its binding and field path): a
    /// read of a DIFFERENT field of the same `self` is not the cell and is left
    /// alone, which is what kolt's store writes.
    ///
    /// F39: both places are compared after following ALIASES — a `let` whose
    /// initializer is itself a place (`let t2 = todos;`, `let cell =
    /// store.messages;`) names the same cells as that place, because copying a
    /// value that holds a `Shared` copies the handle (spec §6.9). So
    /// `let t2 = todos; todos.update(|..| t2.get())` is refused too, and so is
    /// the reverse, `t2.update(|..| todos.get())`. What no static walk can see
    /// — an alias that arrives through a PARAMETER (`fun f(a: SignalCell<..>,
    /// b: SignalCell<..>)` called as `f(x, x)`) — still stops at run time, now
    /// with the runtime's own sentence rather than Rust's `BorrowMutError`.
    fn reentrant_view_read(
        &self,
        declared: &[vilan_core::analyzer::Parameter<'src>],
        argument_ids: &[Id],
    ) -> Option<Span> {
        let receiver = self.canonical_place(self.place_spine(*argument_ids.first()?)?);
        for (index, parameter) in declared.iter().enumerate() {
            let writes_a_view = self.type_entry(&parameter.type_id).is_some_and(|type_| {
                self.program
                    .closure_parameter_views(type_)
                    .contains(&Some(true))
            });
            if !writes_a_view {
                continue;
            }
            let Some(&argument) = argument_ids.get(index) else {
                continue;
            };
            let Some(Expr::Closure(closure_id)) = self.program.entity_map.get(&argument) else {
                continue;
            };
            let Some(closure) = self.program.closures.get(closure_id) else {
                continue;
            };
            let mut pending = vec![closure.return_];
            let mut visited = HashSet::new();
            while let Some(expr_id) = pending.pop() {
                if !visited.insert(expr_id) {
                    continue;
                }
                if self
                    .place_spine(expr_id)
                    .map(|place| self.canonical_place(place))
                    .as_ref()
                    == Some(&receiver)
                {
                    return Some(self.span_of(expr_id));
                }
                pending.extend(self.children_of(expr_id));
            }
        }
        None
    }

    /// A place with every ALIAS followed back to the binding it copies (F39):
    /// `t2.a` where `let t2 = todos.b;` is `todos.b.a`. A `let` whose
    /// initializer is a place is an alias of it — for the cells inside, which is
    /// what a reentrant read is about, since copying a value holding a `Shared`
    /// copies the handle. A `mut` binding is followed too: its later
    /// reassignment could break the alias, so following it can only refuse a
    /// program the JS backend would answer, never admit one that panics.
    fn canonical_place(&self, place: (Id, Vec<usize>)) -> (Id, Vec<usize>) {
        let (mut binding, mut path) = place;
        let mut seen = HashSet::new();
        while seen.insert(binding) {
            let Some(initial) = self
                .program
                .variables
                .get(&binding)
                .and_then(|variable| variable.initial)
            else {
                break;
            };
            let Some((aliased, prefix)) = self.place_spine(initial) else {
                break;
            };
            let mut joined = prefix;
            joined.extend(path);
            binding = aliased;
            path = joined;
        }
        (binding, path)
    }

    /// A place as its binding and the field indices from it — `self.a.b` is
    /// `(self, [a, b])` — or `None` for anything that is not a place.
    fn place_spine(&self, id: Id) -> Option<(Id, Vec<usize>)> {
        let _guard = vilan_core::util::RecursionGuard::enter()?;
        match self.program.entity_map.get(&id)? {
            Expr::Local(binding) | Expr::Parameter(binding) => Some((*binding, Vec::new())),
            &Expr::Field(subject, _, index) => {
                let (binding, mut path) = self.place_spine(subject)?;
                path.push(index);
                Some((binding, path))
            }
            // B711 S1b: a subscript through a key LITERAL is its field chain,
            // so it is the field spine its steps spell. A key held in a value
            // names no field the emitter can see, as a list element names none.
            &Expr::Index(subject, index) if self.program.key_subscripts.contains(&id) => {
                let steps = self.key_literal_steps(index)?;
                let (binding, mut path) = self.place_spine(subject)?;
                path.extend(
                    steps
                        .iter()
                        .filter_map(|step| step.field())
                        .map(|(_, position)| position),
                );
                Some((binding, path))
            }
            _ => None,
        }
    }

    /// [`Self::place_spine`] through TUPLE ELEMENTS too — F37's field-liveness
    /// spine (M109). A tuple element is a field by position: its FLAT offset
    /// names it uniquely among its siblings (each element owns a disjoint
    /// offset range), and a nested element extends the path one level down,
    /// so a prefix is still exactly "contains". Kept apart from `place_spine`,
    /// whose other readers (loaned arguments, receivers, aliasing) answer for
    /// fields alone.
    fn liveness_spine(&self, id: Id) -> Option<(Id, Vec<usize>)> {
        let _guard = vilan_core::util::RecursionGuard::enter()?;
        match *self.program.entity_map.get(&id)? {
            Expr::TupleIndex(subject, offset, _) => {
                let (binding, mut path) = self.liveness_spine(subject)?;
                path.push(offset);
                Some((binding, path))
            }
            Expr::Field(subject, _, index) => {
                let (binding, mut path) = self.liveness_spine(subject)?;
                path.push(index);
                Some((binding, path))
            }
            _ => self.place_spine(id),
        }
    }

    /// Whether the expression `id` reads `binding` anywhere inside it.
    fn reads_binding(&self, id: Id, binding: Id) -> bool {
        let mut pending = vec![id];
        let mut visited = HashSet::new();
        while let Some(expr_id) = pending.pop() {
            if !visited.insert(expr_id) {
                continue;
            }
            if matches!(
                self.program.entity_map.get(&expr_id),
                Some(Expr::Local(read) | Expr::Parameter(read)) if *read == binding
            ) {
                return true;
            }
            pending.extend(self.children_of(expr_id));
        }
        false
    }

    /// The arguments of a call through a closure VALUE, against the closure
    /// type's own parameters: a value parameter consumes its argument
    /// ([`Self::value_arguments`]'s rule), and a parameter the type WROTE as a
    /// view (`sync |&mut T| void`, recorded by the analyzer beside the type)
    /// takes a PLACE — `SignalCell::update`'s `mutate(self.value.write())`
    /// hands the cell's own storage to the closure, which is the whole of what
    /// `update` is for. A place that is already a `&mut` loan is reborrowed;
    /// anything else is borrowed and reaches the parameter through Rust's deref
    /// coercion (a cell's `RefMut` guard included).
    fn closure_call_arguments(
        &mut self,
        callee_type: Option<TypeId>,
        argument_ids: &[Id],
        depth: usize,
        mut prelude: Option<&mut String>,
    ) -> Result<Vec<String>, Error> {
        let callee = callee_type
            .map(|type_id| self.concrete(type_id))
            .and_then(|type_id| self.type_entry(&type_id))
            .cloned();
        let views = match &callee {
            // F119: a binding of a function ITEM's own type (`let b = bump;`)
            // calls the item's closure, whose parameters take the item's
            // receiving forms ([`Self::function_item_type`]).
            Some(Type::Function(function_id)) => self
                .program
                .functions
                .get(function_id)
                .map(|function| function.parameters.clone())
                .unwrap_or_default()
                .iter()
                .map(|parameter| {
                    let parameter = self.program.parameters.get(parameter)?.clone();
                    match self.receiving_form(&parameter) {
                        Receiving::RefMut => Some(true),
                        Receiving::Ref => Some(false),
                        Receiving::ByValue => None,
                    }
                })
                .collect(),
            Some(type_) => self.program.closure_parameter_views(type_),
            None => Vec::new(),
        };
        // Each argument is rendered against ITS parameter's type, never the
        // expectation around the call: `let x = half(3)` with `half: |i32|
        // f64` emitted `half(3.0f64)` — the literal took the call's `f64`
        // result type — and rustc refused it.
        let parameter_types: Vec<TypeId> = match &callee {
            Some(Type::Closure(parameters, _, _, _)) => parameters.clone(),
            _ => Vec::new(),
        };
        // F?1 (Order 53, F129's order through a closure VALUE): a copy out of a
        // captured binding's cell that a later argument may write is taken
        // after the other arguments, as a named callee's is — the JS argument
        // is the binding's object itself, so `check(items, push())` (`push`
        // pushing into `items`) printed the pushed list on JS and the copy
        // taken before the push natively. The arguments that run code are
        // settled in order ahead of it.
        let conventions: Vec<Receiving> = (0..argument_ids.len())
            .map(|index| match views.get(index).copied().flatten() {
                Some(true) => Receiving::RefMut,
                Some(false) => Receiving::Ref,
                None => Receiving::ByValue,
            })
            .collect();
        let no_views = vec![false; argument_ids.len()];
        let defers_a_copy: Vec<bool> = (0..argument_ids.len())
            .map(|index| {
                prelude.is_some()
                    && self.defers_its_cell_copy(&conventions, argument_ids, &no_views, index)
            })
            .collect();
        let defers_copies = defers_a_copy.contains(&true);
        let mut deferred_copies = String::new();
        let mut rendered = Vec::new();
        for (index, argument) in argument_ids.iter().enumerate() {
            let already_a_reference = matches!(
                self.program.entity_map.get(argument),
                Some(Expr::Reference(_, _))
            );
            let saved_expected =
                std::mem::replace(&mut self.expected_type, parameter_types.get(index).copied());
            let text = match views.get(index).copied().flatten() {
                Some(_) if already_a_reference => self.expression(*argument, depth),
                Some(true) => match self.mutable_place(*argument, depth) {
                    Ok(place) if self.names_a_mutable_loan(*argument) => {
                        Ok(format!("&mut *{place}"))
                    }
                    Ok(place) => Ok(format!("&mut {place}")),
                    Err(error) => Err(error),
                },
                Some(false) => self
                    .expression(*argument, depth)
                    .map(|text| format!("&{text}")),
                None => self.consumed_value_of(*argument, depth),
            };
            self.expected_type = saved_expected;
            let text = text?;
            if defers_a_copy[index] {
                let name = format!("__copied{index}");
                let _ = write!(deferred_copies, "let {name} = {text}; ");
                rendered.push(name);
            } else if let Some(prelude) = prelude.as_deref_mut()
                && defers_copies
                && conventions[index] != Receiving::RefMut
                && !self.runs_no_code(*argument)
            {
                let name = format!("__borrowed{index}");
                let _ = write!(prelude, "let {name} = {text}; ");
                rendered.push(name);
            } else {
                rendered.push(text);
            }
        }
        if let Some(prelude) = prelude {
            prelude.push_str(&deferred_copies);
        }
        Ok(rendered)
    }

    /// [`Self::value_of`], plus rule 1's copy for a plain read of a place that
    /// the position CONSUMES. See [`Self::value_arguments`].
    fn consumed_value_of(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        let rendered = self.value_of(id, depth)?;
        Ok(self.copy_a_consumed_place_read(id, rendered))
    }

    /// Whether `id` is a module-level binding read by value — rendered
    /// `cell.get()`, a copy already — or a field or tuple slot spine over one.
    fn reads_a_module_binding_copy(&self, id: Id) -> bool {
        let mut current = id;
        loop {
            match self.program.entity_map.get(&current) {
                Some(&Expr::Field(subject, _, _)) | Some(&Expr::TupleIndex(subject, _, _)) => {
                    current = subject;
                }
                Some(Expr::Local(binding)) => return self.module_bindings.contains(binding),
                _ => return false,
            }
        }
    }

    /// Rule 1's copy at a position that CONSUMES its value, for the reads
    /// `clone_sites` deliberately elides (F20).
    ///
    /// The analyzer's last-use elision is correct for the JS backend and not
    /// transferable: `turn(body)` in `std::reactive` writes `drain(fresh)` and
    /// then `fresh.settled.write() = true`, and the elision is sound there
    /// because a copy of a `Turn` shares the very `Shared` cell the next line
    /// reads — so nothing can observe whether the copy happened. Natively the
    /// elided copy is a MOVE and the next line is a borrow after it. The copy is
    /// what rule 1 says the read means, so taking it always is the conservative
    /// direction; the elision is an optimisation this backend cannot take
    /// without a liveness pass of its own (a candidate item, C15's neighbour).
    ///
    /// Two shapes are skipped: a read already copied, and a binding that holds a
    /// VIEW — `(&mut T).clone()` derefs rather than copies.
    fn copy_a_consumed_place_read(&mut self, id: Id, rendered: String) -> String {
        // B721: a value converted into an `any` position is built fresh by
        // the conversion, which already took the copy its place read owed.
        if rendered.ends_with(".clone()") || rendered.starts_with("{ let __any_") {
            return rendered;
        }
        // A read out of a cell — a spine through a `Shared` view or over a
        // boxed binding, or the boxed binding itself — is a copy already
        // (F62, F103); a second one copied it twice.
        if self.reads_through_a_shared_view(id) || self.boxed_root(id).is_some() {
            return rendered;
        }
        // native-54's N?3: so is a read of a MODULE-LEVEL binding — `cell.get()`
        // out of its `thread_local!` — and a field or tuple slot of one, moved
        // out of that owned copy. (An element is not: moving out of a `Vec`
        // temporary's element is refused, E0507, so it keeps its copy.)
        if self.reads_a_module_binding_copy(id) {
            return rendered;
        }
        let reads_a_place = match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => {
                let binding = *binding;
                (self.program.variables.contains_key(&binding)
                    || self.program.parameters.contains_key(&binding))
                    && !self.binding_holds_a_view(binding)
            }
            // An INDEX read is a place read too — `xs[i]` names storage, and a
            // consumed read of it is rule 1's copy. On the JS backend the
            // element is read out of the array and nothing moves, so
            // `clone_sites` marks nothing; natively `xs[i]` handed to a callee
            // is a move out of a `Vec`, which rustc refuses (`reconcile-index.vl`
            // is the pin, and it was behind the `for`-over-an-`Iterator` wall
            // until this slice). This is the widening native-b-39's find asked
            // for, taken at the position the find named: the CALL-ARGUMENT
            // path, where the position consumes by definition.
            Some(Expr::Index(_, _)) => true,
            // A FIELD (or tuple slot) of a place is a place too, and moving a
            // non-`Copy` one out is a PARTIAL move of its binding: `std::http`'s
            // `path_matches_route(path, service.mount)` moved `mount` out of a
            // `service` the next statement hands on whole, and rustc refused
            // `Server::builder()`. The native-b-39 find ("a destructure of a
            // FIELD read is not copied") is this. A `Copy` field moves nothing,
            // so it is left alone — which also keeps every program that only
            // ever read scalar fields byte-for-byte what it was.
            Some(&Expr::Field(subject, _, _)) | Some(&Expr::TupleIndex(subject, _, _)) => {
                self.spine_names_storage(subject) && !self.is_natively_copy(id)
            }
            // B466 (R-c): `*view` names storage the view's OWNER holds — a
            // place no binding here owns — so a consumed read of it is rule
            // 1's copy, never a move out of the reference (rustc E0507). It is
            // never a last use either: what dies here is the view, not the
            // place it names.
            Some(Expr::Dereference(operand)) => {
                // F81, F88: over a conditional or a block the leaves are the
                // copies already.
                if self.is_natively_copy(id) || self.yields_through_value_tails(*operand) {
                    return rendered;
                }
                self.copies_taken += 1;
                return format!("({rendered}).clone()");
            }
            _ => false,
        };
        if reads_a_place {
            // F31: a read that is the binding's LAST use donates its storage
            // instead of copying it — nothing can observe the difference,
            // which is exactly what rule 2's elision says. A read inside a
            // closure the emitter is walking is never one: the closure owns its
            // captures and handing one on by value would make it `FnOnce`,
            // which no closure-typed position natively takes.
            if self.last_uses.contains(&id) && !self.reads_a_captured_binding(id) {
                self.copies_elided += 1;
                return rendered;
            }
            // F37: the same donation for a FIELD of an owned binding read at
            // that FIELD's last use — `Subscriber { id = subscriber.id, live =
            // subscriber.live, .. }` reads four disjoint fields, and each is
            // its field's last use though none is the record's. What moves is
            // the field, a PARTIAL move, which rustc takes exactly when nothing
            // afterwards reads the binding whole or through an overlapping
            // path — the path-aware last-use rule's own claim. Only a spine
            // of fields over a binding this frame OWNS qualifies: a loan
            // (`self` by reference, a view) cannot be moved out of, and a
            // subscript or a cell-resident binding is not a Rust place a field
            // can leave.
            if self.last_field_uses.contains(&id)
                && let Some(root) = self.owned_field_spine_root(id)
                && !self.reads_a_captured_binding(root)
            {
                self.copies_elided += 1;
                return rendered;
            }
            self.copies_taken += 1;
            return format!("({rendered}).clone()");
        }
        rendered
    }

    /// The READ at the root of a spine of field accesses (`a.b.c` → the read of
    /// `a`), when that root is a binding this frame OWNS outright: a `let` that
    /// holds no view, or a parameter received by value — never a loan, a boxed
    /// or module-level cell, or anything under a subscript. `None` otherwise.
    fn owned_field_spine_root(&self, id: Id) -> Option<Id> {
        let mut current = match self.program.entity_map.get(&id)? {
            Expr::Field(subject, _, _) | Expr::TupleIndex(subject, _, _) => *subject,
            _ => return None,
        };
        loop {
            // F97: a field cannot leave a value whose type has a `Drop` impl
            // (rustc E0509) — the value still owes its whole teardown.
            if self
                .type_of(current)
                .and_then(|type_id| self.resolve(type_id))
                .is_some_and(|resolved| {
                    matches!(resolved, Type::Struct(struct_id, _) | Type::Enum(struct_id, _)
                        if self.drop_nominals.contains_key(struct_id))
                })
            {
                return None;
            }
            match self.program.entity_map.get(&current)? {
                Expr::Field(subject, _, _) | Expr::TupleIndex(subject, _, _) => current = *subject,
                Expr::Local(binding) | Expr::Parameter(binding) => {
                    let binding = *binding;
                    if self.boxed.contains(&binding)
                        || self.module_bindings.contains(&binding)
                        || self.binding_holds_a_view(binding)
                    {
                        return None;
                    }
                    let owned = match self.program.parameters.get(&binding) {
                        Some(parameter) => self.receiving_form(parameter) == Receiving::ByValue,
                        None => self.program.variables.contains_key(&binding),
                    };
                    return owned.then_some(current);
                }
                _ => return None,
            }
        }
    }

    /// Whether a place spine bottoms out in STORAGE a later read can still
    /// reach — a binding (not a view, which a value read already copies out
    /// of) or a subscript — rather than in a temporary (`f().field`), whose
    /// field is free to move.
    fn spine_names_storage(&self, id: Id) -> bool {
        match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => {
                (self.program.variables.contains_key(binding)
                    || self.program.parameters.contains_key(binding))
                    && !self.binding_holds_a_view(*binding)
            }
            Some(Expr::Index(_, _)) => true,
            Some(&Expr::Field(subject, _, _)) | Some(&Expr::TupleIndex(subject, _, _)) => {
                self.spine_names_storage(subject)
            }
            _ => false,
        }
    }

    /// Whether a value of `id`'s type is `Copy` natively — the numeric
    /// scalars and `bool`, which a read never moves.
    fn is_natively_copy(&self, id: Id) -> bool {
        let Some(type_id) = self.type_of(id) else {
            return false;
        };
        self.is_numeric_scalar(type_id)
            || self
                .resolve(type_id)
                .is_some_and(|resolved| matches!(resolved, Type::Enum(enum_id, _) if self.program.bool_enum_id == Some(*enum_id)))
    }

    /// [`Self::value_of_expecting`] at a position that CONSUMES the value it
    /// is handed — a `let`'s initializer, an assignment's value, a field of a
    /// struct literal, an element of a list or tuple literal, a body's tail
    /// and a `return`.
    ///
    /// The call-argument path has taken rule 1's copy at a consumed place read
    /// since F20 ([`Self::copy_a_consumed_place_read`]); these positions did
    /// not, and for every type `clone_sites` never marks — the ones the JS
    /// backend treats as immutable values, `str` first, then `Option`/`Result`
    /// and every enum, and the counted handles — a second read of the binding
    /// was a use-after-move natively: `let copy = first; print(first)` over a
    /// `str`, `let head = parts[0]` out of a `Vec`, `kept.push((address, at))`
    /// followed by `address == remote`. All of them are in `Server::builder()`'s
    /// std path. A natively `Copy` value is left alone, so a scalar `let`
    /// renders exactly as it did.
    fn consumed_value_of_expecting(
        &mut self,
        id: Id,
        expecting: Option<TypeId>,
        depth: usize,
    ) -> Result<String, Error> {
        self.value_of_expecting_in(id, expecting, depth, true)
    }

    fn value_argument(
        &mut self,
        argument_ids: &[Id],
        index: usize,
        depth: usize,
    ) -> Result<String, Error> {
        // A host binding's argument is a position of its OWN — the binding's
        // declared parameter — and never the enclosing one: `let unit: u32 =
        // "A".code_at(0)` handed the `let`'s `u32` down to the index, which is
        // an `i32`, and rustc refused `(0u32)`. The literal's own record is
        // the binding's parameter type, which is what it falls back to here.
        //
        // F57: the runtime function takes the argument BY VALUE, so the
        // position consumes it and rule 1's copy is owed at a place read that
        // is not its binding's last use — `pbkdf2_sha512(password, salt, ..)`
        // twice over one `salt` moved it into the first call and rustc refused
        // the second (E0382). A host member that takes a reference (`&{}` in
        // its rendering) reads its argument with [`Self::place_argument`]
        // instead, and owes nothing.
        //
        // B721: the one declared position that IS handed down is one that
        // mentions `any` — the conversion seam — so a bind list built in place
        // (`run_guarded(recorder, [step.name, now().millis])`) wraps its
        // elements as it does at a vilan function's `List<any>` parameter.
        // Every other position keeps the literal's own record, as above.
        let expecting = self
            .host_parameter_types
            .get(index)
            .copied()
            .filter(|type_id| self.mentions_any(*type_id));
        match argument_ids.get(index) {
            Some(argument) => {
                let argument = *argument;
                self.consumed_value_of_expecting(argument, expecting, depth)
            }
            None => Ok("()".to_string()),
        }
    }

    /// One argument as a PLACE: the receiver of an intrinsic (`xs.push(..)`,
    /// `list_pop(&mut xs)`) and the argument of `print`/`panic`, which take a
    /// reference. Copying either would be wrong in the first case and wasteful
    /// in the second.
    fn place_argument(
        &mut self,
        argument_ids: &[Id],
        index: usize,
        depth: usize,
    ) -> Result<String, Error> {
        match argument_ids.get(index) {
            Some(argument) => {
                let argument = *argument;
                // F132: a `print` argument's position is the type the
                // analysis settled for it, so a literal inside it builds what
                // that type declares — `print(Frame::Bytes([0, 0, 0, 1]))`
                // with `Bytes([u8; 4])` had no position to read the payload's
                // array off and rendered `vec![..]`. Only a closed type is
                // handed down.
                let printed = self
                    .program
                    .print_argument_types
                    .get(&argument)
                    .map(|type_id| self.concrete(*type_id))
                    .filter(|type_id| self.is_grounded(*type_id));
                let saved = std::mem::replace(&mut self.expected_type, printed);
                let rendered = self.expression(argument, depth);
                self.expected_type = saved;
                rendered
            }
            None => Ok("()".to_string()),
        }
    }

    // ------------------------------------------------- generic dispatch --

    /// The trait-scoped / inherent / inherited-default resolution of `member`
    /// on a concrete receiver — [`vilan_core::impl_select`]'s selection, then
    /// the bindings that selection implies. `Ok(None)` means the type provides
    /// no such member, which the caller reports with the name it was looking
    /// for.
    ///
    /// The file scope is `None` on purpose: B318's admission is a
    /// FRONT-END rule, and a program that reaches emission has already been
    /// held to it — re-asking it here with no `current_admitting_file` to
    /// supply would refuse a member the analyzer admitted.
    /// A124 R3: the Rust trait an object type `dyn Trait<args>` lowers to,
    /// written once per concrete argument list.
    ///
    /// ```rust,ignore
    /// trait ObjectSource_12_0: vilan_rt::Js + vilan_rt::Json {
    ///     fn get(&self) -> i32;
    ///     fn on_change(&self, observer: std::rc::Rc<dyn Fn(i32)>) -> Subscription_40;
    /// }
    /// ```
    ///
    /// The slots are the members a call reaches THROUGH an object of this
    /// trait (`dyn_dispatched_members`, the set the JS table is built from),
    /// so a read-only `dyn Source<i32>` carries `get` alone. `Js` and `Json`
    /// are supertraits so the object prints and serializes as the JS pair
    /// does — `[ value, {} ]` — through the value it erased.
    ///
    /// Three member shapes are refused BY NAME rather than lowered: a `&mut
    /// self` slot (the pointer is counted, so a write through one copy would
    /// reach every copy — the JS backend copies the pair instead, and this
    /// backend has no copy-on-write for an unsized value yet), an async
    /// member (a slot answering a future is the executor's `Boxed`, not built
    /// for objects), and a view-returning one.
    fn ensure_object_trait(
        &mut self,
        trait_id: Id,
        arguments: &[TypeId],
        span: Span,
    ) -> Result<ObjectTrait, Error> {
        let arguments: Vec<TypeId> = arguments
            .iter()
            .map(|argument| self.concrete(*argument))
            .collect();
        let key: Vec<String> = arguments
            .iter()
            .map(|argument| self.type_key(*argument))
            .collect();
        if let Some(object) = self.object_traits.get(&(trait_id, key.clone())) {
            return Ok(object.clone());
        }
        let trait_ = self
            .program
            .traits
            .get(&trait_id)
            .cloned()
            .ok_or_else(|| unsupported("an object over an unresolved trait", span))?;
        let sequence = self
            .object_traits
            .keys()
            .filter(|(existing, _)| *existing == trait_id)
            .count();
        let name = format!("Object{}_{}_{sequence}", sanitize(trait_.name), trait_id.0);
        let slot = self.next_type_slot;
        self.next_type_slot += 1;
        // Recorded BEFORE the slots render: a slot may name this very object
        // type (`fun next(self): Option<dyn Src>`), and the recursion has to
        // find the name rather than mint a second trait.
        self.object_traits.insert(
            (trait_id, key.clone()),
            ObjectTrait {
                name: name.clone(),
                slots: Vec::new(),
                show: None,
            },
        );
        let mut members: Vec<&'src str> = self
            .program
            .dyn_dispatched_members
            .iter()
            .filter(|(object_trait, _)| *object_trait == trait_id)
            .map(|(_, member)| *member)
            .collect();
        members.sort_unstable();
        members.dedup();
        let entries = self.nominal_entries(&trait_.generic_parameter_constraint_ids, &arguments);
        let saved = self.enter_substitution(entries);
        let mut slots = Vec::new();
        let mut failure = None;
        for member in members {
            match self.object_slot(trait_id, member, span) {
                Ok(Some(slot)) => slots.push(slot),
                Ok(None) => {}
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        self.current_substitution = saved;
        if let Some(error) = failure {
            self.object_traits.remove(&(trait_id, key));
            return Err(error);
        }
        let mut out = String::new();
        let _ = writeln!(out, "trait {name}: vilan_rt::Js + vilan_rt::Json {{");
        for slot in &slots {
            let _ = writeln!(out, "    {};", slot.signature);
        }
        // S1b: the `dbg` printer of the value the object erased, in a program
        // that prints one — the JS table's `$show`. Named clear of the slots,
        // which are the vilan members' own names.
        let show =
            vilan_core::printer::tables_carry_show(self.program, self.dbg_policy).then(|| {
                let mut show = "dbg_show".to_string();
                while slots.iter().any(|slot| sanitize(&slot.member) == show) {
                    show.push('_');
                }
                show
            });
        if let Some(show) = &show {
            let _ = writeln!(out, "    fn {show}(&self) -> vilan_rt::show::Doc;");
        }
        let _ = writeln!(out, "}}");
        self.types.insert(slot, out);
        let object = ObjectTrait { name, slots, show };
        self.object_traits.insert((trait_id, key), object.clone());
        Ok(object)
    }

    /// One slot of an object trait, rendered under the object's substitution
    /// (already installed), or `None` for a member no table can hold — a
    /// generic one or one naming `Self`, which the analyzer refuses at every
    /// call, so a bound's over-approximation never makes it a slot.
    fn object_slot(
        &mut self,
        trait_id: Id,
        member: &str,
        span: Span,
    ) -> Result<Option<ObjectSlot>, Error> {
        let Some((declaration, declaring_trait, chain)) =
            vilan_core::mono::object_member_declaration(self.program, trait_id, member)
        else {
            return Ok(None);
        };
        let Some(function) = self.program.functions.get(&declaration).cloned() else {
            return Ok(None);
        };
        if !function.generic_parameter_constraint_ids.is_empty() {
            return Ok(None);
        }
        let names_self = function.return_type_id.is_some_and(|type_id| {
            matches!(
                self.type_entry(&type_id),
                Some(Type::Trait(mentioned, _)) if *mentioned == declaring_trait
            )
        });
        if names_self {
            return Ok(None);
        }
        let Some((receiver, rest)) = function.parameters.split_first() else {
            return Ok(None);
        };
        let Some(receiver) = self.program.parameters.get(receiver).cloned() else {
            return Ok(None);
        };
        if receiver.name != "self" {
            return Ok(None);
        }
        let trait_name = self
            .program
            .traits
            .get(&declaring_trait)
            .map(|trait_| trait_.name)
            .unwrap_or("the trait");
        if self.receiving_form(&receiver) == Receiving::RefMut {
            return Err(unsupported(
                &format!(
                    "`{trait_name}::{member}` through a `dyn` object (a `&mut self` slot: the \
                     object's pointer is counted, and a write through one copy would reach \
                     every copy)"
                ),
                span,
            ));
        }
        if self.program.async_functions.contains(&declaration) {
            return Err(unsupported(
                &format!("the async member `{trait_name}::{member}` through a `dyn` object"),
                span,
            ));
        }
        if function.returns_view || function.returns_mut_view {
            return Err(unsupported(
                &format!(
                    "the view-returning member `{trait_name}::{member}` through a `dyn` object"
                ),
                span,
            ));
        }
        // A member a SUPERTRAIT declares is written in that trait's terms, and
        // the chain's `with` clauses say what its parameters are here.
        let consumes = self.receiving_form(&receiver) == Receiving::ByValue;
        let saved = self.enter_substitution(chain);
        let rendered = self.object_slot_signature(member, rest, &function, consumes, span);
        self.current_substitution = saved;
        let (signature, forwarded) = rendered?;
        Ok(Some(ObjectSlot {
            member: member.to_string(),
            declaration,
            signature,
            forwarded,
            consumes,
        }))
    }

    fn object_slot_signature(
        &mut self,
        member: &str,
        parameters: &[Id],
        function: &vilan_core::analyzer::Function<'src>,
        consumes: bool,
        span: Span,
    ) -> Result<(String, Vec<String>), Error> {
        let receiver = if consumes {
            "self: std::rc::Rc<Self>"
        } else {
            "&self"
        };
        let mut rendered = vec![receiver.to_string()];
        let mut forwarded = Vec::new();
        for parameter in parameters {
            // A trait method with no body takes no binding patterns, so the
            // by-value binder's `mut` (H9's local copy) is dropped here; the
            // impl forwards the value to a function that declares its own.
            let declaration = self.parameter_declaration(*parameter, span)?;
            let declaration = declaration
                .strip_prefix("mut ")
                .unwrap_or(&declaration)
                .to_string();
            forwarded.push(self.binding_name(*parameter));
            rendered.push(declaration);
        }
        let returned = match self.return_type_of(function) {
            Some(type_id) => {
                self.expects_async = self.program.async_returning.contains(&function.id);
                let returned = self.rust_type(type_id, span);
                self.expects_async = false;
                returned?
            }
            None => "()".to_string(),
        };
        Ok((
            format!(
                "fn {}({}) -> {returned}",
                sanitize(member),
                rendered.join(", ")
            ),
            forwarded,
        ))
    }

    /// A124 R3: `impl ObjectX for Concrete`, written the first time a value of
    /// `Concrete` is erased into the object — each slot calls the member B57's
    /// ranking selects for that type under the object's trait (trait-objects.md
    /// §9.1: the table carries the WINNERS, so an impl's override of a default
    /// is what the slot runs).
    fn ensure_object_impl(
        &mut self,
        subject: TypeId,
        trait_id: Id,
        arguments: &[TypeId],
        span: Span,
    ) -> Result<String, Error> {
        let object = self.ensure_object_trait(trait_id, arguments, span)?;
        let subject = self.concrete(subject);
        let rendered_subject = self.rust_type(subject, span)?;
        if !self
            .object_impls
            .insert((object.name.clone(), rendered_subject.clone()))
        {
            return Ok(object.name);
        }
        let arguments: Vec<TypeId> = arguments
            .iter()
            .map(|argument| self.concrete(*argument))
            .collect();
        let mut out = String::new();
        let _ = writeln!(out, "impl {} for {rendered_subject} {{", object.name);
        for slot in &object.slots {
            // B532: a supertrait's member is selected at the SUPERTRAIT's
            // instantiation, which the clause chain passes down.
            let preferred = vilan_core::mono::object_member_preference(
                self.program,
                trait_id,
                &arguments,
                &slot.member,
            )
            .or_else(|| Some((trait_id, arguments.clone())));
            let dispatch = self.resolve_dispatch(subject, &slot.member, &[], preferred, span)?;
            let Some(NativeDispatch::Call(function_name)) = dispatch else {
                self.object_impls
                    .remove(&(object.name.clone(), rendered_subject.clone()));
                return Err(unsupported(
                    &format!(
                        "`{}` through a `dyn` object on `{rendered_subject}` (its member is not an \
                         emitted function — an intrinsic or a host binding)",
                        slot.member
                    ),
                    span,
                ));
            };
            let target = self.instance_target(&function_name);
            let target_parameters: Vec<Id> = target
                .and_then(|target| self.program.functions.get(&target))
                .map(|function| function.parameters.clone())
                .unwrap_or_default();
            let receiver = match target_parameters
                .first()
                .and_then(|parameter| self.program.parameters.get(parameter))
                .map(|parameter| self.receiving_form(parameter))
            {
                Some(Receiving::Ref) if slot.consumes => "&*self".to_string(),
                Some(Receiving::Ref) => "self".to_string(),
                // B470: the consuming slot takes the value out of its pointer —
                // without a copy when the pointer is the only one.
                Some(Receiving::ByValue) if slot.consumes => "vilan_rt::unshare(self)".to_string(),
                Some(Receiving::ByValue) => "self.clone()".to_string(),
                _ => {
                    self.object_impls
                        .remove(&(object.name.clone(), rendered_subject.clone()));
                    return Err(unsupported(
                        &format!(
                            "`{}` through a `dyn` object on `{rendered_subject}` (the member's \
                             receiver is neither a loan nor a copy)",
                            slot.member
                        ),
                        span,
                    ));
                }
            };
            // B606: the slot's arguments in the IMPLEMENTATION's order. A
            // written parameter forwards the declaration's at its position;
            // a hidden context parameter (the context pass's, J6) forwards
            // the declaration's hidden parameter that threads the SAME
            // context. The two lists differ: the pass threads a hidden
            // argument at a trait call when some impl of the member reads the
            // context, so an impl that reads none (`RemoteStoreSome`'s
            // `attach_observer`) takes fewer. A body-less declaration threads
            // every context its union reads (B617 — the `Source` blanket's
            // `start`, reading `turn_scope` and `ambient_nursery`, gives
            // `Flow::start` both), so only a DEFAULT's declaration, whose
            // parameters are its own body's, can miss one an override reads:
            // a missing context of the SAFE flavour is `None` there — the
            // `undefined` the JS table passes, which that flavour reads as "no
            // ambient value"; a missing STRICT one has no value to stand in
            // and is refused.
            // F168: the implementation's INSTANCE takes only the hidden
            // parameters its body names, so the slot forwards only those.
            let mut instance_parameters = Vec::with_capacity(target_parameters.len());
            for parameter in &target_parameters {
                if self.instance_declares(Some(&function_name), *parameter) {
                    instance_parameters.push(*parameter);
                }
            }
            let forwarded_here = self.object_slot_arguments(slot, &instance_parameters);
            let Some(forwarded_here) = forwarded_here else {
                self.object_impls
                    .remove(&(object.name.clone(), rendered_subject.clone()));
                return Err(unsupported(
                    &format!(
                        "`{}` through a `dyn` object on `{rendered_subject}` (the implementation \
                         takes {} parameters where the declaration takes {}, and the difference \
                         is not a context the declaration threads or an optional one)",
                        slot.member,
                        target_parameters.len(),
                        slot.forwarded.len() + 1
                    ),
                    span,
                ));
            };
            let mut forwarded = vec![receiver];
            forwarded.extend(forwarded_here);
            let _ = writeln!(out, "    {} {{", slot.signature);
            let _ = writeln!(out, "        {function_name}({})", forwarded.join(", "));
            let _ = writeln!(out, "    }}");
        }
        if let Some(show) = &object.show {
            let printer = self.native_printer_for(subject, span)?;
            let _ = writeln!(
                out,
                "    fn {show}(&self) -> vilan_rt::show::Doc {{\n        {printer}(self)\n    }}"
            );
        }
        let _ = writeln!(out, "}}");
        let slot = self.next_type_slot;
        self.next_type_slot += 1;
        self.types.insert(slot, out);
        Ok(object.name)
    }

    /// B606: the arguments one object slot hands its implementation after the
    /// receiver, matched parameter by parameter — see
    /// [`Self::ensure_object_impl`]. `None` when the implementation's written
    /// parameters do not line up with the declaration's, or it reads a context
    /// the declaration does not thread — any context, for a body-less
    /// declaration (B617: it threads its whole union's), and a STRICT one for
    /// a default's.
    fn object_slot_arguments(
        &self,
        slot: &ObjectSlot,
        target_parameters: &[Id],
    ) -> Option<Vec<String>> {
        let hidden = |parameter: &Id| {
            self.program
                .context_hidden_parameters
                .get(parameter)
                .copied()
        };
        let declaration = self.program.functions.get(&slot.declaration)?;
        // B617: a body-less declaration carries its whole union's hidden
        // parameters (`dispatch_refine::object_slot_declaration_unions`), so
        // every context an implementation reads is threaded and the stand-in
        // below is for a DEFAULT's declaration alone, whose parameters are its
        // own body's.
        let union_declared = !declaration.has_body;
        let declared: Vec<Id> = declaration.parameters.iter().skip(1).copied().collect();
        if declared.len() != slot.forwarded.len() {
            return None;
        }
        let written: Vec<&String> = declared
            .iter()
            .zip(&slot.forwarded)
            .filter(|(parameter, _)| hidden(parameter).is_none())
            .map(|(_, name)| name)
            .collect();
        let mut written = written.into_iter();
        let mut arguments = Vec::new();
        for parameter in target_parameters.iter().skip(1) {
            match hidden(parameter) {
                None => arguments.push(written.next()?.clone()),
                Some(context) => {
                    let optional = |parameter: &Id| {
                        self.program
                            .context_optional_hidden_parameters
                            .contains(parameter)
                    };
                    let threaded = declared
                        .iter()
                        .zip(&slot.forwarded)
                        .find(|(declared, _)| hidden(declared) == Some(context));
                    match threaded {
                        // B617: the union's flavour is strict when any of its
                        // members reads strictly; a SAFE implementation then
                        // takes the bare value as present.
                        Some((declared, name)) if !optional(declared) && optional(parameter) => {
                            arguments.push(format!("Some({name})"));
                        }
                        Some((_, name)) => arguments.push(name.clone()),
                        None if !union_declared && optional(parameter) => {
                            arguments.push("None".to_string());
                        }
                        None => return None,
                    }
                }
            }
        }
        written.next().is_none().then_some(arguments)
    }

    /// A call through an object's table: `ObjectX::member(o.object(), ..)`.
    ///
    /// The receiver is rendered as the PLACE it is — the object is read, never
    /// copied, to make a call — and the rest of the arguments against the
    /// DECLARATION's conventions, which are the slot's.
    fn object_call(
        &mut self,
        receiver_type: TypeId,
        member: &str,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let receiver_type = self.concrete(receiver_type);
        let Some(Type::Dyn(trait_id, arguments)) = self.resolve(receiver_type).cloned() else {
            return Err(unsupported(
                "a call through an object whose receiver is not one",
                span,
            ));
        };
        let object = self.ensure_object_trait(trait_id, &arguments, span)?;
        let Some(slot) = object
            .slots
            .iter()
            .find(|slot| slot.member == member)
            .cloned()
        else {
            return Err(unsupported(
                &format!(
                    "`{member}` through a `dyn` object (no call to it through an object was \
                     recorded, so its table has no slot for it)"
                ),
                span,
            ));
        };
        let Some((receiver_id, _)) = argument_ids.split_first() else {
            return Err(unsupported(
                "a call through an object with no receiver",
                span,
            ));
        };
        let receiver = self.expression(*receiver_id, depth)?;
        let mut prelude = String::new();
        let saved_views = std::mem::replace(&mut self.no_cell_views, true);
        let rendered =
            self.call_arguments(slot.declaration, None, argument_ids, depth, &mut prelude);
        self.no_cell_views = saved_views;
        let mut rendered = rendered?;
        if !rendered.is_empty() {
            rendered.remove(0);
        }
        // B470: a consuming slot takes the object's POINTER. A receiver at its
        // last use (or a temporary) hands its own over, so a `[resource]`
        // object — move-only, so the pointer is unique — reaches the member
        // uncopied; any other keeps its value and hands on a counted copy of
        // the pointer, and the slot copies the value out as before.
        let receiver = if slot.consumes {
            if self.hands_over_its_object(*receiver_id) {
                format!("({receiver}).into_object()")
            } else {
                format!("({receiver}).clone().into_object()")
            }
        } else {
            format!("({receiver}).object()")
        };
        let mut parts = vec![receiver];
        parts.extend(rendered);
        Ok(Self::with_argument_prelude(
            prelude,
            format!(
                "{}::{}({})",
                object.name,
                sanitize(member),
                parts.join(", ")
            ),
        ))
    }

    /// Whether a consuming slot call's receiver may give its object pointer
    /// away: a value that is not a place (a call's result), or a place read at
    /// its last use in storage this frame owns — never a loan, a capture, a
    /// view or a cell-resident binding.
    fn hands_over_its_object(&self, receiver: Id) -> bool {
        match self.program.entity_map.get(&receiver) {
            Some(Expr::Local(binding)) | Some(Expr::Parameter(binding)) => {
                let binding = *binding;
                self.last_uses.contains(&receiver)
                    && !self.reads_a_captured_binding(receiver)
                    && !self.reads_a_loaned_parameter(receiver)
                    && !self.binding_holds_a_view(binding)
                    && !self.boxed.contains(&binding)
                    && !self.module_bindings.contains(&binding)
            }
            Some(Expr::Field(..)) | Some(Expr::TupleIndex(..)) => {
                self.last_field_uses.contains(&receiver)
                    && self
                        .owned_field_spine_root(receiver)
                        .is_some_and(|root| !self.reads_a_captured_binding(root))
            }
            Some(Expr::Index(..)) | Some(Expr::Dereference(..)) | Some(Expr::Reference(..)) => {
                false
            }
            _ => true,
        }
    }

    fn resolve_dispatch(
        &mut self,
        type_id: TypeId,
        member: &str,
        own_generic_values: &[TypeId],
        preferred_trait: Option<(Id, Vec<TypeId>)>,
        span: Span,
    ) -> Result<Option<NativeDispatch>, Error> {
        let type_id = self.concrete(type_id);
        // A124 R3, the blanket as a dispatch rule: a generic body whose
        // parameter bound to an OBJECT reaches the object's own trait members
        // through its table. A member some BLANKET provides is not a slot and
        // falls through to the selection below, where the blanket applies with
        // the object as its subject.
        if let Some(Type::Dyn(trait_id, _)) = self.resolve(type_id).cloned()
            && vilan_core::mono::object_member_declaration(self.program, trait_id, member).is_some()
        {
            return Ok(Some(NativeDispatch::Object(type_id, member.to_string())));
        }
        if let Some((trait_id, written)) = preferred_trait {
            let arguments: Vec<TypeId> = written
                .iter()
                .map(|argument| self.concrete(*argument))
                .collect();
            let wanted = impl_select::WantedTrait {
                trait_id,
                arguments: &arguments,
            };
            // The impl's override — of the trait itself, then through a
            // sub-trait's clause (B359, shared with the JS emitter) — and only
            // then the trait's default (B473).
            if let Some(selected) =
                impl_select::select_member(self.program, None, type_id, member, Some(wanted))
                    .or_else(|| {
                        mono::select_member_through_subtraits(
                            self.program,
                            None,
                            type_id,
                            trait_id,
                            member,
                        )
                    })
            {
                return self
                    .dispatch_to_member(selected, type_id, own_generic_values)
                    .map(Some);
            }
            if let Some(default_id) = mono::trait_default_member(self.program, trait_id, member) {
                let name = self.default_instance(default_id, type_id, own_generic_values, span)?;
                return Ok(Some(NativeDispatch::Call(name)));
            }
            // The preference did not materialize (it should not, for a call the
            // analyzer resolved) — fall through to the general lookup.
        }
        if self.selectable_receiver(type_id)
            && let Some(selected) =
                impl_select::select_member(self.program, None, type_id, member, None)
        {
            return self
                .dispatch_to_member(selected, type_id, own_generic_values)
                .map(Some);
        }
        let Some(default_id) = mono::resolve_inherited_default(self.program, None, type_id, member)
        else {
            return Ok(None);
        };
        let name = self.default_instance(default_id, type_id, own_generic_values, span)?;
        Ok(Some(NativeDispatch::Call(name)))
    }

    /// One HOST gap: a refusal in an ordinary build, a recorded
    /// `unimplemented!()` under `VILAN_NATIVE_HOST_CENSUS=1`.
    ///
    /// The census answers the question a whole slice is sized from — "what host
    /// surface does this program still need" — in one emit instead of one emit
    /// per gap. A build never takes this path: the mode is off unless the
    /// variable is set, and the source a census produces is never compiled.
    fn host_gap(&mut self, what: String, span: Span) -> Result<String, Error> {
        if !self.census {
            return Err(unsupported(&what, span));
        }
        self.host_gaps.insert(what);
        Ok("unimplemented!()".to_string())
    }

    /// F29: what a REFUSAL owes the census — a walk of the subtrees the
    /// refusal stopped at.
    ///
    /// A gap answers `unimplemented!()` and the walk returns, so everything
    /// UNDER the refused construct went unrecorded. `createServer(handler)` is
    /// the shape that made it visible: one gap was reported and the handler's
    /// whole body — nine more bindings — was never walked, so the census that
    /// sized F18 was low by them. The program is refused whatever this walk
    /// finds; what the census owes is the whole list, which is the question it
    /// exists to answer ("what host surface does this program still need").
    ///
    /// The rendered text is thrown away, and so are the walk's ERRORS: a
    /// subtree that cannot be emitted is not a second refusal to report, it is
    /// a subtree whose gaps are recorded as far as the walk reached. Off unless
    /// the census is on, so a build pays nothing and takes exactly the first
    /// refusal it took before.
    fn census_walk(&mut self, argument_ids: &[Id], depth: usize) {
        if !self.census {
            return;
        }
        for argument in argument_ids {
            let _ = self.value_of(*argument, depth);
        }
    }

    /// Whether a receiver is a shape an impl can be written for — the nominal
    /// ones plus the two structural ones (spec §5.7). `select_member` admits
    /// impl SUBJECTS of every shape past this; the guard is about the RECEIVER,
    /// so a blanket subject cannot "apply" to something still abstract.
    fn selectable_receiver(&self, type_id: TypeId) -> bool {
        matches!(
            self.type_entry(&type_id),
            Some(
                Type::Struct(..)
                    | Type::Enum(..)
                    | Type::Tuple(..)
                    | Type::Array(..)
                    | Type::Dyn(..)
            )
        )
    }

    /// Lowers a selected member to its dispatch, binding the impl's own
    /// generics from the concrete receiver (so a method whose body uses the
    /// impl's parameter grounds it) plus the method's own from the call's
    /// ordered values.
    fn dispatch_to_member(
        &mut self,
        selected: impl_select::SelectedMember,
        type_id: TypeId,
        own_generic_values: &[TypeId],
    ) -> Result<NativeDispatch, Error> {
        let member_id = selected.member_id;
        if let Some(intrinsic) = self.program.intrinsics.get(&member_id).copied() {
            return Ok(NativeDispatch::Intrinsic(intrinsic));
        }
        // An EXTERNAL member reached generically — `element.to_json()` inside
        // `impl List<type T: Json> with Json`, where `T` binds to `str` and the
        // selected member is `impl str with Json`'s `[extern("JSON.stringify")]`
        // one. The id is carried rather than refused here: the host tables are
        // keyed on the declaration and take the call's ARGUMENTS, neither of
        // which this function has, so the decision belongs at
        // [`Emitter::emit_dispatch`]. Refusing here refused every host binding
        // a blanket impl can reach, which is what stood between `std::json`'s
        // scalar impls and any generic that walks them.
        if self.program.external_functions.contains_key(&member_id) {
            return Ok(NativeDispatch::Host(member_id));
        }
        let mut substitution = HashMap::default();
        impl_select::bind_subject_and_bounds(
            self.program,
            selected.impl_subject,
            type_id,
            &mut substitution,
        );
        // F58: a blanket's bound binder can come back written in its
        // PROVIDER's binder (`T = List<E>` for a `ListCell<E>` source); bind
        // that one too, so the instance renders `List<str>`.
        impl_select::bind_provider_binders(self.program, selected.impl_subject, &mut substitution);
        substitution.extend(self.own_generic_entries(member_id, own_generic_values));
        let name = self.ensure_function(member_id, &substitution)?.name;
        self.dispatched_bindings
            .entry(name.clone())
            .or_insert(substitution);
        Ok(NativeDispatch::Call(name))
    }

    /// A member's OWN generic parameters bound for one call, from the values
    /// the analyzer recorded for it in order (`own_generic_call_bindings`).
    /// F34: an inherited DEFAULT reached through `OnType` had been handed none
    /// at all, so `map<U>`'s `U` went unbound and the call was refused.
    fn own_generic_entries(&self, member_id: Id, recorded: &[TypeId]) -> Vec<(TypeId, TypeId)> {
        let Some(function) = self.program.functions.get(&member_id) else {
            return Vec::new();
        };
        function
            .generic_parameter_constraint_ids
            .iter()
            .copied()
            .zip(recorded.iter().copied())
            .collect()
    }

    /// Emits a resolved dispatch's call, with the receiver as the first
    /// argument — the shape the analyzer already put a method call in.
    fn emit_dispatch(
        &mut self,
        dispatch: NativeDispatch,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        match dispatch {
            NativeDispatch::Intrinsic(intrinsic) => {
                self.emit_intrinsic(intrinsic, argument_ids, depth, span)
            }
            NativeDispatch::Object(receiver_type, member) => {
                self.object_call(receiver_type, &member, argument_ids, depth, span)
            }
            NativeDispatch::Call(name) => {
                // The callee is known by id only inside `dispatch_to_member`;
                // what is known here is the NAME. The conventions come from the
                // member the name was minted for, so the lookup is by the
                // instance's own record.
                let target = self.instance_target(&name);
                let mut prelude = String::new();
                let arguments = match target {
                    Some(target) => {
                        self.refuse_unthreaded_context(target, &name, argument_ids, span)?;
                        // F131: each argument's position is its parameter
                        // under the INSTANCE's binding, as at a direct call —
                        // `grid == [[1, 2], [3, 4]]` reaches `impl [type T:
                        // PartialEq; const N]`'s `eq(self, b: [T; N])`, and
                        // the inner literals met an unbound `T` and rendered
                        // `vec![..]`.
                        self.argument_substitution = self.dispatched_bindings.get(&name).cloned();
                        let arguments = self.call_arguments(
                            target,
                            Some(&name),
                            argument_ids,
                            depth,
                            &mut prelude,
                        );
                        self.argument_substitution = None;
                        arguments?
                    }
                    None => self.value_arguments(argument_ids, depth)?,
                };
                Ok(Self::with_argument_prelude(
                    prelude,
                    format!("{name}({})", arguments.join(", ")),
                ))
            }
            // The external member a blanket impl selected. Same three tables an
            // ordinary external call goes through, in the same order, so a
            // binding reached generically and one reached directly emit the
            // same text — and one the tables do not answer is refused by the
            // same name it would be refused by at a direct call site.
            NativeDispatch::Host(member_id) => {
                let Some(external) = self.program.external_functions.get(&member_id) else {
                    return Err(unsupported("an unresolved host binding", span));
                };
                let name = external.name;
                let binding = external.extern_binding.clone();
                if let Some(rendered) = self.lowered_host_binding(
                    member_id,
                    name,
                    binding.as_ref(),
                    argument_ids,
                    depth,
                    span,
                )? {
                    return Ok(rendered);
                }
                let what = format!(
                    "the host binding `{name}`{}",
                    match binding {
                        Some(ExternBinding::Function { symbol, .. }) => format!(" (`{symbol}`)"),
                        _ => String::new(),
                    }
                );
                let rendered = self.host_gap(what, span);
                // F29: as at a direct host call, the census goes on into the
                // arguments of one reached through a blanket impl.
                self.census_walk(argument_ids, depth);
                rendered
            }
        }
    }

    /// The function id one emitted instance name belongs to, so a dispatched
    /// call can render its arguments against that member's conventions.
    fn instance_target(&self, name: &str) -> Option<Id> {
        self.instances
            .iter()
            .find(|(_, reserved)| reserved.name == name)
            .map(|((id, _), _)| *id)
            .or_else(|| {
                self.default_instances
                    .iter()
                    .find(|(_, reserved)| reserved.name == name)
                    .map(|((id, _), _)| *id)
            })
    }

    /// Emits a trait DEFAULT body specialized for one concrete type, keyed by
    /// (default, that type) so each pairing is emitted once. While the body is
    /// walked `current_self_type` is the concrete type, so its `self.method()`
    /// calls re-dispatch there, and the substitution binds the TRAIT's own
    /// generic parameters to the arguments this type implements it at (B58).
    fn default_instance(
        &mut self,
        default_id: Id,
        type_id: TypeId,
        own_generic_values: &[TypeId],
        span: Span,
    ) -> Result<String, Error> {
        let type_id = self.concrete(type_id);
        // F34: a default with generic parameters of its OWN (`map<U>`) is one
        // instance per binding of them, as well as per receiver type.
        let own = self.own_generic_entries(default_id, own_generic_values);
        let mut key_text = self.type_key(type_id);
        for (_, value) in &own {
            key_text.push('|');
            key_text.push_str(&self.type_key(*value));
        }
        let key = (default_id, key_text);
        if let Some(reserved) = self.default_instances.get(&key) {
            return Ok(reserved.name.clone());
        }
        let function = self
            .program
            .functions
            .get(&default_id)
            .cloned()
            .ok_or_else(|| unsupported("an unresolved trait default", span))?;
        let sequence = self
            .default_instances
            .keys()
            .filter(|(id, _)| *id == default_id)
            .count();
        let name = format!("{}_{}_d{sequence}", sanitize(function.name), default_id.0);
        let slot = self.next_function_slot;
        self.next_function_slot += 1;
        self.reserve_instance_contexts(&name, format!("{}:default:{}", default_id.0, key.1));
        self.default_instances.insert(
            key,
            Reserved {
                name: name.clone(),
                slot,
            },
        );
        // The trait's arguments for THIS type, and the default's own, are the
        // binding the body runs under — COMPOSED onto the caller's, as
        // [`Self::ensure_function`] composes, never in place of it (F71). The
        // receiver is resolved at its head alone, so a receiver built in a
        // generic body — `s.derive(..).switch(..)` inside `fun switch_to<.., S:
        // Source<T>, ..>`, a `Switch<Derive<S, ..>, ..>` — reaches the body
        // still written in the CALLER's binders, and the trait's bindings are
        // read off it in those terms. Replaced, the caller's `S` was gone and
        // `.cell()` was refused as "an unbound generic type parameter
        // (parameter 3 of `switch_to`)". Reachable is not keyed: the instance
        // is keyed by the receiver resolved under the caller (above), and the
        // default's own entries win over any caller entry they share.
        let mut substitution = self.current_substitution.clone();
        substitution.extend(self.trait_parameter_substitution(default_id, type_id));
        substitution.extend(own);
        let saved_self = self.current_self_type.replace(type_id);
        let self_traits = self.self_traits_of(default_id);
        let saved_traits = std::mem::replace(&mut self.current_self_traits, self_traits);
        let saved = std::mem::replace(&mut self.current_substitution, substitution);
        // B743: the default's OWN instance record, never the caller's. A trait
        // default is emitted once per receiver type, from whichever body reaches
        // it first, and that body's record answered "async" for it whenever the
        // caller was async — `.width(..)` first reached inside an awaiting
        // `check` was an `async fn` its synchronous call sites did not await.
        let saved_instance = self.enter_instance(default_id, Vec::new());
        let emitted = self
            .function_body(&function, function.name_span, false, &name)
            .map_err(|error| self.locate_refusal(error, function.id));
        self.restore_instance(saved_instance);
        self.current_substitution = saved;
        self.current_self_traits = saved_traits;
        self.current_self_type = saved_self;
        self.functions.insert(slot, emitted?);
        Ok(name)
    }

    /// F118: `std::tuple`'s readers natively, against the receiver's
    /// concrete arity in this instance — the JS emitter's
    /// `emit_tuple_intrinsic` over a real Rust tuple. `len` is the arity, `keys`
    /// a [`vilan_rt::TupleKey`] per position, `entries` a `(key, copy)` pair
    /// per position, and `get` a copy of the element a key names at the type
    /// the call answers ([`vilan_rt::tuple_get`]: a key is a VALUE, so the
    /// position is read at run time). The receiver is read through a
    /// reference, evaluated once.
    /// A172: `list.to_array()` — `<[_; N]>::try_from(..).ok()` over a copy of
    /// the list (Rust's `TryFrom<Vec<T>> for [T; N]`, no `Copy` asked of the
    /// element), with `N` the call's own `const N` under this instance: the
    /// written argument (`to_array<2>()`) or the analyzer's record for the
    /// call (the expected type's length), resolved through the active
    /// substitution. The element is left to rustc, which reads it off the
    /// list.
    fn list_to_array(
        &mut self,
        argument_ids: &[Id],
        call: Option<Id>,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let Some(&receiver) = argument_ids.first() else {
            return Err(unsupported("a `to_array` with no receiver", span));
        };
        let call_id = call.and_then(|call| match self.program.entity_map.get(&call) {
            Some(&Expr::Call(call_id)) => Some(call_id),
            _ => None,
        });
        let binder = call_id
            .and_then(|call_id| self.program.function_calls.get(&call_id))
            .and_then(|function_call| {
                match self.program.entity_map.get(&function_call.subject_id) {
                    Some(Expr::Local(callee_id)) => self.program.external_functions.get(callee_id),
                    _ => None,
                }
            })
            .and_then(|external| external.generic_parameter_constraint_ids.first().copied());
        let bound = call_id.and_then(|call_id| {
            let function_call = self.program.function_calls.get(&call_id)?;
            function_call
                .generic_argument_ids
                .first()
                .copied()
                .or_else(|| {
                    self.program
                        .own_generic_call_bindings
                        .get(&call_id)
                        .and_then(|values| values.first().copied())
                })
                .or_else(|| {
                    let binder = binder?;
                    [call?, call_id].iter().find_map(|key| {
                        self.program
                            .method_call_substitution
                            .get(key)
                            .and_then(|substitution| substitution.get(&binder).copied())
                    })
                })
        });
        let Some(length) = bound.and_then(|bound| {
            let resolved = self.deeply_resolved(bound);
            self.program.type_id_to_type_map.array_length(resolved)
        }) else {
            return Err(unsupported(
                "a `to_array` whose length is not fixed here",
                span,
            ));
        };
        let receiver_text =
            self.expecting_nothing(|emitter| emitter.expression(receiver, depth))?;
        Ok(format!(
            "<[_; {length}]>::try_from(({receiver_text}).to_vec()).ok()"
        ))
    }

    fn tuple_intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        argument_ids: &[Id],
        call: Option<Id>,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let Some(&receiver) = argument_ids.first() else {
            return Err(unsupported("a tuple reader with no receiver", span));
        };
        let receiver_text =
            self.expecting_nothing(|emitter| emitter.expression(receiver, depth))?;
        if matches!(intrinsic, Intrinsic::TupleGet) {
            let Some(&key) = argument_ids.get(1) else {
                return Err(unsupported("a tuple `get` with no key", span));
            };
            let key_text = self.expecting_nothing(|emitter| emitter.value_of(key, depth))?;
            // The element's type, as the call answers it under this instance —
            // `get<U>`'s own `U`, which the analyzer records per call (a call
            // through a tuple-bounded generic records no type of its own) —
            // named when it renders, else left to rustc's inference from the
            // position.
            let call_id = call.and_then(|call| match self.program.entity_map.get(&call) {
                Some(&Expr::Call(call_id)) => Some(call_id),
                _ => None,
            });
            let element = call_id
                .and_then(|call_id| self.program.own_generic_call_bindings.get(&call_id))
                .and_then(|values| values.first().copied())
                .or_else(|| call.and_then(|call| self.type_of(call)))
                .map(|type_id| self.deeply_resolved(type_id))
                .filter(|type_id| self.is_grounded(*type_id))
                .and_then(|type_id| self.rust_type(type_id, span).ok());
            let turbofish = element
                .map(|element| format!("::<{element}>"))
                .unwrap_or_default();
            return Ok(format!(
                "vilan_rt::tuple_get{turbofish}(&({receiver_text}), {key_text})"
            ));
        }
        // A tuple LITERAL records no type of its own; its arity is its
        // element count where no element spreads.
        let literal_arity = match self.program.entity_map.get(&receiver) {
            Some(Expr::Tuple(elements))
                if !elements
                    .iter()
                    .any(|element| self.program.spread_elements.contains(element)) =>
            {
                Some(elements.len())
            }
            _ => None,
        };
        let arity = self
            .settled_value_type(receiver)
            .and_then(|type_id| self.tuple_family(type_id))
            .map(|family| family.len())
            .or(literal_arity)
            .ok_or_else(|| {
                unsupported("a tuple reader over a receiver of unresolved arity", span)
            })?;
        Ok(match intrinsic {
            Intrinsic::TupleLen => format!("{{ let _ = &({receiver_text}); {arity}usize }}"),
            Intrinsic::TupleKeys => {
                let keys: Vec<String> = (0..arity)
                    .map(|at| format!("vilan_rt::TupleKey({at})"))
                    .collect();
                format!("{{ let _ = &({receiver_text}); ({},) }}", keys.join(", "))
            }
            _ => {
                let pairs: Vec<String> = (0..arity)
                    .map(|at| format!("(vilan_rt::TupleKey({at}), (__tuple.{at}).clone())"))
                    .collect();
                format!(
                    "{{ let __tuple = &({receiver_text}); ({},) }}",
                    pairs.join(", ")
                )
            }
        })
    }

    /// F118: the slots of what `keys()` or `entries()` answers over a
    /// tuple receiver, where the call itself carries no type — a call
    /// through a tuple-bounded generic (`self.keys()` in std's blankets)
    /// records none. Slot `i` is `TupleKey<T, E_i>` (or `(TupleKey<T, E_i>,
    /// E_i)`), `E_i` the receiver's element there — the signature
    /// `(U in Self: TupleKey<Self, U>)` mapped over this instance's tuple.
    fn tuple_reader_family(
        &mut self,
        iterable: Id,
    ) -> Option<Vec<(TypeId, Vec<(TypeId, TypeId)>)>> {
        let Some(&Expr::Call(call_id)) = self.program.entity_map.get(&iterable) else {
            return None;
        };
        let call = self.program.function_calls.get(&call_id)?.clone();

        let member = match self.program.generic_dispatch.get(&call_id) {
            Some(GenericDispatch::OnConstraint(_, member) | GenericDispatch::OnType(_, member)) => {
                *member
            }
            None => match self.program.entity_map.get(&call.subject_id) {
                Some(Expr::Local(target)) => match self.program.intrinsics.get(target) {
                    Some(Intrinsic::TupleKeys) => "keys",
                    Some(Intrinsic::TupleEntries) => "entries",
                    _ => return None,
                },
                _ => return None,
            },
        };
        let entries = match member {
            "keys" => false,
            "entries" => true,
            _ => return None,
        };
        let receiver = *call.argument_ids.first()?;
        let receiver_type = self.settled_value_type(receiver)?;
        let receiver_type = self.deeply_resolved(receiver_type);
        let family = self.tuple_family(receiver_type)?;
        let key_struct = self
            .program
            .structs
            .iter()
            .find(|(_, declaration)| declaration.name == "TupleKey" && declaration.external)
            .map(|(id, _)| *id)?;
        Some(
            family
                .into_iter()
                .map(|(element, bindings)| {
                    let key = self.mint(Type::Struct(key_struct, vec![receiver_type, element]));
                    let slot = if entries {
                        self.mint(Type::Tuple(vec![key, element], TupleLabels::NONE))
                    } else {
                        key
                    };
                    (slot, bindings)
                })
                .collect(),
        )
    }

    /// F118: a `for` over a TUPLE — `for key in self.keys()`, the walk std's
    /// tuple blankets (`compare`, `debug`) take — UNROLLED, one body per
    /// position, each emitted with the binder bound at that position's own
    /// type, as [`Self::tuple_comprehension`] unrolls a comprehension: a tuple
    /// is heterogeneous and the body was checked once, at the element
    /// template. The walk is a labelled block and each position's body one
    /// inside it, so `jump break` leaves the walk and `jump continue` the
    /// position ([`Self::loop_jumps`]).
    fn for_each_tuple(
        &mut self,
        iterable: Id,
        family: Vec<(TypeId, Vec<(TypeId, TypeId)>)>,
        item: Option<Id>,
        statements: &[Id],
        tail: Id,
        depth: usize,
    ) -> Result<String, Error> {
        let source = self.consumed_value_of(iterable, depth)?;
        let walk = self.tuple_walks;
        self.tuple_walks += 1;
        let walk_label = format!("'__walk{walk}");
        let pad = Self::indent(depth);
        let inner_pad = Self::indent(depth + 1);
        let mut out = format!(
            "{walk_label}: {{
{inner_pad}let __walked{walk} = {source};
"
        );
        for (slot, (element, family_bindings)) in family.into_iter().enumerate() {
            let mut entries = family_bindings;
            let binds = match item {
                Some(item) => {
                    if let Some(binder_type) = self
                        .program
                        .variables
                        .get(&item)
                        .map(|variable| variable.type_id)
                    {
                        entries.push((binder_type, element));
                        self.bind_generics_against(binder_type, element, &mut entries);
                    }
                    format!("let {} = __walked{walk}.{slot}; ", self.binding_name(item))
                }
                None => String::new(),
            };
            let slot_label = format!("'__walk{walk}_{slot}");
            let saved = self.enter_substitution(entries);
            self.loop_jumps
                .push(Some((walk_label.clone(), slot_label.clone())));
            let mut body = String::new();
            let emitted = self.emit_block(statements, tail, &mut body, depth + 2);
            self.loop_jumps.pop();
            self.current_substitution = saved;
            emitted?;
            let _ = write!(
                out,
                "{inner_pad}{slot_label}: {{
{inner_pad}    {binds}
{body}{inner_pad}}}
"
            );
        }
        let _ = write!(out, "{pad}}}");
        Ok(out)
    }

    fn emit_intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        argument_ids: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let call = self.intrinsic_call.take();
        if matches!(
            intrinsic,
            Intrinsic::TupleLen
                | Intrinsic::TupleKeys
                | Intrinsic::TupleEntries
                | Intrinsic::TupleGet
        ) {
            return self.tuple_intrinsic(intrinsic, argument_ids, call, depth, span);
        }
        if matches!(intrinsic, Intrinsic::ListToArray) {
            return self.list_to_array(argument_ids, call, depth, span);
        }
        // B711 S3a: a `MaybeKey`'s continuations and `option_some`'s key.
        if matches!(
            intrinsic,
            Intrinsic::MaybeKeyGet
                | Intrinsic::MaybeKeyView
                | Intrinsic::MaybeKeyChange
                | Intrinsic::MaybeKeyPut
                | Intrinsic::OptionSomeKey
                | Intrinsic::PositionKey
                | Intrinsic::EntryKey
        ) {
            return self.maybe_key_intrinsic(intrinsic, argument_ids, call, depth, span);
        }
        // B711 S1c: a tuple key's position.
        if matches!(intrinsic, Intrinsic::TupleKeyIndex) {
            let Some(&key) = argument_ids.first() else {
                return Err(unsupported("a tuple key's `index` with no key", span));
            };
            let key_text = self.expecting_nothing(|emitter| emitter.value_of(key, depth))?;
            return Ok(format!("({key_text}).0"));
        }
        // Argument 0 of an intrinsic is its RECEIVER, and every arm below
        // renders it as a place (`&`, `&mut`, or a method receiver). The rest
        // are values.
        // F?1 (native-54's find): `Option::take` and `Option::replace` write
        // their receiver too. Rendered through the reading arm, a receiver
        // that lives in a cell — a module-level binding's `thread_local!`, a
        // captured binding, a `Shared` view's field — was a COPY out of it, so
        // `module_maybe.take()` answered the value and left the binding
        // holding it (JS: `None` after the take).
        let mutating = mutates_its_receiver(intrinsic)
            || matches!(intrinsic, Intrinsic::OptionTake | Intrinsic::OptionReplace);
        // F30: a mutating receiver that lives in a CELL holds a borrow of it
        // for the whole call, and Rust evaluates the receiver BEFORE the
        // arguments — so `counts.push(counts.len())` met its own live borrow
        // and panicked where the JS backend prints an answer (JS has no borrow
        // to collide with: its receiver is a reference). The arguments are
        // hoisted into `let`s, which puts every read of the cell before the
        // borrow is taken; the block is an expression, so the call site is
        // unchanged. The block also ENDS the borrow (F62): a temporary in a
        // block's tail is dropped with the block (edition 2024), so
        // `cell.write().items.pop().unwrap_or(0) + cell.read().n` reads the
        // cell after the pop rather than under its `borrow_mut` — which is why
        // a receiver-only call takes the block too.
        if mutating
            && !argument_ids.is_empty()
            && argument_ids
                .first()
                .is_some_and(|receiver| self.place_lives_in_a_cell(*receiver))
        {
            let mut prelude = String::new();
            let mut arguments = Vec::new();
            for (index, argument) in argument_ids.iter().enumerate().skip(1) {
                // A mutating intrinsic STORES its arguments (an insert's key and
                // value), so each is a consuming position.
                let value = self.consumed_value_of_expecting(*argument, None, depth)?;
                let name = format!("__borrowed{index}");
                let _ = write!(prelude, "let {name} = {value}; ");
                arguments.push(name);
            }
            let receiver = self.mutable_place(argument_ids[0], depth)?;
            arguments.insert(0, receiver);
            let rendered = self.intrinsic(intrinsic, arguments, span)?;
            return Ok(format!("{{ {prelude}{rendered} }}"));
        }
        // B705: a mutating receiver over a plain local whose OTHER arguments
        // read the same binding — `next.insert(next.position(..).unwrap_or(
        // next.len()), x)`, `map.insert(k, map.len())`. The lowering is a free
        // function taking `&mut receiver` first, and Rust's two-phase borrow
        // covers only a method's autoref, so the reads met the live `&mut`
        // (E0502) where the JS backend reads the list before it inserts. The
        // arguments are hoisted ahead of the borrow, in order, as F30 hoists
        // them for a cell.
        if mutating
            && let Some(receiver_root) = argument_ids
                .first()
                .and_then(|receiver| self.root_binding_of_place(*receiver))
            && argument_ids
                .iter()
                .skip(1)
                .any(|argument| self.reads_binding(*argument, receiver_root))
        {
            let mut prelude = String::new();
            let mut arguments = Vec::new();
            for (index, argument) in argument_ids.iter().enumerate().skip(1) {
                let value = self.consumed_value_of_expecting(*argument, None, depth)?;
                let name = format!("__borrowed{index}");
                let _ = write!(prelude, "let {name} = {value}; ");
                arguments.push(name);
            }
            let receiver = self.mutable_receiver(argument_ids[0], depth)?;
            arguments.insert(0, receiver);
            let rendered = self.intrinsic(intrinsic, arguments, span)?;
            return Ok(format!("{{ {prelude}{rendered} }}"));
        }
        // F49/F103: a READING intrinsic over a place in a boxed binding —
        // `log.lines.len()`, `seen.contains(x)` — reads it through a VIEW of
        // the cell for the call ([`Self::cell_view_place`]) instead of copying
        // the whole value out of it first. The other arguments are values,
        // hoisted ahead of the view; none of these intrinsics runs user code.
        //
        // F114: the same view serves a spine over a `Shared` VIEW —
        // `cell.read().items.len()` had copied the whole list out of the
        // cell's borrow (`read_with(|view| view.items.clone())`) to count it.
        if !mutating
            && reads_its_receiver_in_place(intrinsic)
            && argument_ids
                .first()
                .is_some_and(|receiver| self.is_a_cell_read_place(*receiver))
        {
            let mut prelude = String::new();
            let mut view_borrows = String::new();
            let mut views = 0;
            let mut arguments = Vec::new();
            let Some(receiver) = self.cell_view_place(
                argument_ids[0],
                depth,
                &mut prelude,
                &mut view_borrows,
                &mut views,
                true,
            )?
            else {
                return Err(unsupported("a cell view over no boxed binding", span));
            };
            arguments.push(receiver);
            for (index, argument) in argument_ids.iter().enumerate().skip(1) {
                let expecting = self.intrinsic_argument_expectation(intrinsic, index);
                let value = self.value_of_expecting(*argument, expecting, depth)?;
                let name = format!("__borrowed{index}");
                let _ = write!(prelude, "let {name} = {value}; ");
                arguments.push(name);
            }
            let rendered = self.intrinsic(intrinsic, arguments, span)?;
            return Ok(format!("{{ {prelude}{view_borrows}{rendered} }}"));
        }
        // F143: a READING intrinsic's receiver over a module-level `mut`
        // binding — `names.contains(rename())`, `log.items.get(index())` — is
        // copied out of its `thread_local!` cell AFTER the other arguments
        // when one of them runs code (any call can reach the binding), as a
        // captured binding's view above is taken last and as the JS backend
        // reads the receiver.
        if !mutating
            && reads_its_receiver_in_place(intrinsic)
            && argument_ids.first().is_some_and(|receiver| {
                let place = match self.program.entity_map.get(receiver) {
                    Some(&Expr::Reference(operand, _)) => operand,
                    _ => *receiver,
                };
                !self.is_natively_copy(place)
                    && self.module_place_subscripts_run_code(place) == Some(false)
            })
            && argument_ids
                .iter()
                .skip(1)
                .any(|argument| !self.runs_no_code(*argument))
        {
            let mut prelude = String::new();
            let mut arguments = Vec::new();
            for (index, argument) in argument_ids.iter().enumerate().skip(1) {
                let expecting = self.intrinsic_argument_expectation(intrinsic, index);
                let value = self.value_of_expecting(*argument, expecting, depth)?;
                let name = format!("__borrowed{index}");
                let _ = write!(prelude, "let {name} = {value}; ");
                arguments.push(name);
            }
            let expecting = self.intrinsic_argument_expectation(intrinsic, 0);
            let saved = std::mem::replace(&mut self.expected_type, expecting);
            let receiver = self.expression(argument_ids[0], depth);
            self.expected_type = saved;
            arguments.insert(0, receiver?);
            let rendered = self.intrinsic(intrinsic, arguments, span)?;
            return Ok(format!("{{ {prelude}{rendered} }}"));
        }
        // F42: the expectation in force here is the one for the intrinsic's
        // RESULT, and an argument is not its result. Rendered under it, the
        // argument of `Shared::new(Map::new())` in a field typed
        // `Shared<Map<Hash, usize>>` matched `Map<K, V>` against the `Shared`,
        // closed nothing, and `KeyedCell::new` was refused for `Map`'s unbound
        // `V`. Each argument takes the expectation its intrinsic gives it.
        let mut arguments = Vec::new();
        for (index, argument) in argument_ids.iter().enumerate() {
            let expecting = self.intrinsic_argument_expectation(intrinsic, index);
            arguments.push(if index == 0 && matches!(intrinsic, Intrinsic::SharedNew) {
                // B483 (R-c): `Shared::new(own value)` is a CONSTRUCTOR, not a
                // method — its argument 0 is the value the cell keeps, and a
                // place the caller still reads afterwards is copied in (rule 1)
                // rather than moved out from under the caller.
                let saved = std::mem::replace(&mut self.expected_type, expecting);
                let rendered = self.consumed_value_of(*argument, depth);
                self.expected_type = saved;
                rendered?
            } else if index == 0 {
                if mutating {
                    self.mutable_receiver(*argument, depth)?
                } else {
                    let saved = std::mem::replace(&mut self.expected_type, expecting);
                    let rendered = self.expression(*argument, depth);
                    self.expected_type = saved;
                    rendered?
                }
            } else if mutating {
                self.consumed_value_of_expecting(*argument, None, depth)?
            } else {
                self.value_of_expecting(*argument, expecting, depth)?
            });
        }
        self.intrinsic(intrinsic, arguments, span)
    }

    /// B711 S3a: `k.get(&s)`, `k.view(&s, body)`, `k.change(&mut s, body)`,
    /// `k.put(&mut s, v)` over the key's [`vilan_rt::MaybeAccess`], and
    /// `option_some<T>()`'s key literal. The key's access and the third
    /// argument are settled BEFORE the subject is borrowed — a closure that
    /// reads the subject copies it where it is made, and a key the subject
    /// holds is read before the subject is lent — so the call borrows only
    /// the subject. A literal key lends its per-thread value, copying nothing.
    fn maybe_key_intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        argument_ids: &[Id],
        call: Option<Id>,
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        if matches!(intrinsic, Intrinsic::OptionSomeKey) {
            let call = call.ok_or_else(|| unsupported("`option_some` outside a call", span))?;
            let option = self
                .program
                .option_enum_id
                .ok_or_else(|| unsupported("`option_some` without `std::option`", span))?;
            let (kind, arguments) = self.key_type_arguments(call, span)?;
            return self.key_literal_of(
                kind,
                &arguments,
                &[KeyLiteralStep::Variant(option, 0, 0)],
                depth,
                span,
            );
        }
        // S3b: `list_at<E>(at)` / `array_at<E, N>(at)` — the one position
        // step, rooted at the collection, holding the argument.
        if matches!(intrinsic, Intrinsic::PositionKey | Intrinsic::EntryKey) {
            let call =
                call.ok_or_else(|| unsupported("a key step intrinsic outside a call", span))?;
            let operand = *argument_ids
                .first()
                .ok_or_else(|| unsupported("a key step intrinsic without its value", span))?;
            let step = if matches!(intrinsic, Intrinsic::PositionKey) {
                KeyLiteralStep::Position(operand)
            } else {
                KeyLiteralStep::Entry(operand)
            };
            let (kind, arguments) = self.key_type_arguments(call, span)?;
            return self.key_literal_of(kind, &arguments, &[step], depth, span);
        }
        let [key, subject, rest @ ..] = argument_ids else {
            return Err(unsupported("a `MaybeKey` call without its subject", span));
        };
        // S3b: a LITERAL holding a value step is walked in place, the
        // hand-written `match` its steps spell over the values it holds: no
        // key, path or access is built for the call.
        if let Some(steps) = self
            .key_literal_steps(*key)
            .filter(|steps| vilan_core::analyzer::key_operands(steps).next().is_some())
        {
            return self
                .maybe_key_literal_in_place(intrinsic, *key, &steps, *subject, rest, depth, span);
        }
        let mut prelude = String::new();
        let key_text = self.expecting_nothing(|emitter| emitter.expression(*key, depth))?;
        let access = match self.lent_key_literal(&key_text) {
            Some(lent) => format!("&{lent}.{KEY_ACCESS}"),
            None => {
                let _ = write!(
                    prelude,
                    "let __access = ({key_text}).{KEY_ACCESS}.clone(); "
                );
                "&__access".to_string()
            }
        };
        let third = match (intrinsic, rest.first()) {
            (Intrinsic::MaybeKeyGet, _) => None,
            (Intrinsic::MaybeKeyPut, Some(value)) => {
                let value = self.consumed_value_of_expecting(*value, None, depth)?;
                let _ = write!(prelude, "let __value = {value}; ");
                Some("__value".to_string())
            }
            (_, Some(body)) => {
                let body = self.expecting_nothing(|emitter| emitter.value_of(*body, depth))?;
                let _ = write!(prelude, "let __body = {body}; ");
                Some("&*__body".to_string())
            }
            _ => return Err(unsupported("a `MaybeKey` call without its argument", span)),
        };
        let subject_text = self.expecting_nothing(|emitter| emitter.expression(*subject, depth))?;
        let function = match intrinsic {
            Intrinsic::MaybeKeyGet => "maybe_get",
            Intrinsic::MaybeKeyView => "maybe_view",
            Intrinsic::MaybeKeyChange => "maybe_change",
            _ => "maybe_put",
        };
        let call_text = match third {
            Some(third) => format!("vilan_rt::{function}({access}, {subject_text}, {third})"),
            None => format!("vilan_rt::{function}({access}, {subject_text})"),
        };
        if prelude.is_empty() {
            return Ok(call_text);
        }
        Ok(format!("{{ {prelude}{call_text} }}"))
    }

    /// B711 S3b: a `MaybeKey` continuation through a key LITERAL that holds a
    /// value step (`Doc.tags[i].get(&d)`), in place: the literal's values,
    /// then the continuation's own argument, then the subject, each settled
    /// in a `let` in the order they are written, and the literal's probe over
    /// the subject.
    fn maybe_key_literal_in_place(
        &mut self,
        intrinsic: Intrinsic,
        key: Id,
        steps: &[KeyLiteralStep],
        subject: Id,
        rest: &[Id],
        depth: usize,
        span: Span,
    ) -> Result<String, Error> {
        let (_, arguments) = self.key_type_arguments(key, span)?;
        let root = *arguments
            .first()
            .ok_or_else(|| unsupported("a `MaybeKey` with no root type", span))?;
        let mut prelude = self.key_operand_bindings(steps, depth)?;
        match (intrinsic, rest.first()) {
            (Intrinsic::MaybeKeyGet, _) => {}
            (Intrinsic::MaybeKeyPut, Some(value)) => {
                let value = self.consumed_value_of_expecting(*value, None, depth)?;
                let _ = write!(prelude, "let __value = {value}; ");
            }
            (_, Some(body)) => {
                let body = self.expecting_nothing(|emitter| emitter.value_of(*body, depth))?;
                let _ = write!(prelude, "let __body = {body}; ");
            }
            _ => return Err(unsupported("a `MaybeKey` call without its argument", span)),
        }
        let mutable = matches!(
            intrinsic,
            Intrinsic::MaybeKeyChange | Intrinsic::MaybeKeyPut
        );
        let subject_text = self.expecting_nothing(|emitter| emitter.expression(subject, depth))?;
        let root_type = self.rust_type(root, span)?;
        let borrow = if mutable { "&mut " } else { "&" };
        let _ = write!(
            prelude,
            "let subject: {borrow}{root_type} = {subject_text}; "
        );
        let probe = self.maybe_key_probe(root, steps, mutable, span)?;
        let walk = match intrinsic {
            Intrinsic::MaybeKeyGet => format!("({probe}).cloned()"),
            Intrinsic::MaybeKeyPut => format!(
                "match {probe} {{ Some(__place) => {{ *__place = __value; true }} None => false }}"
            ),
            _ => format!(
                "match {probe} {{ Some(__place) => {{ (&*__body)(__place); true }} None => false }}"
            ),
        };
        Ok(format!("{{ {prelude}{walk} }}"))
    }

    /// The type an intrinsic's argument at `index` is expected to have, read
    /// off the expectation for the intrinsic's result (F42).
    ///
    /// Only a constructor relates the two: `Shared::new(value)` answers a
    /// `Shared<T>`, so its value is expected at the `T` of the `Shared` the
    /// position wants — which is the position a generic call inside it (a
    /// `Map::new()`, a `SignalCell::new([])`) closes its open bindings from.
    /// Every other intrinsic's argument is a receiver or an operand whose type
    /// the result says nothing about, so it is rendered expecting nothing, as a
    /// call's written arguments are.
    fn intrinsic_argument_expectation(&self, intrinsic: Intrinsic, index: usize) -> Option<TypeId> {
        match (intrinsic, index) {
            (Intrinsic::SharedNew, 0) => match self.resolve(self.expected_type?)? {
                Type::Struct(_, arguments) => arguments.first().copied(),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether a place's ROOT is a binding that lives in a cell — a boxed
    /// binding (R3's `Captured`) or a module-level one (F30's `thread_local!`).
    /// Mutating one takes a borrow that lives to the end of the statement, so a
    /// second read of the same binding in the same statement has to happen
    /// first.
    fn place_lives_in_a_cell(&self, id: Id) -> bool {
        match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) => {
                self.boxed.contains(binding) || self.module_bindings.contains(binding)
            }
            // F62: a place reached through a `Shared`'s WRITE view is behind
            // the cell's `borrow_mut` — `cell.write().items.push(..)`,
            // `cell.write().n = ..` — which is the same live borrow.
            Some(Expr::Call(call_id)) => self
                .shared_view_of_call(*call_id)
                .is_some_and(|(_, writes)| writes),
            Some(
                Expr::Field(subject, _, _)
                | Expr::Index(subject, _)
                | Expr::TupleIndex(subject, _, _)
                | Expr::Reference(subject, _),
            ) => self.place_lives_in_a_cell(*subject),
            // F124: the place a `borrows` call hands back over a cell's
            // borrow — `same(c) /= 10` with `c` a handle on a promoted root —
            // borrows the cell for the statement, so the value it re-reads is
            // settled first.
            Some(Expr::Dereference(inner)) => match self.program.entity_map.get(inner) {
                Some(Expr::Call(call_id)) if self.is_a_view_call(*inner) => self
                    .program
                    .function_calls
                    .get(call_id)
                    .is_some_and(|call| {
                        call.argument_ids
                            .iter()
                            .any(|argument| self.place_lives_in_a_cell(*argument))
                    }),
                _ => false,
            },
            _ => false,
        }
    }

    /// A place the program is about to MUTATE — through an intrinsic's
    /// receiver, through a `&mut` parameter, through an assignment, or through
    /// a `&mut` the source wrote.
    ///
    /// Two binding shapes differ from [`Self::expression`], and for one reason:
    /// both live in a CELL, and a read of a cell answers a VALUE. That is right
    /// for a value and silently wrong for a place, because the mutation then
    /// lands in a temporary copy that is dropped at the end of the statement.
    ///
    /// * a BOXED binding (R3's `Captured` cell): `board.vl`'s
    ///   `mut seen: List<i32> = []` is captured by a subscriber, and
    ///   `seen.push(value)` pushed into a COPY, so the program printed `0 0`
    ///   where the JS backend printed `2 2`.
    /// * a MODULE-LEVEL binding (F30, the same class at module scope): the
    ///   `thread_local!` read answers `cell.get()`, so `counts.push(x)` on a
    ///   module-level `let mut counts: List<i32>` pushed into a temporary and
    ///   the program printed `0` where the JS backend printed `2`. It was
    ///   invisible only because every mutated module binding in the estate held
    ///   a `Shared`, whose copy is the same cell.
    ///
    /// The spine is walked rather than only its root: `counter.n = 7` and
    /// `counts[0] = 5` name the cell through a field and an index, and a place
    /// is only a place if every node between the root and the write is one.
    /// `RefMut` derefs both ways, so a field, an index and a `&mut` all reach
    /// through it the way they reach through the value itself.
    /// [`Self::mutable_place`] as the RECEIVER of a mutating intrinsic, which
    /// the intrinsic borrows `&mut` itself: a binding that is already a `&mut`
    /// loan (`update(|&mut list| list.push(x))`'s `list`) is dereferenced, so
    /// the borrow is a reborrow of its target rather than a `&mut &mut` rustc
    /// only takes from a `mut` binding.
    fn mutable_receiver(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        let place = self.mutable_place(id, depth)?;
        if self.names_a_mutable_loan(id) {
            return Ok(format!("(*{place})"));
        }
        Ok(place)
    }

    fn mutable_place(&mut self, id: Id, depth: usize) -> Result<String, Error> {
        // `boxed_emitted` is deliberately NOT written here: C15's count measures
        // what the walk EMITTED as a `Captured` cell, which is the DECLARATION's
        // record, and a use cannot precede one.
        match self.program.entity_map.get(&id).cloned() {
            Some(Expr::Local(binding)) if self.boxed.contains(&binding) => {
                Ok(format!("{}.borrow_mut()", self.binding_name(binding)))
            }
            Some(Expr::Local(binding)) if self.module_bindings.contains(&binding) => {
                // The handle is COPIED out of the `thread_local!` and borrowed
                // through the copy, because a borrow of the static itself
                // cannot outlive the `with` closure it is taken in. The copy is
                // a refcount bump naming the same cell, and it lives to the end
                // of the statement, which is exactly as long as the place is
                // used for.
                let cell = self.ensure_module_binding(binding, self.span_of(id))?;
                Ok(format!("{cell}.with(|cell| cell.clone()).borrow_mut()"))
            }
            Some(Expr::Field(subject, _, index)) => {
                let subject_text = self.mutable_place(subject, depth)?;
                let field = self.field_name(subject, index, self.span_of(id))?;
                Ok(format!("{subject_text}.{field}"))
            }
            Some(Expr::Index(subject, index)) if self.program.key_subscripts.contains(&id) => {
                self.key_subscript_place(subject, index, depth, self.span_of(id))
            }
            Some(Expr::Index(subject, index)) => {
                let subject_text = self.mutable_place(subject, depth)?;
                let index_text =
                    self.expecting_nothing(|emitter| emitter.expression(index, depth))?;
                let location = self.subscript_location(id, depth)?;
                Ok(format!(
                    "(*({subject_text}).vilan_at_mut(({index_text}) as usize, {location}))"
                ))
            }
            Some(Expr::TupleIndex(subject, offset, width)) => {
                let Some(path) = self.tuple_slot_path(id, offset, width) else {
                    return Err(unsupported("a multi-slot tuple element", self.span_of(id)));
                };
                let subject_text = self.mutable_place(subject, depth)?;
                Ok(format!("{subject_text}{path}"))
            }
            // B538: a tuple target is Rust's destructuring assignment, each
            // element a PLACE — a tuple-typed binding read as a value took
            // rule 1's `.clone()`, which is no place (rustc E0070).
            Some(Expr::Tuple(elements)) => {
                let mut parts = Vec::with_capacity(elements.len());
                for element in elements {
                    parts.push(self.mutable_place(element, depth)?);
                }
                Ok(format!("({},)", parts.join(", ")))
            }
            // Everything else — the source's own `&mut` among it — is the
            // expression arm's, which reborrows a binding that is already a
            // `&mut` loan (F35) rather than taking a `&mut &mut`.
            _ => self.expression(id, depth),
        }
    }

    fn intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        arguments: Vec<String>,
        span: Span,
    ) -> Result<String, Error> {
        let mut parts = arguments.into_iter();
        let mut next = || parts.next().unwrap_or_else(|| "()".to_string());
        let rendered = match intrinsic {
            // I5 S3: a length or a position is a `usize`, which IS Rust's
            // `usize` natively, so no length below is cast and no position is
            // cast on its way into the runtime.
            Intrinsic::StrLen => format!("vilan_rt::str_len(&{})", next()),
            Intrinsic::StrTrim => format!("vilan_rt::str_trim(&{})", next()),
            Intrinsic::StrToLowercase => format!("vilan_rt::str_to_lowercase(&{})", next()),
            Intrinsic::StrToUppercase => format!("vilan_rt::str_to_uppercase(&{})", next()),
            Intrinsic::StrContains => {
                format!("vilan_rt::str_contains(&{}, &{})", next(), next())
            }
            Intrinsic::StrStartsWith => {
                format!("vilan_rt::str_starts_with(&{}, &{})", next(), next())
            }
            Intrinsic::StrEndsWith => {
                format!("vilan_rt::str_ends_with(&{}, &{})", next(), next())
            }
            Intrinsic::StrReplace => {
                format!(
                    "vilan_rt::str_replace(&{}, &{}, &{})",
                    next(),
                    next(),
                    next()
                )
            }
            Intrinsic::StrRepeat => {
                format!("vilan_rt::str_repeat(&{}, {})", next(), next())
            }
            Intrinsic::StrSplit => format!("vilan_rt::str_split(&{}, &{})", next(), next()),
            Intrinsic::StrSubstring => {
                format!(
                    "vilan_rt::str_substring(&{}, {}, {})",
                    next(),
                    next(),
                    next()
                )
            }
            Intrinsic::ParseI32 => format!("vilan_rt::parse_i32(&{})", next()),
            Intrinsic::ParseF64 => format!("vilan_rt::parse_f64(&{})", next()),
            Intrinsic::ListLen => format!("{}.len()", next()),
            Intrinsic::ListGet => format!("vilan_rt::list_get(&{}, {})", next(), next()),
            Intrinsic::ListPop => format!("vilan_rt::list_pop(&mut {})", next()),
            // Both are `[track_caller]` (debugging.md S0): the location is the
            // last argument.
            Intrinsic::ListRemove => {
                format!(
                    "vilan_rt::list_remove(&mut {}, {}, {})",
                    next(),
                    next(),
                    next()
                )
            }
            // `sort_by` answers a COPY (`own self`), and its comparator arrives
            // as an `Rc<dyn Fn>` — which implements no `Fn` trait itself, so it
            // is bound and CALLED inside a closure the runtime can take.
            // Rendered whole by `list_to_array`, which reads the call's `N`.
            Intrinsic::ListToArray => {
                return Err(unsupported("a `to_array` away from its call", span));
            }
            Intrinsic::ListSortBy => {
                let receiver = next();
                let compare = next();
                format!(
                    "{{ let compare = {compare}; \
                     vilan_rt::list_sort_by(&{receiver}, move |a, b| compare(a, b)) }}"
                )
            }
            Intrinsic::ListInsert => format!(
                "vilan_rt::list_insert(&mut {}, {}, {}, {})",
                next(),
                next(),
                next(),
                next()
            ),
            Intrinsic::SharedNew => format!("vilan_rt::Shared::new({})", next()),
            Intrinsic::SharedClone => format!("({}).clone()", next()),
            Intrinsic::SharedValue => format!("({}).get()", next()),
            // `cell.write()` reached HERE is the view used as a place —
            // `cell.write().push(x)`. The assignment form `cell.write() = v` is
            // [`Emitter::cell_write_receiver`]'s and never arrives here, which is
            // why this arm took a second argument it had nowhere to get: it
            // rendered `set(())` and wiped the cell.
            Intrinsic::SharedWrite => format!("({}).borrow_mut()", next()),
            Intrinsic::SharedIdentity => format!("({}).identity()", next()),
            Intrinsic::SharedDowngrade => format!("({}).downgrade()", next()),
            Intrinsic::WeakUpgrade => format!("({}).upgrade()", next()),
            // B739: `weak.get(): Option<&T> borrows self` — a VIEW of the
            // cell's value, never a copy (`ListCell::peek` lends its list
            // through it). `upgrade` pins the cell, `borrow` lends the value,
            // and `as_deref` answers the `Option<&T>` the source names. The
            // two guards are temporaries of the expression, so they live as
            // long as the statement that reads the view — a `match` subject's
            // whole match, which is the only place the emitter lets an
            // `Option` with a view payload stand (F21) — and that is the
            // extent `shared.vl` promises: the cell is pinned for the view's
            // extent, and a write of the cell inside it is the runtime's
            // reentrancy stop, as a read inside `update` is.
            Intrinsic::WeakGet => format!(
                "({}).upgrade().as_ref().map(vilan_rt::Shared::borrow).as_deref()",
                next()
            ),
            Intrinsic::OptionTake => format!("({}).take()", next()),
            Intrinsic::OptionReplace => format!("({}).replace({})", next(), next()),
            Intrinsic::SetNew => "vilan_rt::Set::new()".to_string(),
            Intrinsic::SetInsert => format!("{}.insert({})", next(), next()),
            Intrinsic::SetContains => format!("{}.contains(&{})", next(), next()),
            Intrinsic::SetRemove => format!("{}.remove(&{})", next(), next()),
            Intrinsic::SetLen => format!("{}.len()", next()),
            Intrinsic::MapNew => "vilan_rt::Map::new()".to_string(),
            Intrinsic::MapInsert => format!("{}.insert({}, {})", next(), next(), next()),
            Intrinsic::MapGet => format!("{}.get(&{}).cloned()", next(), next()),
            // B689: the slot lent in place. The closure arrives as an
            // `Rc<dyn Fn>`, which implements no `Fn` trait itself, so it is
            // bound and CALLED inside the `FnOnce` the runtime takes — the
            // `sort_by` comparator's shape. The key is bound first because
            // Rust evaluates the receiver's borrow before the arguments.
            // M191: `NativeMap<K, V>`, the keyed table under `HashMap`/`HashSet`.
            Intrinsic::KeyedNew => "vilan_rt::NativeMap::new()".to_string(),
            Intrinsic::KeyedInsert => {
                format!("{}.insert({}, {}, {})", next(), next(), next(), next())
            }
            Intrinsic::KeyedGet => format!("{}.get(&{}).cloned()", next(), next()),
            Intrinsic::KeyedKey => format!("{}.key(&{}).cloned()", next(), next()),
            // The slot lent in place. The closure arrives as an `Rc<dyn Fn>`,
            // which implements no `Fn` trait itself, so it is bound and CALLED
            // inside the `FnOnce` the runtime takes — the `sort_by` comparator's
            // shape. The key is bound first because Rust evaluates the
            // receiver's borrow before the arguments.
            Intrinsic::KeyedLend => {
                let receiver = next();
                let hash = next();
                let read = next();
                format!(
                    "{{ let __hash = {hash}; let __read = {read}; \
                     {receiver}.lend(&__hash, move |slot| __read(slot)) }}"
                )
            }
            // A view (`&mut Option<V>`) of the table's own slot.
            Intrinsic::KeyedSlot => {
                format!("{}.slot({}, {})", next(), next(), next())
            }
            Intrinsic::KeyedContainsKey => format!("{}.contains_key(&{})", next(), next()),
            Intrinsic::KeyedRemove => format!("{}.remove(&{})", next(), next()),
            Intrinsic::KeyedLen => format!("{}.len()", next()),
            Intrinsic::KeyedHashes => format!("{}.hashes()", next()),
            Intrinsic::KeyedKeys => format!("{}.keys()", next()),
            Intrinsic::KeyedValues => format!("{}.values()", next()),
            // The payload of an option `get_or_insert` has just made `Some`.
            Intrinsic::OptionSomeView => format!(
                "match {} {{ Some(__payload) => __payload, None => unreachable!(\"some_view on None\") }}",
                next()
            ),
            Intrinsic::MapContainsKey => format!("{}.contains_key(&{})", next(), next()),
            Intrinsic::MapRemove => format!("{}.remove(&{})", next(), next()),
            Intrinsic::MapLen => format!("{}.len()", next()),
            Intrinsic::MapKeys => format!("{}.keys()", next()),
            Intrinsic::MapValues => format!("{}.values()", next()),
            // F20: `canonical_hash(value)` — `__hash` on the JS side. The
            // receiver is the VALUE, not a place, so it is borrowed rather than
            // moved: a `Map::insert` hashes the key and then stores it.
            Intrinsic::CanonicalHash => format!("vilan_rt::canonical_hash(&{})", next()),
            // B711 S3b: an entry step's `Hash` as JSON text.
            Intrinsic::HashSpelling => {
                format!("vilan_rt::str_new(&vilan_rt::Json::json(&{}))", next())
            }
            // `hashes_equal(a, b)` — `===` on the two canonical keys, which is
            // NOT the map's own key equality. `vilan_rt::Hash` says why.
            Intrinsic::HashEq => {
                format!("vilan_rt::hashes_equal(&{}, &{})", next(), next())
            }
            // F18 slice 2: `std::json`'s six intrinsics — the four walkers, the
            // normalized kind, and the guarded parse. Each is one method on
            // `vilan_rt::json::JsonValue`, whose doc comment names the JS
            // helper it is the twin of. `kind` answers a `str` because
            // `JsonKind` is a BACKED enum and a backed enum IS its backing
            // value on both backends.
            Intrinsic::JsonField => format!("({}).field(&{})", next(), next()),
            Intrinsic::JsonTag => format!("({}).tag()", next()),
            Intrinsic::JsonElements => format!("({}).elements()", next()),
            Intrinsic::JsonIsNull => format!("({}).is_null()", next()),
            Intrinsic::JsonKind => format!("({}).kind()", next()),
            Intrinsic::TryParseJson => format!("vilan_rt::json::try_parse(&{})", next()),
            // `std::process::env(key)` — `process.env[key]`, whose absent case
            // is `undefined` and reads back as `None`. `std::env::var` answers
            // `Err` for both "not set" and "not UTF-8"; the second is
            // unreachable from a vilan `str`, which is UTF-8 by construction.
            Intrinsic::Env => format!(
                "std::env::var(&*{}).ok().map(|value| vilan_rt::str_new(&value))",
                next()
            ),
            // `std::process::args()` — `process.argv.slice(2)` (F?4).
            Intrinsic::Args => "vilan_rt::process::args()".to_string(),
            other => return self.host_gap(format!("the intrinsic `{other:?}`"), span),
        };
        Ok(rendered)
    }
}

/// How a generically dispatched member is CALLED, once resolved: the member may
/// be an intrinsic (a runtime form, not a call to an emitted function) or an
/// emitted instance. Without the distinction a generic dispatch landing on an
/// intrinsic would mint a name nothing defines.
enum NativeDispatch {
    Intrinsic(Intrinsic),
    Call(String),
    /// An `external fun` member: the DECLARATION's id, resolved against the
    /// host tables at [`Emitter::emit_dispatch`] where the call's arguments are
    /// in hand.
    Host(Id),
    /// A124 R3: a call through an OBJECT's table — the receiver's `dyn` type
    /// and the member.
    Object(TypeId, String),
}

/// Whether an intrinsic MUTATES the value its receiver names — the set whose
/// receiver has to reach a boxed binding's cell rather than a copy of its value
/// (see [`Emitter::mutable_place`]).
///
/// `Shared`'s own intrinsics are deliberately NOT here: their receiver is a
/// handle, and a copy of a handle is the same cell, so a `get()` of a boxed
/// binding holding one reaches the same place either way.
/// A write through a counted cell's own `set` — `cell.write() = v`, a boxed
/// binding, a module-level one — with its VALUE settled in a statement of its
/// own first (F83).
///
/// Rust keeps an argument's temporaries alive to the end of the enclosing
/// statement, so `(cell).set(*(cell).borrow_mut() + 1)` — what
/// `cell.write() += 1` desugars to — still held the value's `borrow_mut` when
/// `set` took its own, and every compound write through a cell died with
/// `vilan_rt::REENTRANT_READ`. A `let` drops the value's temporaries at its
/// semicolon, which is the order the language means: the right-hand side is
/// read, THEN the cell is written. F62's place-in-a-cell rule, at the `set`.
fn settled_cell_write(cell: &str, value: &str) -> String {
    format!("{{ let __assigned = {value}; {cell}.set(__assigned); }}")
}

/// How a parameter is received natively.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Receiving {
    ByValue,
    Ref,
    RefMut,
}

/// The native width of a vilan scalar primitive.
///
/// R6: `i53`/`u53` are distinct types with native widths `i64`/`u64` and the
/// documented note that their RANGE guarantee is the JS one — a program that
/// round-trips both backends behaves the same, and a native-only value outside
/// 2^53 is outside what the language promises either way.
fn scalar_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "i8" => "i8",
        "u8" => "u8",
        "i16" => "i16",
        "u16" => "u16",
        "i32" => "i32",
        "u32" => "u32",
        "i53" => "i64",
        "u53" => "u64",
        // I5: an index is the platform word natively (ruling 1). Its RANGE
        // guarantee is still the JS one, like `u53`'s (§11 Q3).
        "usize" => "usize",
        "f32" => "f32",
        "f64" => "f64",
        "str" => "vilan_rt::Str",
        _ => return None,
    })
}

/// F18: the `external struct`s `std::http` declares over `node:http`, and the
/// `vilan_rt::http` type that IS each one.
///
/// A name table rather than a per-declaration marker, for the reason the
/// executor's four handles are one: these are host types, so nothing in the
/// source says what they are made of, and the mapping is the whole of what the
/// backend knows about them. `NodeAddress` is `std::http`'s private
/// `address()` result; `Bytes` and the two codecs are `std::bytes`'s, and they
/// are in this table because the HTTP surface was the first thing to need them
/// (their runtime home is `vilan_rt::bytes` since F33).
fn http_host_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "NodeServer" => "vilan_rt::http::Server",
        "NodeAddress" => "vilan_rt::http::Address",
        "NodeRequest" => "vilan_rt::http::Request",
        "NodeResponse" => "vilan_rt::http::Response",
        "NodeSocket" => "vilan_rt::http::Socket",
        "Bytes" => "vilan_rt::bytes::Bytes",
        // F18 slice 2: `std::bytes`'s two codec classes, which live beside
        // `Bytes` in the runtime — the HTTP surface is what first needed them
        // (`Request::body` decodes the collected body).
        "TextDecoder" => "vilan_rt::bytes::TextDecoder",
        "TextEncoder" => "vilan_rt::bytes::TextEncoder",
        // F156: `std::binary`'s f64 path — a `DataView` over `bytes.buffer()`,
        // which natively is the same storage (`vilan_rt::bytes::DataView`).
        "ByteBuffer" => "vilan_rt::bytes::Bytes",
        "DataView" => "vilan_rt::bytes::DataView",
        _ => return None,
    })
}

/// F1 S1b: the `external struct`s `std::rpc`'s WebSocket client declares (and
/// `std::bytes`'s `ByteBuffer`, the `ArrayBuffer` a binary message carries),
/// and the runtime type that IS each one. Answered only for std's own
/// declarations ([`Emitter::std_declared`]).
fn ws_host_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "WebSocket" => "vilan_rt::ws::WebSocket",
        "SocketMessage" => "vilan_rt::ws::SocketMessage",
        "AbortHook" => "vilan_rt::executor::AbortHook",
        "ByteBuffer" => "vilan_rt::bytes::Bytes",
        _ => return None,
    })
}

/// F18 slice 2: the vilan type one `[extern("Number")]` JSON coercion labels
/// its result with, as a Rust scalar.
///
/// A table rather than a parse of the name's suffix, because `i53`/`u53` are
/// `i64`/`u64` natively and a suffix read would mint a type that does not
/// exist. The names are `std::json`'s own; [`scalar_type`] is the same mapping
/// for a type POSITION and this is it for a coercion's RESULT.
fn json_coercion_target(name: &str) -> Option<&'static str> {
    let labelled = name.strip_prefix("coerce_")?;
    scalar_type(labelled).filter(|rendered| *rendered != "vilan_rt::Str")
}

/// One census row from a refusal: the construct, without the boilerplate
/// sentence every refusal carries.
fn census_entry(error: &Error) -> String {
    let message = error.msg.as_str();
    let start = message
        .find("does not emit ")
        .map(|offset| offset + "does not emit ".len())
        .unwrap_or(0);
    let rest = &message[start..];
    let end = rest.find(" yet — this is").unwrap_or(rest.len());
    rest[..end].to_string()
}

/// Whether a rendered Rust type IS a counted closure (F16: every closure type is
/// `Rc<dyn Fn(..) -> ..>`), which is not `PartialEq` — so a field of this type
/// compares by `Rc::ptr_eq`, which is what `===` on a function value means.
///
/// The `contains` spelling this replaces claimed every type that MENTIONS a
/// closure: `std::reactive`'s `Owner` holds `Shared<List<|| void>>`, and its
/// emitted `PartialEq` compared two `Shared`s with `Rc::ptr_eq` — a type error,
/// where the cell's own reference equality was right there.
fn is_closure_type(rendered: &str) -> bool {
    rendered.starts_with("std::rc::Rc<dyn Fn")
}

/// Whether a rendered type mentions a closure ANYWHERE inside it, which is the
/// question `Js` and `Json` ask: there is no rendering for a function value on
/// either side (node prints `[Function: <name>]` off a name this backend cannot
/// reproduce, and `JSON.stringify` omits the key), so an aggregate that reaches
/// one refuses at run time by name rather than guessing bytes.
/// F136: a rendered two-part list (`K, V`) split at its one comma outside
/// every bracket — `None` when there is no such comma, or more than one.
fn split_at_the_top_level_comma(rendered: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut split = None;
    for (index, character) in rendered.char_indices() {
        match character {
            '<' | '(' | '[' => depth += 1,
            '>' if rendered[..index].ends_with('-') => {}
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if split.is_some() {
                    return None;
                }
                split = Some(index);
            }
            _ => {}
        }
    }
    let index = split?;
    Some((rendered[..index].trim(), rendered[index + 1..].trim()))
}

fn mentions_a_closure(rendered: &str) -> bool {
    rendered.contains("dyn Fn")
}

/// Whether a rendered type's own `PartialEq` is CELL IDENTITY, which does not
/// ask anything of what the cell holds.
///
/// `Shared<T>` and `Weak<T>` compare by `ptr_eq` for every `T` — the reference
/// equality two `Shared`s have on the JS backend, where a cell is an object —
/// so a field of one compares with `==` however deep a closure sits inside it.
/// `std::reactive`'s `Owner.cleanups: Shared<List<|| void>>` and
/// `Subscription.release: Shared<Option<|| void>>` are the two, and reading them
/// as ordinary closure-reaching fields refused eleven programs that had been
/// byte-identical.
fn compares_by_cell_identity(rendered: &str) -> bool {
    rendered.starts_with("vilan_rt::Shared<") || rendered.starts_with("vilan_rt::Weak<")
}

/// The host handle a rendered type IS, if it is one — F25's other unprintable.
///
/// A host handle has no rendering the language defines (what node prints is its
/// own object inspection), and every one of them is a path into this runtime's
/// two host modules, so the rendered type is where the fact already lives.
fn host_handle_name(rendered: &str) -> Option<&'static str> {
    const HANDLES: &[(&str, &str)] = &[
        ("vilan_rt::executor::Task", "Task"),
        ("vilan_rt::executor::Nursery", "Nursery"),
        ("vilan_rt::executor::CancelSignal", "CancelSignal"),
        ("vilan_rt::executor::TimerHandle", "TimerHandle"),
        ("vilan_rt::http::Server", "NodeServer"),
        ("vilan_rt::http::Address", "NodeAddress"),
        ("vilan_rt::http::Request", "NodeRequest"),
        ("vilan_rt::http::Response", "NodeResponse"),
        ("vilan_rt::http::Socket", "NodeSocket"),
        ("vilan_rt::bytes::Bytes", "Bytes"),
        ("vilan_rt::bytes::DataView", "DataView"),
        ("vilan_rt::crypto::NodeHash", "NodeHash"),
        ("vilan_rt::fs::RawStat", "RawStat"),
        ("vilan_rt::fs::FsOptions", "FsOptions"),
        ("vilan_rt::fs::RawEntry", "RawEntry"),
        ("vilan_rt::time::HostDate", "HostDate"),
        ("vilan_rt::ws::WebSocket", "WebSocket"),
        ("vilan_rt::ws::SocketMessage", "SocketMessage"),
        ("vilan_rt::executor::AbortHook", "AbortHook"),
        ("vilan_rt_crypto::NodeBuffer", "Buffer"),
    ];
    HANDLES
        .iter()
        .find(|(path, _)| rendered.starts_with(path))
        .map(|(_, name)| *name)
}

fn is_integer_type(rendered: &str) -> bool {
    matches!(
        rendered,
        "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64" | "usize"
    )
}

/// A vilan identifier as a Rust one. Vilan's identifier grammar is a subset of
/// Rust's already, so this only has to keep a vilan name that happens to be a
/// Rust keyword from becoming one.
///
/// **Two ways, because rustc has two kinds of keyword** (F41). Most keywords
/// are spelled as a raw identifier (`r#type`, `r#match`), which names the same
/// field on every read and write and needs no bookkeeping. Four cannot be:
/// `self`, `Self`, `super` and `crate` are PATH keywords, and rustc refuses
/// them raw ("`self` cannot be a raw identifier"). Vilan's `self` and `super`
/// are contextual, so `struct S { self: i32, super: i32 }` is a program the JS
/// backend runs — and every field access, struct literal, and rendering site
/// emits its name through THIS function, so the mangling below is what makes
/// the write and the read-back agree without a table.
///
/// A path keyword takes a trailing `_`, and so does every name that is a path
/// keyword followed by underscores only: `self` → `self_`, `self_` → `self__`,
/// `self__` → `self___`. Appending one `_` across that whole family keeps the
/// map injective — a struct holding both `self` and `self_` gets two distinct
/// Rust fields — where mangling `self` alone would collide with a vilan field
/// already spelled `self_`. The mangling never reaches a program's output: a
/// struct prints and serializes as its flat field array on both backends, so
/// no field NAME is ever rendered.
fn sanitize(name: &str) -> String {
    const RUST_KEYWORDS: &[&str] = &[
        "as", "break", "const", "continue", "dyn", "else", "enum", "extern", "false", "fn", "for",
        "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
        "static", "struct", "trait", "true", "type", "unsafe", "use", "where", "while", "async",
        "await", "box", "final", "macro", "override", "priv", "try", "typeof", "unsized",
        "virtual", "yield", "abstract", "become", "do",
    ];
    /// The keywords rustc refuses to spell raw.
    const PATH_KEYWORDS: &[&str] = &["self", "Self", "super", "crate"];
    if PATH_KEYWORDS.contains(&name.trim_end_matches('_')) {
        return format!("{name}_");
    }
    if RUST_KEYWORDS.contains(&name) {
        return format!("r#{name}");
    }
    name.replace(|c: char| !c.is_alphanumeric() && c != '_', "_")
}

/// A string literal's source text, as a Rust literal.
///
/// **The text is not the value.** An `Expr::String`'s text is the SOURCE body
/// of the literal, escapes unprocessed, and the JS emitter turns it into a
/// value with `transformer::unescape_string` before its formatter re-escapes it
/// for JavaScript. S1a wrote the text straight into a Rust literal and escaped
/// its backslashes, so `print("a\nb")` printed `a\nb` natively against the JS
/// backend's two lines — and no program in the accepted corpus carried an
/// escape, so the differential never saw it.
///
/// The escape set is `lexing::unescape_string`'s, exactly — the one decoder
/// both backends call (B652: `\x41`, `\u{1F600}` and every other escape the
/// lexer admits decode to one value; the rest are refused before code
/// generation) — and a CRLF folded to one `\n` (`windows-support.md` §2).
fn rust_string(text: &str) -> String {
    rust_literal(&unescape_string_value(text))
}

/// A string VALUE as a Rust literal — [`rust_string`] for text that is already
/// the value (a location, `dbg`'s expression text, a printer's label).
fn rust_literal(value: &str) -> String {
    let mut out = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            other if (other as u32) < 0x20 || other as u32 == 0x7f => {
                let _ = write!(out, "\\u{{{:x}}}", other as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The VALUE of a vilan string literal's body.
///
/// F26: `lexing::unescape_string` IS this function and is `pub`, so
/// the backend calls it rather than carrying a copy that drifts — a literal's
/// value must be the same value on both backends, and two implementations of
/// "what does `\\n` mean" is exactly the shape the differential can only catch
/// after it has shipped.
fn unescape_string_value(raw: &str) -> String {
    vilan_core::lexing::unescape_string(raw).into_owned()
}

fn describe(resolved: &Type) -> String {
    match resolved {
        Type::Any => "any".to_string(),
        Type::Never => "never".to_string(),
        Type::Mapped(_, _, _) => "a mapped tuple".to_string(),
        Type::Trait(_, _) => "a trait object".to_string(),
        Type::Dyn(_, _) => "a `dyn` trait object".to_string(),
        Type::Function(_) => "a function value".to_string(),
        Type::Module(_) => "a module".to_string(),
        Type::Unknown | Type::Unresolved => "an unresolved type".to_string(),
        _ => "an unsupported type".to_string(),
    }
}

/// Every binding a pattern introduces, in source order.
/// One conjunct of a let-chain head ([`Emitter::let_chain_parts`]).
#[derive(Clone, Copy)]
enum PathConjunct {
    /// A capturing `is`-test that has to hold: a `let PATTERN = SUBJECT`.
    Test(Id),
    /// Any other condition, and whether it has to hold (`true`) or fail.
    Holds(Id, bool),
}

fn collect_pattern_bindings(pattern: &ExprPattern, out: &mut Vec<Id>) {
    vilan_core::captures::pattern_bindings(pattern, out);
}

/// [`collect_pattern_bindings`] into a set — what the closure scan's
/// declared-inside side wants.
fn collect_pattern_bindings_into(pattern: &ExprPattern, out: &mut HashSet<Id>) {
    vilan_core::captures::pattern_bindings_into(pattern, out);
}

fn form_name(expr: &Expr<'_>) -> &'static str {
    match expr {
        Expr::Async(_) => "an `async` block",
        Expr::Await(_) => "an `await`",
        Expr::TryAssert(_) => "a `!` assertion",
        Expr::Lift(_, _, _) | Expr::LiftBinder | Expr::LiftRegion(_, _) => "a `?` lift",
        Expr::Destructure(_, _) => "a destructuring binding",
        Expr::Generic(_) => "a generic type reference",
        Expr::Macro => "a macro name",
        _ => "an unsupported form",
    }
}

/// The packages a program reaching `std::image` builds at `opt-level = 3` in the
/// dev profile (M185; see [`cargo_manifest`]): the core with its resampler, and
/// the `image` crate's decoders, encoders and inflaters — every one in the
/// graph `vilan-image` resolves to (a name outside it would be a cargo warning
/// in every image build, which `cargo_manifest_names_only_packages_the_codec_graph_has`
/// keeps from happening).
pub const IMAGE_OPTIMIZED_PACKAGES: &[&str] = &[
    "vilan-image",
    "image",
    "png",
    "fdeflate",
    "miniz_oxide",
    "zune-jpeg",
    "image-webp",
    "gif",
    "weezl",
];

/// native-ui.md P1: each `std::gfx` host symbol's function in
/// `vilan_rt_gfx::host`, and which of its arguments the function only READS
/// and so takes by reference (a string, `Bytes`, a host value); every other
/// argument is a scalar or a callback, passed by value. `gfx.vl` declares the
/// symbols; `vilan-rt-gfx`'s `host` module documents each function.
fn gfx_host_function(symbol: &str) -> Option<(&'static str, &'static [usize])> {
    const FUNCTIONS: &[(&str, &str, &[usize])] = &[
        ("__gfx_open", "open", &[0]),
        ("__gfx_close", "close", &[]),
        ("__gfx_request_redraw", "request_redraw", &[]),
        ("__gfx_on_frame", "on_frame", &[]),
        ("__gfx_on_event", "on_event", &[]),
        ("__gfx_window_number", "window_number", &[]),
        ("__gfx_event_next", "event_next", &[]),
        ("__gfx_event_number", "event_number", &[]),
        ("__gfx_event_integer", "event_integer", &[]),
        ("__gfx_event_text", "event_text", &[]),
        ("__gfx_event_current", "event_current", &[]),
        ("__gfx_frame_token", "frame_token", &[]),
        ("__gfx_frame_number", "frame_number", &[]),
        ("__gfx_rectangle", "rectangle", &[]),
        ("__gfx_shadow", "shadow", &[]),
        ("__gfx_text", "text", &[1]),
        ("__gfx_underline", "underline", &[]),
        ("__gfx_texture", "texture", &[1]),
        ("__gfx_push_clip", "push_clip", &[]),
        ("__gfx_push_transform", "push_transform", &[]),
        ("__gfx_push_layer", "push_layer", &[]),
        ("__gfx_pop", "pop", &[]),
        ("__gfx_text_layout", "text_layout", &[0, 2]),
        ("__gfx_layout_number", "layout_number", &[0]),
        ("__gfx_register_font", "register_font", &[0]),
        ("__gfx_texture_from_rgba", "texture_from_rgba", &[2]),
        ("__gfx_texture_size", "texture_size", &[0]),
        ("__gfx_offscreen", "offscreen", &[]),
        // gfx-path.md S2: paths. A path and a path builder are host values
        // the functions read; a segment and a draw are numbers.
        ("__gfx_path_parse", "path_parse", &[0]),
        ("__gfx_path_builder", "path_builder", &[]),
        ("__gfx_path_segment", "path_segment", &[0]),
        ("__gfx_path_finish", "path_finish", &[0]),
        ("__gfx_path_number", "path_number", &[0]),
        ("__gfx_path", "path", &[1]),
        // F173: the system clipboard's text.
        ("__gfx_clipboard_text", "clipboard::text", &[]),
        ("__gfx_set_clipboard_text", "clipboard::set_text", &[0]),
        ("__gfx_use_memory_clipboard", "clipboard::use_memory", &[]),
        // native-ui.md P2: `std::ui` (`vilan/std/src/ui.vl`), the element
        // tree in `vilan_rt_gfx::host::ui`. An element crosses as its
        // `Node` handle, which the functions read and so take by reference.
        ("__ui_node", "ui::node", &[]),
        ("__ui_set", "ui::set", &[0]),
        ("__ui_set_length", "ui::set_length", &[0]),
        // P3: style layers (group, layer, fields, end), text runs, events,
        // focus, scrolling, mounting, frame records, delivery.
        ("__ui_style_group", "ui::style_group", &[0]),
        ("__ui_style_layer", "ui::style_layer", &[0]),
        ("__ui_style_end", "ui::style_end", &[0]),
        ("__ui_style_number", "ui::style_number", &[0]),
        ("__ui_style_color", "ui::style_color", &[0]),
        ("__ui_style_corners", "ui::style_corners", &[0]),
        ("__ui_style_border", "ui::style_border", &[0]),
        ("__ui_style_shadow", "ui::style_shadow", &[0]),
        ("__ui_style_font", "ui::style_font", &[0, 3]),
        ("__ui_append_text", "ui::append_text", &[0, 1]),
        ("__ui_set_run", "ui::set_run", &[0, 2]),
        ("__ui_set_label", "ui::set_label", &[0, 1]),
        ("__ui_set_texture", "ui::set_texture", &[0, 1]),
        // gfx-path.md S3: an icon's shape crosses as its path data (read),
        // its box and its paint's numbers; the host parses it.
        ("__ui_set_icon", "ui::set_icon", &[0, 1]),
        ("__ui_add_child", "ui::add_child", &[0, 1]),
        ("__ui_set_focusable", "ui::set_focusable", &[0]),
        ("__ui_on", "ui::on", &[0]),
        ("__ui_stop", "ui::stop", &[]),
        ("__ui_focus", "ui::focus", &[0]),
        ("__ui_interaction", "ui::interaction", &[0]),
        ("__ui_set_offset", "ui::set_offset", &[0]),
        ("__ui_offset", "ui::offset", &[0]),
        ("__ui_on_offset", "ui::on_offset", &[0]),
        ("__ui_layout", "ui::layout", &[0]),
        ("__ui_paint", "ui::paint", &[1]),
        ("__ui_mount", "ui::mount", &[1]),
        ("__ui_frame_number", "ui::frame_number", &[]),
        ("__ui_deliver", "ui::deliver", &[0, 7]),
        ("__ui_node_number", "ui::node_number", &[0]),
        ("__ui_outline", "ui::outline", &[0]),
        ("__ui_outline_number", "ui::outline_number", &[]),
        ("__ui_outline_text", "ui::outline_text", &[]),
        // P3's reactive children: a region's marker is `__ui_node(6)`; rows
        // are placed before a reference and removed for good.
        ("__ui_insert_before", "ui::insert_before", &[0, 1]),
        ("__ui_remove", "ui::remove", &[0]),
        ("__ui_scroll_into_view", "ui::scroll_into_view", &[0]),
        // P4: `std::ui::kit`'s text input (`vilan/std/src/ui/kit/inputs.vl`):
        // an edited text's caret and selection, and where a point or a step
        // lands in it.
        ("__ui_text_edit", "ui::text_edit", &[0]),
        ("__ui_text_edit_look", "ui::text_edit_look", &[0]),
        ("__ui_text_index_at", "ui::text_index_at", &[0]),
        ("__ui_text_step", "ui::text_step", &[0]),
        ("__ui_text_word", "ui::text_word", &[0]),
        // P5: `std::ui::kit`'s text area (`ui/kit/text_areas.vl`): the ends
        // of a visual line, the index a line above or below, the caret's box.
        ("__ui_text_multiline", "ui::text_multiline", &[0]),
        ("__ui_text_line_end", "ui::text_line_end", &[0]),
        ("__ui_text_vertical", "ui::text_vertical", &[0]),
        ("__ui_text_caret_number", "ui::text_caret_number", &[0]),
        // P4's virtual list: a resize handler reads the size it is told.
        ("__ui_resized", "ui::resized", &[]),
        // F172: pointer capture and presses in a row.
        ("__ui_click_count", "ui::click_count", &[]),
        ("__ui_release_pointer", "ui::release_pointer", &[0]),
        // P5: accessibility publishing — a list holding only some of its
        // items, and the listing of what an assistive tool is told.
        ("__ui_set_items", "ui::set_items", &[0]),
        ("__ui_accessibility", "ui::accessibility", &[0]),
        // F176: an element's timers, and its window's focus.
        ("__ui_timer", "ui::timer", &[0]),
        ("__ui_cancel_timer", "ui::cancel_timer", &[]),
        ("__ui_window_focused", "ui::window_focused", &[0]),
        // F176 in the kit: the caret's blink, a drag held past the edge, and
        // a stopped clock for a program that drives its tree itself.
        ("__ui_text_caret_shown", "ui::text_caret_shown", &[0]),
        ("__ui_text_past_edge", "ui::text_past_edge", &[0]),
        ("__ui_advance_clock", "ui::advance_clock", &[]),
        ("__ui_timer_count", "ui::timer_count", &[]),
        // The kit's paste: whether an element was removed for good.
        ("__ui_removed", "ui::removed", &[0]),
    ];
    FUNCTIONS
        .iter()
        .find(|(name, _, _)| *name == symbol)
        .map(|(_, function, places)| (*function, *places))
}

/// The `Cargo.toml` of the project the backend writes, pointing at the runtime
/// crate by path. `edition 2024` matches the workspace's own.
pub fn cargo_manifest(name: &str, runtime_path: &str, optional: OptionalCrates) -> String {
    // F18 slice 2 (Order 39's R1) and F40: an optional runtime crate is named
    // only when the program reached it. A program that did not pays neither
    // the lockfile entry nor the build — for SQLite that is the C compile of
    // its amalgamation, for crypto the `getrandom` crate. Each path is a
    // SIBLING of the runtime's, because that is how they sit in the repository
    // and in the materialized cache alike.
    let mut dependencies = String::new();
    for crate_name in optional.names() {
        let beside = std::path::Path::new(runtime_path)
            .parent()
            .map(|parent| parent.join(crate_name))
            .unwrap_or_else(|| std::path::PathBuf::from(crate_name));
        dependencies.push_str(&format!(
            "{crate_name} = {{ path = {:?} }}\n",
            beside.to_string_lossy()
        ));
    }
    // F40: a native build is DEBUG by default (Order 37's R8), and PBKDF2's
    // cost is its iteration count by design — kolt's 100,000 rounds of
    // HMAC-SHA-512 is 200,000 block compressions per password, which
    // unoptimized arithmetic turns from milliseconds into most of a second.
    // The crypto crate alone is optimized in the dev profile; the program's own
    // code keeps the fast-to-build profile the developer asked for.
    let crypto_profile = if optional.crypto {
        "\n[profile.dev.package.vilan-rt-crypto]\nopt-level = 3\n"
    } else {
        ""
    };
    // M185, crypto's reason again: an unoptimized decoder and resampler are
    // ten to fifty times slower (a 12-megapixel JPEG goes from a tenth of a
    // second to several), so the codec core and the codec crates whose loops
    // a decode, a resize and an encode spend their time in are optimized in
    // the dev profile — named one by one, because `"*"` would optimize
    // `vilan-rt` as well and cost every image program a slow runtime build.
    let image_profile = if optional.image {
        IMAGE_OPTIMIZED_PACKAGES
            .iter()
            .map(|package| format!("\n[profile.dev.package.{package}]\nopt-level = 3\n"))
            .collect::<String>()
    } else {
        String::new()
    };
    format!(
        "[package]\n\
         name = \"{name}\"\n\
         version = \"0.0.0\"\n\
         edition = \"2024\"\n\
         \n\
         [[bin]]\n\
         name = \"{name}\"\n\
         path = \"src/main.rs\"\n\
         \n\
         [dependencies]\n\
         vilan-rt = {{ path = {runtime_path:?} }}\n\
         {dependencies}\
         \n\
         [profile.release]\n\
         panic = \"unwind\"\n\
         {crypto_profile}\
         {image_profile}\
         \n\
         [workspace]\n"
    )
}

/// F124 (`sweeps/order49/native-49/F99-aliasing-loans.md`): the lowering
/// [`Emitter::compute_loan_groups`] chose for each view binding of a loan
/// group that holds an ALIAS (a view binding initialized from another).
#[derive(Default)]
struct LoanPlan {
    /// §2.2: a view of an INTERLEAVED group, promoted to a handle on its
    /// root's counted cell — the binding whose handle it clones (its alias
    /// source, or the root itself). The root and every member are boxed.
    handles: HashMap<Id, Id>,
    /// The root of every promoted member (and of the root itself).
    group_of: HashMap<Id, Id>,
    /// §2.1: an alias of a `&mut` view in a NESTED group — a reborrow of its
    /// source (`let c = &mut *b;`), free at run time.
    reborrows: HashMap<Id, Id>,
    /// An alias of a shared view: a copy of the `&` (`let c = b;`).
    copies: HashMap<Id, Id>,
    /// §2.3: an alias the backend still names, with the reason.
    refused: HashMap<Id, &'static str>,
}

/// One walk's ordered record of the accesses to the bindings a loan-group
/// test reads (F124 §3: the ordered access list no record holds).
#[derive(Default)]
struct AccessLog {
    next: usize,
    declared: HashMap<Id, usize>,
    accesses: HashMap<Id, Vec<usize>>,
    /// Tracked bindings a closure body names: no interval test reaches into
    /// a closure, so a group touching one keeps its refusal.
    in_closures: HashSet<Id>,
    /// The function whose body declared each tracked binding.
    owner: HashMap<Id, Id>,
    /// The `for` loops being walked: where each began, and the tracked
    /// bindings declared before it that its body touched.
    loops: Vec<(usize, HashSet<Id>)>,
}
