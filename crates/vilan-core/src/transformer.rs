use crate::analyzer::{
    BackingValue, CopyDecision, Expr, ExprIfBranch, ExprPattern, Function, GenericDispatch,
    Intrinsic, KeyLiteralStep, LiftDispatch, Program, RENDER_MEMBER, TransferForm, TryDispatch,
    enum_lowers_to_js_primitive,
};
use crate::call_graph::{CallTarget, IndirectReason};
use crate::error::{Error, Note};
use crate::fx::{FxHashMap as HashMap, FxHashSet as HashSet};
use crate::id::Id;
use crate::impl_select;
use crate::interpreter::ConstValue;
use crate::node::{BinaryOp, Convention, ExternBinding};
use crate::options::{BuildOptions, DevHost};
use crate::source_map::{MARK, MARK_TEXT, MarkKind, SourceMap, SourceMark};
use crate::span::Span;
use crate::teardown;
use crate::type_::{SCALAR_PRIMITIVE_NAMES, Type, TypeId};
use indexmap::IndexMap;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub fn transform<'src>(program: &Program<'src>, options: &BuildOptions) -> Result<String, Error> {
    Transformer::new(program, options)
        .transform_entry()
        .map(|printed| printed.text)
}

/// [`transform`] with the source map for its output (debugging.md §5.1,
/// E257 S5) when `options.source_maps` asks for one — the `debug` preset's
/// default, `[build] source-maps` or `--source-maps` otherwise.
///
/// The JavaScript is byte-identical to [`transform`]'s: the walk leaves
/// marks in the tree, the printer writes a mark character for each, and
/// [`crate::source_map::strip_marks`] takes them out again as it computes
/// the map. The corpus pins the identity (`tests/source_maps.rs`).
pub fn transform_with_source_map<'src>(
    program: &Program<'src>,
    options: &BuildOptions,
) -> Result<(String, Option<SourceMap>), Error> {
    if !options.source_maps {
        return transform(program, options).map(|javascript| (javascript, None));
    }
    let mut transformer = Transformer::new(program, options);
    transformer.source_marks = true;
    transformer.formatter = transformer.formatter.with_marks();
    // E257 S7: the sidecar rides with the map, under the same switches.
    transformer.debug_recorder = Some(Box::default());
    let printed = transformer.transform_entry()?;
    let (javascript, mut map) =
        crate::source_map::strip_marks(program, &printed.text, &printed.marks, printed.runtime);
    if let Some(recorded) = printed.debug {
        map.debug = Some(Box::new(crate::debug_info::finish(program, recorded, &map)));
    }
    Ok((javascript, Some(map)))
}

/// One printed script: its text, the source-map marks the printing recorded
/// (none unless the printer records them), and where the runtime helpers'
/// text sits in it (E257 S6's synthetic source).
struct Printed {
    text: String,
    marks: Vec<SourceMark>,
    runtime: Option<std::ops::Range<usize>>,
    /// What the walk recorded for the `.vdbg.json` sidecar (E257 S7), names
    /// already renamed; `None` unless the map's entry asked for it.
    debug: Option<crate::debug_info::RecordedDebug>,
}

/// A script's prelude — the host imports, then the runtime helpers' sources —
/// in front of its `body`, with the byte range the helpers took.
fn with_prelude(
    imports: &[String],
    helpers: &[&'static str],
    body: String,
) -> (String, Option<std::ops::Range<usize>>) {
    let imports = imports.join("\n");
    let helpers = helpers
        .iter()
        .map(|name| helper_source(name))
        .collect::<Vec<_>>()
        .join("\n");
    let runtime_start = if imports.is_empty() {
        0
    } else {
        imports.len() + 1
    };
    let runtime = (!helpers.is_empty()).then(|| runtime_start..runtime_start + helpers.len());
    let prelude = [imports, helpers]
        .into_iter()
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if prelude.is_empty() {
        (body, runtime)
    } else {
        (format!("{prelude}\n{body}"), runtime)
    }
}

/// Emission run for its DIAGNOSTICS alone — what `vilan check` of an ENTRY
/// needs from the transformer, and nothing else (backlog M34).
///
/// `check` used to call [`transform`] and throw the JavaScript away, so a
/// `vilan check .` cost what a `vilan build .` cost. Skipping the transformer
/// outright was the other option on the table and is wrong: `transform` refuses
/// FOUR ways, and only the first of them is knowable before the walk. The
/// missing `main` is decided at the top of [`Transformer::assemble`]; B55's
/// body-less emission, B68's unresolved `drop` sink and B176's unrendered
/// concatenation are the never-silent refusals, and each is a fact about what
/// the WALK produced. A `check` that skipped the walk would go green over a
/// program `build` refuses to ship, which is the one thing `check` may never do.
///
/// So the walk runs, in full, through the same `assemble` an emitting build
/// runs, and what is skipped is the part that has nothing to say: the scope
/// rename (`rename_for_scopes`, whose return type is `()`) and the formatting
/// of the node tree into text. Every `Err` [`transform`] can produce, this
/// produces, at the same span with the same message — by construction, because
/// it is the same function.
pub fn diagnose<'src>(program: &Program<'src>, options: &BuildOptions) -> Result<(), Error> {
    let mut transformer = Transformer::new(program, options);
    transformer.diagnose_only = true;
    transformer.assemble().map(|_| ())
}

/// The transformed program one step before formatting: the whole JS AST plus
/// the text prelude it needs. `transform` formats this into the final source;
/// the macro engine's interpreter (`interpreter.rs`, macro-engine.md §5)
/// evaluates `nodes` directly — the two consumers share every lowering
/// decision down to this tree.
pub struct JsProgram<'src> {
    /// Host import lines (`import { a } from "m";`) from `[extern]` bindings.
    /// Non-empty means the program reaches host capabilities — the interpreter
    /// rejects it ("not available at expansion time").
    pub imports: Vec<String>,
    /// The names of the `__` runtime helpers the program uses (`__clone`, …),
    /// in emission order. The formatter prepends their JS sources; the
    /// interpreter implements them natively by name.
    pub helpers: Vec<&'static str>,
    pub nodes: Vec<js::Node<'src>>,
}

pub fn transform_to_ast<'src>(
    program: &'src Program<'src>,
    options: &BuildOptions,
) -> Result<JsProgram<'src>, Error> {
    Transformer::new(program, options).transform_entry_ast()
}

/// Transforms a program rooted at the given FUNCTIONS instead of `main` — the
/// macro world's shape (macro-engine.md §3): macro funs are entry points the
/// expansion interpreter calls directly, so emission is seeded from them (plus
/// module-level globals) and no `main` is required. Returns the program AST and
/// each root's emitted function name. Skips the cosmetic scope-renaming pass —
/// the interpreter doesn't read the output, and stable names keep the root map
/// trivially correct.
pub fn transform_functions<'src>(
    program: &'src Program<'src>,
    options: &BuildOptions,
    roots: &[Id],
) -> Result<(JsProgram<'src>, HashMap<Id, String>), Error> {
    let mut transformer = Transformer::new(program, options);

    // The macro world emits the same `const` declarations as a normal build, so
    // it needs the same initialization order (`b33-emission-order.md` §4).
    let global_variables = crate::init_order::initialization_order(program, program.call_graph());
    // B349: each binding under ITS OWN declaring file, as `assemble` does.
    let t_global_variables: Vec<js::Node<'src>> = global_variables
        .iter()
        .flat_map(|&binding| transformer.walk_module_binding(binding))
        .collect();

    let mut names = HashMap::default();
    for root in roots {
        transformer.ensure_function_emitted(*root);
        names.insert(*root, transformer.ng.name_for(*root));
    }

    let mut t_functions = transformer
        .required_functions
        .into_iter()
        .collect::<Vec<_>>();
    t_functions.sort_by_key(|a| program.canonical_declaration_key(a.0));
    let t_functions = t_functions.into_iter().map(|x| x.1);
    let t_instances = transformer
        .monomorphized
        .into_iter()
        .chain(transformer.printer_functions);

    let imports = transformer
        .used_imports
        .iter()
        .map(|(module, symbols)| {
            let names = symbols.iter().cloned().collect::<Vec<_>>().join(", ");
            format!("import {{ {} }} from \"{}\";", names, module)
        })
        .collect::<Vec<_>>();
    let mut helpers = transformer.used_helpers.into_iter().collect::<Vec<_>>();
    close_helper_dependencies(&mut helpers);

    let nodes = t_functions
        .chain(t_instances)
        .chain(t_global_variables)
        .collect::<Vec<_>>();
    Ok((
        JsProgram {
            imports,
            helpers,
            nodes,
        },
        names,
    ))
}

/// One emitted route chunk: the file a first navigation to `arm` fetches.
pub struct EmittedChunk {
    /// The arm pattern this chunk serves, as `--print-chunks` names it.
    pub arm: String,
    /// The route value's variant tag — the key the embedded map is read by.
    pub tag: usize,
    /// The artifact's file name, beside the entry bundle.
    pub file: String,
    pub source: String,
    /// How many references to a SIBLING chunk's functions this chunk emitted as
    /// registry reads — one property lookup apiece, at the use rather than at
    /// evaluation (`bundle-boundaries.md` D5). The route partition makes this 0
    /// by construction (nothing reachable from two arms is chunked at all), so
    /// it is also the measurement that says whether a partition introduced a
    /// cross-chunk edge.
    pub cross_chunk_references: usize,
    /// The chunk's own source map when the build writes maps (E257 S6): each
    /// chunk is printed apart, so its marks are stripped apart.
    pub map: Option<SourceMap>,
}

/// A split entry's artifacts (`bundle-splitting.md` §3): the eager bundle plus
/// one file per route chunk. `chunks` is empty when the entry has nothing to
/// split, and `main` is then byte-identical to [`transform`]'s output.
pub struct SplitProgram {
    pub main: String,
    /// `main`'s source map when the build writes maps (E257 S6).
    pub map: Option<SourceMap>,
    pub chunks: Vec<EmittedChunk>,
    /// The same entry emitted as ONE file — the denominator of the split's
    /// verdict (`bundle-splitting.md` §S3, item 5). Measured rather than
    /// estimated: the fixed cost of the gate is not a constant the emitter can
    /// be trusted to remember, so a split build emits both ways and compares.
    pub whole_bytes: usize,
}

impl SplitProgram {
    /// What this split cost, in emitted bytes.
    pub fn cost(&self) -> crate::chunks::SplitCost {
        crate::chunks::SplitCost {
            eager: self.main.len(),
            deferred: self.chunks.iter().map(|chunk| chunk.source.len()).sum(),
            whole: self.whole_bytes,
        }
    }
}

/// The registry the eager bundle and its chunks meet at. Not an ESM export:
/// the emitted entry exports nothing and renames whole-program, and a relative
/// `import()` cannot resolve in the playground's opaque-origin srcdoc frame —
/// so the boundary is a runtime object keyed by the (already allocated)
/// emitted names. `bundle-splitting.md` §3.
const CHUNK_REGISTRY: &str = "__vilan_chunks";

/// Emits `program` as an eager bundle plus one file per route chunk
/// (`bundle-splitting.md` S2), for a browser entry that declared
/// `split = true`. `leg` names the entry, and so its artifacts.
///
/// The walk, the name generator and the scope rename are the single-file
/// build's, unchanged — the split is a partition of the assembled nodes, taken
/// after the rename. That is what lets a chunk's declarations read the eager
/// scope by name through the registry, and what keeps the eager bundle's
/// module-binding block identical to the one a single-file build emits.
pub fn transform_split<'src>(
    program: &'src Program<'src>,
    options: &BuildOptions,
    leg: &str,
) -> Result<SplitProgram, Error> {
    transform_split_with_plan(program, options, leg, &crate::chunks::plan(program))
}

/// [`transform_split`] over a GIVEN partition, which is the whole of the
/// emitter's contract: where a chunk's membership came from is the planner's
/// business, and the emission below asks the plan for nothing but its buckets,
/// its tags and its gate. Route splitting passes `chunks::plan`'s verdict;
/// a partition that puts two mutually-referencing functions in different chunks
/// — which the route partition cannot produce (`bundle-boundaries.md` §1.6,
/// fact 2) and a declared boundary produces by definition — is emitted by the
/// same code, and is what the cross-chunk reference form below exists for.
pub fn transform_split_with_plan<'src>(
    program: &'src Program<'src>,
    options: &BuildOptions,
    leg: &str,
    plan: &crate::chunks::ChunkPlan,
) -> Result<SplitProgram, Error> {
    if plan.chunks.is_empty() {
        // Nothing splittable: the entry is a single file, exactly as if the
        // flag were absent. Reported by `--print-chunks`, not by a failure.
        let (main, map) = transform_with_source_map(program, options)?;
        return Ok(SplitProgram {
            whole_bytes: main.len(),
            main,
            map,
            chunks: Vec::new(),
        });
    }
    // The denominator of the verdict below: the same program as one file. A
    // second walk over an already-analyzed program, paid only by a leg that
    // asked to split, and it buys an EXACT answer where a compiled-in threshold
    // would only ever be a remembered measurement.
    let whole_bytes = transform(program, options)?.len();

    let mut transformer = Transformer::new(program, options);
    transformer.chunk_members = plan.members();
    transformer.chunk_count = plan.chunks.len();
    transformer.chunk_gate = plan.gate.as_ref().map(|gate| ChunkGate {
        retarget: gate.retarget.clone(),
        preload: gate.preload,
        calls: gate.calls.iter().copied().collect::<HashSet<Id>>(),
    });
    transformer.used_helpers.insert("__chunk_registry");
    // E257 S6: the split build maps as the single-file one does — marks in
    // the tree, a mark character per mark in each printed file, each file's
    // marks stripped out of it alone.
    let mapped = options.source_maps;
    if mapped {
        transformer.source_marks = true;
        transformer.formatter = transformer.formatter.with_marks();
    }
    let formatter = transformer.formatter.clone();
    let line_break = formatter.line_break;
    let mut assembled = transformer.assemble()?;

    // What each side can see of the other. The eager bundle's top level is the
    // one scope a chunk can read from; a chunk's top level is the one a
    // forwarder stands in for.
    let mut eager_names = top_level_names(&assembled.nodes);
    eager_names.extend(assembled.helpers.iter().map(|name| name.to_string()));
    eager_names.extend(imported_symbols(&assembled.imports));
    let chunk_names: Vec<BTreeSet<String>> = assembled
        .chunks
        .iter()
        .map(|nodes| top_level_names(nodes))
        .collect();

    // The eager bundle keeps a forwarder for every chunk function it names, so
    // every call site — the route match's arms — is emitted unchanged.
    let mut eager_references = BTreeSet::new();
    collect_references(&assembled.nodes, &mut eager_references);
    let mut forwarders: Vec<js::Node<'src>> = Vec::new();
    let mut registered_for_chunks: BTreeSet<String> = BTreeSet::new();
    for nodes in &assembled.chunks {
        for node in nodes {
            let js::Node::Function(function) = node else {
                continue;
            };
            if !eager_references.contains(&function.name) {
                continue;
            }
            forwarders.push(chunk_forwarder(function));
        }
    }
    // …and registers everything a chunk reads back out of it.
    let mut chunk_sources: Vec<(String, Option<SourceMap>)> = Vec::new();
    let mut crossings: Vec<usize> = Vec::new();
    for (index, nodes) in assembled.chunks.iter().enumerate() {
        // A name a SIBLING chunk owns cannot be read at evaluation time: the
        // sibling may not have been fetched yet, and a `const` initialized from
        // a missing property is not a live view of it — it takes `undefined` and
        // KEEPS it after the sibling registers (`bundle-boundaries.md` §4.1, D5;
        // probe P3). Such a reference is emitted as a registry read at the use
        // instead, exactly the form the eager forwarder already carries, so
        // arrival order stops mattering at the cost of one property lookup per
        // use. The route partition produces no such reference at all (§1.6, fact
        // 2), which is why this is inert for every chunk plan v1 can make.
        let siblings: BTreeSet<String> = chunk_names
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .flat_map(|(_, names)| names.iter().cloned())
            .collect();
        let mut own_nodes: Vec<js::Node<'src>> = nodes.to_vec();
        let mut crossed = 0usize;
        rewrite_sibling_references(&mut own_nodes, &siblings, &mut crossed);
        crossings.push(crossed);

        // What is left to snapshot is EAGER names only, and a snapshot of one is
        // sound by construction: the eager registrations run in the entry's own
        // module evaluation, strictly before any chunk can be fetched.
        let mut references = BTreeSet::new();
        collect_references(&own_nodes, &mut references);
        let needs: Vec<String> = references
            .into_iter()
            .filter(|name| eager_names.contains(name) && !chunk_names[index].contains(name))
            .collect();
        registered_for_chunks.extend(needs.iter().cloned());

        let mut chunk_nodes: Vec<js::Node<'src>> = vec![js::Node::ConstVariable(js::Variable {
            name: CHUNK_REGISTRY.to_string(),
            value: Box::new(js::Node::Property(
                Box::new(js::Node::Local("globalThis".to_string())),
                CHUNK_REGISTRY.to_string(),
            )),
        })];
        for name in &needs {
            chunk_nodes.push(js::Node::ConstVariable(js::Variable {
                name: name.clone(),
                value: Box::new(registry_slot(name)),
            }));
        }
        chunk_nodes.extend(own_nodes);
        for name in &chunk_names[index] {
            chunk_nodes.push(js::Node::Assignment(
                Box::new(registry_slot(name)),
                Box::new(js::Node::Local(name.clone())),
            ));
        }
        let text = format!("{}{}", formatter.file(&chunk_nodes), line_break);
        chunk_sources.push(if mapped {
            let marks = formatter.take_marks();
            let (clean, map) = crate::source_map::strip_marks(program, &text, &marks, None);
            (clean, Some(map))
        } else {
            (text, None)
        });
    }

    // The eager bundle's own glue: the registry handle first (nothing runs
    // before it), then — at the seam between the module bindings and `main` —
    // the embedded chunk map and the registrations. Every module binding has
    // initialized by then, and nothing can have navigated yet.
    let mut glue: Vec<js::Node<'src>> = Vec::new();
    for chunk in &plan.chunks {
        glue.push(js::Node::Assignment(
            Box::new(js::Node::PropertyIndex(
                Box::new(js::Node::Property(
                    Box::new(js::Node::Local(CHUNK_REGISTRY.to_string())),
                    "url".to_string(),
                )),
                Box::new(js::Node::Number(chunk.tag.to_string(), None)),
            )),
            Box::new(js::Node::String(Cow::Owned(
                crate::chunks::chunk_file_name(leg, &chunk.arm),
            ))),
        ));
    }
    for name in &registered_for_chunks {
        glue.push(js::Node::Assignment(
            Box::new(registry_slot(name)),
            Box::new(js::Node::Local(name.clone())),
        ));
    }
    assembled
        .nodes
        .splice(assembled.main_body_start..assembled.main_body_start, glue);
    assembled.nodes.splice(0..0, forwarders);
    assembled.nodes.insert(
        0,
        js::Node::ConstVariable(js::Variable {
            name: CHUNK_REGISTRY.to_string(),
            value: Box::new(js::Node::Call(
                Box::new(js::Node::Local("__chunk_registry".to_string())),
                Vec::new(),
            )),
        }),
    );

    let body = formatter.file(&assembled.nodes);
    let (mut main, runtime) = with_prelude(&assembled.imports, &assembled.helpers, body);
    main.push_str(line_break);
    let (main, map) = if mapped {
        let marks = formatter.take_marks();
        let (clean, map) = crate::source_map::strip_marks(program, &main, &marks, runtime);
        (clean, Some(map))
    } else {
        (main, None)
    };

    Ok(SplitProgram {
        main,
        map,
        whole_bytes,
        chunks: plan
            .chunks
            .iter()
            .zip(chunk_sources)
            .zip(crossings)
            .map(
                |((chunk, (source, map)), cross_chunk_references)| EmittedChunk {
                    arm: chunk.arm.clone(),
                    tag: chunk.tag,
                    file: crate::chunks::chunk_file_name(leg, &chunk.arm),
                    source,
                    cross_chunk_references,
                    map,
                },
            )
            .collect(),
    })
}

/// `__vilan_chunks.fn.<name>` — one function's slot in the registry.
fn registry_slot<'src>(name: &str) -> js::Node<'src> {
    js::Node::Property(
        Box::new(js::Node::Property(
            Box::new(js::Node::Local(CHUNK_REGISTRY.to_string())),
            "fn".to_string(),
        )),
        name.to_string(),
    )
}

/// The eager stand-in for a chunked function: same name, same parameters, one
/// hop through the registry. Every call site the route match emits is
/// unchanged, and a call made before the chunk landed fails loudly at the
/// forwarder instead of yielding `undefined`.
fn chunk_forwarder<'src>(function: &js::Function<'src>) -> js::Node<'src> {
    js::Node::Function(js::Function {
        name: function.name.clone(),
        parameters: function.parameters.clone(),
        body: vec![js::Node::Return(Box::new(js::Node::Call(
            Box::new(registry_slot(&function.name)),
            function
                .parameters
                .iter()
                .map(|parameter| js::Node::Local(parameter.name.clone()))
                .collect(),
        )))],
        is_async: function.is_async,
        origin: None,
    })
}

/// Rewrites every reference a chunk makes to a name a SIBLING chunk owns into a
/// read of that name's registry slot AT THE USE — `__vilan_chunks.fn.docs_nav`
/// where the body said `docs_nav` — and counts them. The call form that comes
/// out, `__vilan_chunks.fn.docs_nav(page)`, is the eager forwarder's own body,
/// which is what proves the shape emittable.
///
/// This is the one place the split's two sides differ on how a name is read.
/// An EAGER name is snapshotted once in the chunk preamble, because the eager
/// registrations happen in the entry's module evaluation and no chunk can be
/// fetched before that; a sibling chunk's name has no such order behind it, and
/// a `const` taken from a slot the sibling has not filled binds `undefined`
/// permanently — it does not become the function when the sibling lands
/// (`bundle-boundaries.md` §4.1, D5; probe P3). Reading at the use costs one
/// property lookup per reference and makes arrival order irrelevant, which is
/// what a nested or shared boundary needs and what the route partition can then
/// stop guaranteeing by construction.
///
/// Scope-correct rather than name-correct: a reference is rewritten only where
/// the name is not bound by an enclosing declaration inside the chunk. The
/// scope rename runs over the whole program before the chunk runs are lifted
/// out, so a local can never take a top-level chunk name today — but a rewrite
/// that silently depended on that would corrupt a body the day it could.
fn rewrite_sibling_references(
    nodes: &mut [js::Node],
    siblings: &BTreeSet<String>,
    count: &mut usize,
) {
    if siblings.is_empty() {
        return;
    }
    rewrite_sibling_block(nodes, siblings, &HashSet::default(), count);
}

/// One statement list is one JS block scope: its `function`, `const` and `let`
/// declarations bind over the whole list (a use before the declaration is a
/// temporal-dead-zone error, not a reference to an outer binding), so they are
/// collected before anything in the list is rewritten.
fn rewrite_sibling_block(
    nodes: &mut [js::Node],
    siblings: &BTreeSet<String>,
    outer: &HashSet<String>,
    count: &mut usize,
) {
    let mut bound = outer.clone();
    for node in nodes.iter() {
        match node {
            js::Node::Function(function) => {
                bound.insert(function.name.clone());
            }
            js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
                bound.insert(variable.name.clone());
            }
            _ => {}
        }
    }
    for node in nodes.iter_mut() {
        rewrite_sibling_node(node, siblings, &bound, count);
    }
}

/// Must be exhaustive over the node tree in both directions: a reference this
/// walk misses stays a dangling free name, and a binding it fails to see would
/// take a local's reference out to the registry.
fn rewrite_sibling_node(
    node: &mut js::Node,
    siblings: &BTreeSet<String>,
    bound: &HashSet<String>,
    count: &mut usize,
) {
    match node {
        // A vtable's VALUES are references to emitted functions; its keys are
        // member names and never identifiers this walk may touch.
        js::Node::Vtable(entries) => {
            for (_, value) in entries {
                rewrite_sibling_node(value, siblings, bound, count);
            }
        }
        js::Node::Local(name) => {
            if siblings.contains(name) && !bound.contains(name) {
                let name = name.clone();
                *count += 1;
                *node = registry_slot(&name);
            }
        }
        js::Node::Function(function) => {
            let mut inner = bound.clone();
            inner.extend(
                function
                    .parameters
                    .iter()
                    .map(|parameter| parameter.name.clone()),
            );
            rewrite_sibling_block(&mut function.body, siblings, &inner, count);
        }
        js::Node::Closure(closure) => {
            let mut inner = bound.clone();
            inner.extend(
                closure
                    .parameters
                    .iter()
                    .map(|parameter| parameter.name.clone()),
            );
            rewrite_sibling_block(&mut closure.body, siblings, &inner, count);
        }
        js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
            rewrite_sibling_node(&mut variable.value, siblings, bound, count)
        }
        js::Node::ForOf(binding, iterable, body) => {
            rewrite_sibling_node(iterable, siblings, bound, count);
            let mut inner = bound.clone();
            inner.insert(binding.clone());
            rewrite_sibling_block(body, siblings, &inner, count);
        }
        js::Node::While(condition, body) => {
            rewrite_sibling_node(condition, siblings, bound, count);
            rewrite_sibling_block(body, siblings, bound, count);
        }
        // A LABEL is not a binding and `break <label>` is not a reference: JS
        // resolves both in their own namespace, so only the body is walked.
        js::Node::Labeled(_, body) => rewrite_sibling_block(body, siblings, bound, count),
        js::Node::If(branch) => rewrite_sibling_if(branch, siblings, bound, count),
        js::Node::Try(body, finally) => {
            rewrite_sibling_block(body, siblings, bound, count);
            rewrite_sibling_block(finally, siblings, bound, count);
        }
        js::Node::Call(subject, arguments) => {
            rewrite_sibling_node(subject, siblings, bound, count);
            for argument in arguments {
                rewrite_sibling_node(argument, siblings, bound, count);
            }
        }
        js::Node::Assignment(left, right)
        | js::Node::Binary(_, left, right)
        | js::Node::PropertyIndex(left, right) => {
            rewrite_sibling_node(left, siblings, bound, count);
            rewrite_sibling_node(right, siblings, bound, count);
        }
        js::Node::Await(inner)
        // E257 S5: a call mark is its call.
        | js::Node::At(_, inner)
        | js::Node::Unary(_, inner)
        | js::Node::Return(inner)
        | js::Node::Throw(inner)
        | js::Node::Spread(inner)
        // `Property`'s member is a property name, not a binding — recurse only
        // the subject, exactly as the rename walk does.
        | js::Node::Property(inner, _) => rewrite_sibling_node(inner, siblings, bound, count),
        // A `Sequence`'s items are expressions in a row, exactly like an
        // array literal's (B224) — same walk.
        js::Node::Array(items) | js::Node::Sequence(items) => {
            for item in items {
                rewrite_sibling_node(item, siblings, bound, count);
            }
        }
        js::Node::String(_)
        | js::Node::Number(_, _)
        | js::Node::Bool(_)
        | js::Node::Null
        | js::Node::Void
        | js::Node::Break
        | js::Node::BreakLabel(_)
        | js::Node::Continue
        // E257 S5: a statement mark names nothing and declares nothing.
        | js::Node::Mark(_) => {}
    }
}

fn rewrite_sibling_if(
    branch: &mut js::IfBranch,
    siblings: &BTreeSet<String>,
    bound: &HashSet<String>,
    count: &mut usize,
) {
    match branch {
        js::IfBranch::If(condition, body, else_branch) => {
            rewrite_sibling_node(condition, siblings, bound, count);
            rewrite_sibling_block(body, siblings, bound, count);
            if let Some(else_branch) = else_branch {
                rewrite_sibling_if(else_branch, siblings, bound, count);
            }
        }
        js::IfBranch::Else(body) => rewrite_sibling_block(body, siblings, bound, count),
    }
}

/// The label B214 wraps `main`'s inlined body in. A JS label lives in its own
/// namespace — it can neither collide with a binding nor be reached by one — so
/// it is spelled for the reader rather than generated, and `rename_for_scopes`
/// leaves it alone.
const MAIN_LABEL: &str = "main";

/// Wraps `main`'s inlined body in [`MAIN_LABEL`] and lowers every `return` it
/// would have emitted at MODULE scope to a break out of that block (B214).
///
/// `main` is inlined at module scope, where `return` is a `SyntaxError` that
/// refuses the whole module at parse time — so `fun main() { if flag { ret; } }`
/// compiled clean and then failed to load. A labeled block is the lowering that
/// costs nothing: a `main` with no such `return` is wrapped in nothing and emits
/// exactly as it did before, and one that has them pays a `main: { … }` and a
/// `break main` per `ret` rather than a function call around every program.
///
/// `exit_temp` is where a RETURNED value goes — `main`'s exit code, read by the
/// `process.exit` the caller emits after the block. Without one (a `void` main,
/// or a host with no exit code) a returned value is emitted for its side effects
/// and dropped, which is what the tail already does on those hosts.
///
/// An ASYNC `main` is never wrapped: `execution.md` §7.1 already runs it inside
/// an invoked `async () => { … }`, which is a real function, so its `return` was
/// legal all along. Only the bare inlining needs this.
fn wrap_main_returns(nodes: &mut Vec<js::Node<'_>>, exit_temp: Option<&str>) {
    if !returns_at_module_scope(nodes) {
        return;
    }
    let mut body = std::mem::take(nodes);
    lower_returns_to_break(&mut body, exit_temp);
    nodes.push(js::Node::Labeled(MAIN_LABEL.to_string(), body));
}

/// Whether `nodes` contains a `return` that would land at module scope — one
/// outside every nested function and closure, which are real JS functions where
/// `return` is legal and must be left alone.
///
/// Statement lists only, which is the whole set: a divergent node is emitted AS
/// a statement everywhere ([`js::Node::is_divergent`], B152), never wrapped into
/// an expression, so there is nowhere else for one to be.
fn returns_at_module_scope(nodes: &[js::Node<'_>]) -> bool {
    nodes.iter().any(|node| match node {
        js::Node::Return(_) => true,
        js::Node::Function(_) | js::Node::Closure(_) => false,
        js::Node::While(_, body) | js::Node::ForOf(_, _, body) | js::Node::Labeled(_, body) => {
            returns_at_module_scope(body)
        }
        js::Node::Try(body, finally) => {
            returns_at_module_scope(body) || returns_at_module_scope(finally)
        }
        js::Node::If(branch) => returns_at_module_scope_in_if(branch),
        _ => false,
    })
}

fn returns_at_module_scope_in_if(branch: &js::IfBranch<'_>) -> bool {
    match branch {
        js::IfBranch::If(_, body, else_branch) => {
            returns_at_module_scope(body)
                || else_branch
                    .as_ref()
                    .is_some_and(|else_branch| returns_at_module_scope_in_if(else_branch))
        }
        js::IfBranch::Else(body) => returns_at_module_scope(body),
    }
}

/// [`returns_at_module_scope`]'s traversal, rewriting instead of asking: each
/// module-scope `return` becomes `break <label>`, preceded by the assignment
/// that hands its value to `exit_temp` (or, with no temp to hand it to, by the
/// value as a statement, so its side effects still run).
fn lower_returns_to_break<'src>(nodes: &mut Vec<js::Node<'src>>, exit_temp: Option<&str>) {
    let mut lowered: Vec<js::Node<'src>> = Vec::with_capacity(nodes.len());
    for node in std::mem::take(nodes) {
        match node {
            js::Node::Return(value) => {
                match (*value, exit_temp) {
                    (js::Node::Void, _) => {}
                    (value, Some(temp)) => lowered.push(js::Node::Assignment(
                        Box::new(js::Node::Local(temp.to_string())),
                        Box::new(value),
                    )),
                    (value, None) => lowered.push(value),
                }
                lowered.push(js::Node::BreakLabel(MAIN_LABEL.to_string()));
            }
            // A real JS function: its `return` is legal and stays.
            node @ (js::Node::Function(_) | js::Node::Closure(_)) => lowered.push(node),
            js::Node::While(condition, mut body) => {
                lower_returns_to_break(&mut body, exit_temp);
                lowered.push(js::Node::While(condition, body));
            }
            js::Node::ForOf(binding, iterable, mut body) => {
                lower_returns_to_break(&mut body, exit_temp);
                lowered.push(js::Node::ForOf(binding, iterable, body));
            }
            js::Node::Labeled(label, mut body) => {
                lower_returns_to_break(&mut body, exit_temp);
                lowered.push(js::Node::Labeled(label, body));
            }
            js::Node::Try(mut body, mut finally) => {
                lower_returns_to_break(&mut body, exit_temp);
                lower_returns_to_break(&mut finally, exit_temp);
                lowered.push(js::Node::Try(body, finally));
            }
            js::Node::If(mut branch) => {
                lower_returns_to_break_in_if(&mut branch, exit_temp);
                lowered.push(js::Node::If(branch));
            }
            node => lowered.push(node),
        }
    }
    *nodes = lowered;
}

fn lower_returns_to_break_in_if(branch: &mut js::IfBranch<'_>, exit_temp: Option<&str>) {
    match branch {
        js::IfBranch::If(_, body, else_branch) => {
            lower_returns_to_break(body, exit_temp);
            if let Some(else_branch) = else_branch {
                lower_returns_to_break_in_if(else_branch, exit_temp);
            }
        }
        js::IfBranch::Else(body) => lower_returns_to_break(body, exit_temp),
    }
}

/// Plants `__chunk_preload(<route signal>)` ahead of every statement that
/// mounts a recognized route swap (`bundle-splitting.md` §S3), and reports the
/// indices it inserted at in `body` itself so a caller holding a position into
/// that vector can adjust it.
///
/// The swap is the last call in its view chain, so its arguments — the shell
/// subtree among them — are all evaluated before the gate ever looks at the
/// route. A statement of its own, before that one, is the earliest point in the
/// program where the boot arm is known: the route value exists (it is the
/// statement's own argument), and nothing of the view has been built yet.
///
/// `gates` are the emitted names the gate's calls resolved to, and the preload's
/// argument is the swap's SOURCE argument — planted only when that argument is a
/// plain name, which is in scope at the statement by construction. Any other
/// shape (a route signal derived inline at the call) simply gets no preload,
/// which is the behaviour that shipped with S2.
fn plant_boot_preloads<'src>(
    body: &mut Vec<js::Node<'src>>,
    gates: &BTreeMap<String, (String, usize)>,
    total: &mut usize,
) -> Vec<usize> {
    if gates.is_empty() {
        return Vec::new();
    }
    // Descend first, so a swap inside a nested body is planted beside the
    // statement in ITS list rather than the outer one.
    for node in body.iter_mut() {
        descend_for_preload(node, gates, total);
    }
    let mut planted = Vec::new();
    let mut index = 0;
    while index < body.len() {
        match gate_source_name(&body[index], gates) {
            Some((preload, source)) => {
                body.insert(
                    index,
                    js::Node::Call(
                        Box::new(js::Node::Local(preload)),
                        vec![js::Node::Local(source)],
                    ),
                );
                planted.push(index);
                *total += 1;
                index += 2;
            }
            None => index += 1,
        }
    }
    planted
}

/// Recurses into every statement list `node` contains — a function or closure
/// body wherever it sits, and the block forms — planting there.
fn descend_for_preload<'src>(
    node: &mut js::Node<'src>,
    gates: &BTreeMap<String, (String, usize)>,
    total: &mut usize,
) {
    match node {
        js::Node::Function(function) => {
            plant_boot_preloads(&mut function.body, gates, total);
        }
        js::Node::Closure(closure) => {
            plant_boot_preloads(&mut closure.body, gates, total);
        }
        js::Node::ForOf(_, iterable, block) => {
            descend_for_preload(iterable, gates, total);
            plant_boot_preloads(block, gates, total);
        }
        js::Node::While(condition, block) => {
            descend_for_preload(condition, gates, total);
            plant_boot_preloads(block, gates, total);
        }
        js::Node::Labeled(_, block) => {
            plant_boot_preloads(block, gates, total);
        }
        js::Node::If(branch) => descend_if_for_preload(branch, gates, total),
        js::Node::Try(block, finally) => {
            plant_boot_preloads(block, gates, total);
            plant_boot_preloads(finally, gates, total);
        }
        js::Node::Call(subject, arguments) => {
            descend_for_preload(subject, gates, total);
            for argument in arguments {
                descend_for_preload(argument, gates, total);
            }
        }
        js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
            descend_for_preload(&mut variable.value, gates, total)
        }
        js::Node::Assignment(left, right)
        | js::Node::Binary(_, left, right)
        | js::Node::PropertyIndex(left, right) => {
            descend_for_preload(left, gates, total);
            descend_for_preload(right, gates, total);
        }
        js::Node::Await(inner)
        // E257 S5: a call mark is its call.
        | js::Node::At(_, inner)
        | js::Node::Unary(_, inner)
        | js::Node::Return(inner)
        | js::Node::Throw(inner)
        | js::Node::Spread(inner)
        | js::Node::Property(inner, _) => descend_for_preload(inner, gates, total),
        js::Node::Array(items) | js::Node::Sequence(items) => {
            for item in items {
                descend_for_preload(item, gates, total);
            }
        }
        _ => {}
    }
}

fn descend_if_for_preload<'src>(
    branch: &mut js::IfBranch<'src>,
    gates: &BTreeMap<String, (String, usize)>,
    total: &mut usize,
) {
    match branch {
        js::IfBranch::If(condition, block, else_branch) => {
            descend_for_preload(condition, gates, total);
            plant_boot_preloads(block, gates, total);
            if let Some(else_branch) = else_branch {
                descend_if_for_preload(else_branch, gates, total);
            }
        }
        js::IfBranch::Else(block) => {
            plant_boot_preloads(block, gates, total);
        }
    }
}

/// The route signal one statement's gate call reads, when the statement makes
/// such a call with a plainly-named source. Deliberately does NOT descend into
/// function or closure bodies or into block forms: those are statement lists of
/// their own, and [`plant_boot_preloads`] has already planted in them.
fn gate_source_name(
    node: &js::Node,
    gates: &BTreeMap<String, (String, usize)>,
) -> Option<(String, String)> {
    match node {
        js::Node::Call(subject, arguments) => {
            // The route source sits at the index the gate recorded: argument 1
            // for the `View` METHOD (whose receiver is emitted first) and 0 for
            // A85's value form.
            if let js::Node::Local(name) = subject.as_ref()
                && let Some((preload, source_at)) = gates.get(name)
                && let Some(source) = arguments.get(*source_at).and_then(plain_source_name)
            {
                return Some((preload.clone(), source));
            }
            gate_source_name(subject, gates).or_else(|| {
                arguments
                    .iter()
                    .find_map(|node| gate_source_name(node, gates))
            })
        }
        js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
            gate_source_name(&variable.value, gates)
        }
        js::Node::Assignment(left, right)
        | js::Node::Binary(_, left, right)
        | js::Node::PropertyIndex(left, right) => {
            gate_source_name(left, gates).or_else(|| gate_source_name(right, gates))
        }
        js::Node::Await(inner)
        // E257 S5: a call mark is its call.
        | js::Node::At(_, inner)
        | js::Node::Unary(_, inner)
        | js::Node::Return(inner)
        | js::Node::Throw(inner)
        | js::Node::Spread(inner)
        | js::Node::Property(inner, _) => gate_source_name(inner, gates),
        js::Node::Array(items) | js::Node::Sequence(items) => {
            items.iter().find_map(|item| gate_source_name(item, gates))
        }
        _ => None,
    }
}

/// The plain name a gate's source argument reads, seen through the rule-1 copy
/// an `own` parameter takes (`__clone(route)`): `swap` consumes its source
/// (`own`, A142 R29), so a route passed at a use that is not its last arrives
/// wrapped, and the preload reads the same value through the bare name. Any other
/// shape is still "no preload".
fn plain_source_name(argument: &js::Node) -> Option<String> {
    match argument {
        js::Node::Local(source) => Some(source.clone()),
        js::Node::Call(subject, arguments)
            if matches!(subject.as_ref(), js::Node::Local(helper) if helper == "__clone")
                && arguments.len() == 1 =>
        {
            match &arguments[0] {
                js::Node::Local(source) => Some(source.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The names one file's top level declares — what the other side of the split
/// can address it by.
fn top_level_names(nodes: &[js::Node]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for node in nodes {
        match node {
            js::Node::Function(function) => {
                names.insert(function.name.clone());
            }
            js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
                names.insert(variable.name.clone());
            }
            _ => {}
        }
    }
    names
}

/// The symbols host `import` lines bind, so a chunk that names one can be
/// handed it through the registry rather than re-importing the module.
fn imported_symbols(imports: &[String]) -> Vec<String> {
    imports
        .iter()
        .filter_map(|line| {
            let start = line.find('{')? + 1;
            let end = line.find('}')?;
            Some(line.get(start..end)?.to_string())
        })
        .flat_map(|names| {
            names
                .split(',')
                .map(|name| name.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|name| !name.is_empty())
        .collect()
}

/// Every identifier a run of nodes mentions. A superset of its free variables
/// (a local shadowing a global is counted too), which is the safe direction:
/// the extra name is bound from the registry and then shadowed, costing one
/// declaration and never a missing one.
pub(crate) fn collect_references(nodes: &[js::Node], out: &mut BTreeSet<String>) {
    for node in nodes {
        collect_reference(node, out);
    }
}

fn collect_reference(node: &js::Node, out: &mut BTreeSet<String>) {
    match node {
        js::Node::Vtable(entries) => {
            for (_, value) in entries {
                collect_reference(value, out);
            }
        }
        js::Node::Local(name) => {
            out.insert(name.clone());
        }
        js::Node::Function(function) => collect_references(&function.body, out),
        js::Node::Closure(closure) => collect_references(&closure.body, out),
        js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
            collect_reference(&variable.value, out)
        }
        js::Node::ForOf(_, iterable, body) => {
            collect_reference(iterable, out);
            collect_references(body, out);
        }
        js::Node::While(condition, body) => {
            collect_reference(condition, out);
            collect_references(body, out);
        }
        // The label is not an identifier the body can reference.
        js::Node::Labeled(_, body) => collect_references(body, out),
        js::Node::If(branch) => collect_reference_if(branch, out),
        js::Node::Try(body, finally) => {
            collect_references(body, out);
            collect_references(finally, out);
        }
        js::Node::Call(subject, arguments) => {
            collect_reference(subject, out);
            collect_references(arguments, out);
        }
        js::Node::Assignment(left, right)
        | js::Node::Binary(_, left, right)
        | js::Node::PropertyIndex(left, right) => {
            collect_reference(left, out);
            collect_reference(right, out);
        }
        js::Node::Await(inner)
        // E257 S5: a call mark is its call.
        | js::Node::At(_, inner)
        | js::Node::Unary(_, inner)
        | js::Node::Return(inner)
        | js::Node::Throw(inner)
        | js::Node::Spread(inner)
        | js::Node::Property(inner, _) => collect_reference(inner, out),
        js::Node::Array(items) | js::Node::Sequence(items) => collect_references(items, out),
        js::Node::String(_)
        | js::Node::Number(_, _)
        | js::Node::Bool(_)
        | js::Node::Null
        | js::Node::Void
        | js::Node::Break
        | js::Node::BreakLabel(_)
        | js::Node::Continue
        // E257 S5: a statement mark names nothing and declares nothing.
        | js::Node::Mark(_) => {}
    }
}

fn collect_reference_if(branch: &js::IfBranch, out: &mut BTreeSet<String>) {
    match branch {
        js::IfBranch::If(condition, body, else_branch) => {
            collect_reference(condition, out);
            collect_references(body, out);
            if let Some(else_branch) = else_branch {
                collect_reference_if(else_branch, out);
            }
        }
        js::IfBranch::Else(body) => collect_references(body, out),
    }
}

/// The helpers a helper's own body calls, added to a sorted helper list so a
/// program that reaches the caller also emits the callee.
///
/// - `__chunk_ready`/`__chunk_load` read the registry through
///   `__chunk_registry` — including in a build that reached the gate without
///   splitting, where an empty registry makes every arm ready;
/// - the checked subscripts and the nursery join raise a panic through
///   `__panic` (debugging.md S0).
fn close_helper_dependencies(helpers: &mut Vec<&'static str>) {
    let mut added = false;
    if helpers
        .iter()
        .any(|helper| matches!(*helper, "__chunk_ready" | "__chunk_load"))
        && !helpers.contains(&"__chunk_registry")
    {
        helpers.push("__chunk_registry");
        added = true;
    }
    if helpers.iter().any(|helper| {
        matches!(
            *helper,
            "__at" | "__at_put" | "__at_view" | "__remove_at" | "__insert_at" | "__nursery_run"
        )
    }) && !helpers.contains(&"__panic")
    {
        helpers.push("__panic");
        added = true;
    }
    // M165: the four bind-list readers share the binder.
    if helpers.iter().any(|helper| {
        matches!(
            *helper,
            "__db_run" | "__db_all" | "__db_get" | "__db_run_guarded"
        )
    }) && !helpers.contains(&"__db_bind")
    {
        helpers.push("__db_bind");
        added = true;
    }
    // M164/M176: every body read and the extern refusal answer a refusal
    // through `__http_refusal`, which cancels through `__http_cancel`.
    if helpers.iter().any(|helper| {
        matches!(
            *helper,
            "__http_read_body" | "__http_body_next" | "__http_refuse"
        )
    }) && !helpers.contains(&"__http_refusal")
    {
        helpers.push("__http_refusal");
        added = true;
    }
    if helpers.contains(&"__http_refusal") && !helpers.contains(&"__http_cancel") {
        helpers.push("__http_cancel");
        added = true;
    }
    // M164: a refused or unread-over-the-cap body lingers its connection.
    if helpers
        .iter()
        .any(|helper| matches!(*helper, "__http_refusal" | "__http_body_left_unread"))
        && !helpers.contains(&"__http_linger")
    {
        helpers.push("__http_linger");
        added = true;
    }
    // A173 S2: the line read and the key read share ONE stdin pump.
    if helpers
        .iter()
        .any(|helper| matches!(*helper, "__stdin_line" | "__stdin_bytes"))
        && !helpers.contains(&"__stdin_pump")
    {
        helpers.push("__stdin_pump");
        added = true;
    }
    // M185: every `std::image` helper that reaches the codec drives it
    // through the one lazily instantiated module, and the module's bytes are
    // `__image_wasm` — the big one, so it is emitted only here, never for a
    // program that reads a picture's width and nothing else.
    if helpers.iter().any(|helper| reaches_image_codec(helper))
        && !helpers.contains(&"__image_runtime")
    {
        helpers.push("__image_runtime");
        added = true;
    }
    if helpers.contains(&"__image_runtime") && !helpers.contains(&"__image_wasm") {
        helpers.push("__image_wasm");
        added = true;
    }
    // `dbg_stack()`'s lines lay their values out with `dbg`'s layout.
    if helpers.contains(&"__dbg_stack") && !helpers.contains(&"__dbg") {
        helpers.push("__dbg");
        added = true;
    }
    if added {
        helpers.sort();
    }
}

/// M185: the `std::image` helpers that drive the wasm codec (and so need
/// `__image_runtime` and its `__image_wasm`) — every one but the three reads a
/// JS `Image` answers itself.
fn reaches_image_codec(helper: &str) -> bool {
    matches!(
        helper,
        "__image_decode"
            | "__image_sniff"
            | "__image_from_rgba"
            | "__image_resize"
            | "__image_crop"
            | "__image_encode"
    )
}

/// `std::image`'s codec as the one JS statement `__image_wasm` is — written by
/// `build.rs` from the committed blob under the `image-codec` feature.
#[cfg(feature = "image-codec")]
const IMAGE_WASM: &str = include_str!(concat!(env!("OUT_DIR"), "/image_wasm.js"));

/// Without the feature there is no blob, and nothing can emit this: assembly
/// refuses a program that reaches the codec first ([`image_codec_refusal`]).
#[cfg(not(feature = "image-codec"))]
const IMAGE_WASM: &str = "";

/// The refusal a compiler built without `image-codec` (the playground's, the
/// editor's) answers for a program that reaches `std::image`'s codec — never a
/// bundle whose codec is missing. `None` when the program does not reach it,
/// or when this compiler carries the codec.
fn image_codec_refusal(helpers: &BTreeSet<&'static str>) -> Option<Error> {
    if cfg!(feature = "image-codec") || !helpers.iter().any(|helper| reaches_image_codec(helper)) {
        return None;
    }
    Some(Error {
        trace: Vec::new(),
        note: None,
        span: Span::default(),
        msg: "this program decodes, scales, crops or encodes a picture through `std::image`, \
              and this build of the compiler does not carry the image codec: it was built \
              without vilan-core's `image-codec` feature (the web playground's compiler leaves \
              it out to stay small). Build and run the program with the `vilan` CLI"
            .to_string(),
    })
}

/// A std module only the NATIVE backend implements (F1 M2, native-ui.md P1):
/// its name, and why a JavaScript build has none of it — the clause the
/// refusal ([`native_only_refusal`]) gives.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeOnly {
    pub(crate) module: &'static str,
    why: &'static str,
}

/// The `__`-named free externs only the NATIVE backend implements, by the std
/// module that declares them: `std::window`'s desktop window (F1 M2), which is
/// the operating system's webview, `std::gfx`'s GPU window (native-ui.md P1),
/// which is drawn by a renderer linked into the binary, and `std::ui`'s
/// elements (P2), laid out and drawn by that same renderer — none has a
/// JavaScript twin. Keyed by PREFIX: each module's externs share one, and only
/// that module declares names with it. The interpreter refuses them as host
/// capabilities too.
pub(crate) fn native_only_extern(symbol: &str) -> Option<NativeOnly> {
    const NATIVE_ONLY: &[(&str, NativeOnly)] = &[
        (
            "__window_",
            NativeOnly {
                module: "std::window",
                why: "a desktop window is the operating system's webview, linked into a native \
                      binary, and a JavaScript build has none",
            },
        ),
        (
            "__gfx_",
            NativeOnly {
                module: "std::gfx",
                why: "a GPU window is drawn by a renderer linked into a native binary, and a \
                      JavaScript build has none",
            },
        ),
        (
            "__ui_",
            NativeOnly {
                module: "std::ui",
                why: "its elements are laid out and drawn by the GPU renderer linked into a \
                      native binary, and a JavaScript build has none",
            },
        ),
    ];
    NATIVE_ONLY
        .iter()
        .find(|(prefix, _)| symbol.starts_with(prefix))
        .map(|(_, native_only)| *native_only)
}

/// The loader of the GPU dev host's node addon (gfx-dev-host.md 3.4), whose
/// source is the addon crate's own `loader.cjs`: carried into every bundle
/// that reaches `std::gfx` or `std::ui` under the dev host, so the addon is
/// the one file a toolchain ships for it.
const DEV_HOST_LOADER: &str = include_str!("../../vilan-rt-gfx-node/loader.cjs");

/// The name the dev host's prelude binds the loaded addon to, and every GPU
/// extern call reads its function from.
const DEV_HOST_BINDING: &str = "__vilan_gfx_host";

/// `text` as a JavaScript string literal.
fn javascript_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            character
                if u32::from(character) < 0x20
                    || character == '\u{2028}'
                    || character == '\u{2029}' =>
            {
                quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// The dev host's prelude (gfx-dev-host.md 3.4): the loader, run as the
/// CommonJS module it is, then the addon at `addon` loaded through it once,
/// before any of the program runs. The loader checks node's N-API version and
/// that the addon is this toolchain's; a failure there is the program's
/// first and only line, an `error:` with what was found and what to do, and
/// exit 1, never a stack through the prelude.
fn dev_host_prelude(addon: &str) -> String {
    format!(
        "import {{ createRequire as __vilan_gfx_require }} from \"node:module\";\n\
         const {DEV_HOST_BINDING} = (() => {{\n\
         const module = {{ exports: {{}} }};\n\
         (function (require, module, exports, __dirname) {{\n\
         {DEV_HOST_LOADER}\
         }})(__vilan_gfx_require(import.meta.url), module, module.exports, \"\");\n\
         try {{\n\
         return module.exports.load({{ addon: {addon}, version: {version} }});\n\
         }} catch (error) {{\n\
         process.stderr.write(`error: ${{error.message}}\\n`);\n\
         process.exit(1);\n\
         }}\n\
         }})();",
        addon = javascript_string(addon),
        version = javascript_string(env!("CARGO_PKG_VERSION")),
    )
}

/// Why a JavaScript build refuses a program that reaches `std::gfx` or
/// `std::ui` (`symbol` is the first of their externs it reached), or `None`
/// when it builds: on the dev host, for node.
fn gpu_refusal(
    symbol: &str,
    platform: crate::target::Platform,
    dev_host: DevHost,
) -> Option<Error> {
    let module = if symbol.starts_with("__ui_") {
        "std::ui"
    } else {
        "std::gfx"
    };
    let refused = |msg: String| Error {
        trace: Vec::new(),
        note: None,
        span: Span::default(),
        msg,
    };
    // R11: node only, whatever the command.
    let other = match platform {
        crate::target::Platform::Deno { .. } => Some("deno"),
        crate::target::Platform::Bun { .. } => Some("bun"),
        _ => None,
    };
    if let Some(other) = other {
        return Some(refused(format!(
            "this program reaches `{module}` (its `{symbol}`), and its platform is `{other}`: \
             the JavaScript dev host of a GPU app runs on node only. Run it with node \
             (`target = \"node\"`, or `--platform node`), or build it natively with \
             `--backend rust`"
        )));
    }
    match dev_host {
        DevHost::Addon(_) => None,
        DevHost::Missing(message) => Some(refused(message.to_string())),
        // R4: the JavaScript build of a GPU app is the dev host, a dev tool.
        DevHost::Off => Some(refused(format!(
            "this program reaches `{module}` (its `{symbol}`), and a JavaScript build of a GPU \
             app is its dev host, which `vilan run` starts (with `--watch` and `--inspect` \
             too): a bundle for it would name the dev host's addon by a path on this machine, \
             so it is not something to ship. Build the app natively with \
             `vilan build --backend rust`, or set `backend = \"rust\"` under `[package]` in \
             `vilan.toml`"
        ))),
    }
}

/// The JavaScript backend's refusal of a program that reaches a native-only
/// module (F1 M2) — never a bundle that calls a helper it does not define.
fn native_only_refusal(symbol: &str, native_only: NativeOnly, dev_host: DevHost) -> Error {
    let NativeOnly { module, why } = native_only;
    let msg = if dev_host == DevHost::Off {
        format!(
            "this program reaches `{module}` (its `{symbol}`), which only the native backend \
             builds: {why}. Build it with `vilan build --backend rust`, or set \
             `backend = \"rust\"` under `[package]` in `vilan.toml`"
        )
    } else {
        // R10: the dev host runs GPU windows, not the webview shell, whose
        // page has the browser's own dev loop.
        format!(
            "this program reaches `{module}` (its `{symbol}`), which the JavaScript dev host \
             does not run: {why}, and the dev host runs `std::gfx` and `std::ui` only (a \
             webview's page has the browser's own dev loop). Run it natively, with \
             `vilan run --backend rust` and without `--watch` or `--inspect`"
        )
    };
    Error {
        trace: Vec::new(),
        note: None,
        span: Span::default(),
        msg,
    }
}

/// The `__`-named free externs whose implementations live in the helper table:
/// a std module binds `[extern("__name")]`, and transforming a call through
/// one marks its helper for emission. Returns the canonical `'static` name.
fn extern_helper(symbol: &str) -> Option<&'static str> {
    const EXTERN_HELPERS: &[&str] = &[
        "__hmr_active",
        "__hmac_sha512",
        "__pbkdf2_sha512",
        "__sha256",
        "__sha384",
        "__sha512",
        "__random_bytes",
        "__db_run",
        "__db_all",
        "__db_get",
        "__db_null",
        "__db_bytes",
        "__db_column",
        "__db_is_null",
        "__db_close",
        "__db_exec_guarded",
        "__db_run_guarded",
        "__with_finally",
        "__guarded",
        "__guarded_async",
        "__with_finally_async",
        "__fs_close",
        "__fs_close_awaited",
        "__fs_stat",
        "__fs_read_dir_all",
        "__fs_watch",
        "__fs_watch_stop",
        "__stdin_line",
        "__stdin_bytes",
        "__term_enter",
        "__term_leave",
        "__stdout_write",
        "__local_get",
        "__response_header",
        "__http_read_body",
        "__http_body_next",
        "__http_claim_body",
        "__http_refuse",
        "__http_find",
        "__http_body_left_unread",
        "__http_respond",
        "__http_refused_body_census",
        "__session_get",
        "__dom_window",
        "__dom_active_element",
        "__dom_computed_style",
        "__dom_bounding_rect",
        "__dom_query_all",
        "__dom_cut_run",
        "__dom_remove_run",
        "__dom_run_nodes",
        "__dom_run_holds",
        "__router_path",
        "__router_url",
        "__router_state",
        "__module_dir",
        "__percent_encode",
        "__dial_on_abort",
        "__percent_decode",
        "__nursery_new",
        "__nursery_new_detached",
        "__nursery_has_spawned",
        "__nursery_run",
        "__sleep",
        "__timer",
        "__chunk_arm",
        "__chunk_ready",
        "__chunk_load",
        "__chunk_preload",
        "__is_null",
        "__trace_line",
        "__trace_task",
        "__trace_run",
        "__image_decode",
        "__image_sniff",
        "__image_from_rgba",
        "__image_width",
        "__image_height",
        "__image_rgba",
        "__image_resize",
        "__image_crop",
        "__image_encode",
    ];
    EXTERN_HELPERS.iter().find(|name| **name == symbol).copied()
}

/// The JS source for a runtime helper an intrinsic call needs. `__parse_i32`
/// returns the `Option<i32>` array form (`[0, n]` = `Some`, `[1]` = `None`).
fn helper_source(name: &str) -> &'static str {
    match name {
        // STRICT parses: the whole (trimmed) text must be the number — trailing
        // garbage, a fractional part on an integer, or an out-of-range value is
        // `None`, not a truncation (`parseInt`'s liberality said the wrong thing).
        "__parse_i32" => {
            "function __parse_i32(text) {\n\
             \tconst trimmed = text.trim();\n\
             \tconst value = Number(trimmed);\n\
             \treturn /^[+-]?[0-9]+$/.test(trimmed) && value >= -2147483648 && value <= 2147483647 ? [ 0, value ] : [ 1 ];\n\
             }"
        }
        "__parse_f64" => {
            "function __parse_f64(text) {\n\
             \tconst trimmed = text.trim();\n\
             \tconst value = Number(trimmed);\n\
             \treturn trimmed === \"\" || Number.isNaN(value) ? [ 1 ] : [ 0, value ];\n\
             }"
        }
        "__try_parse_json" => {
            "function __try_parse_json(text) {\n\
             \ttry {\n\
             \t\treturn [ 0, JSON.parse(text) ];\n\
             \t} catch (error) {\n\
             \t\treturn [ 1 ];\n\
             \t}\n\
             }"
        }
        // Route chunks (`bundle-splitting.md` §2/§3). The registry is created on
        // first touch and lives on `globalThis` because a chunk is a separate
        // module with no lexical view of the entry bundle. `base` is captured
        // from the entry's own <script> — a classic script's relative `import()`
        // resolves against the DOCUMENT's URL, which is the route the user is
        // on, so a bare `./chunk.js` would miss on every nested path. Node (and
        // any host without `document`) resolves relative to the importing file,
        // which is already right.
        "__chunk_registry" => {
            "function __chunk_registry() {\n\
             \tlet chunks = globalThis.__vilan_chunks;\n\
             \tif (chunks === undefined) {\n\
             \t\tlet base = \"\";\n\
             \t\tif (typeof document !== \"undefined\" && document.currentScript && document.currentScript.src) {\n\
             \t\t\tbase = document.currentScript.src;\n\
             \t\t}\n\
             \t\tchunks = { fn: Object.create(null), url: Object.create(null), loaded: Object.create(null), pending: Object.create(null), base: base };\n\
             \t\tglobalThis.__vilan_chunks = chunks;\n\
             \t}\n\
             \treturn chunks;\n\
             }"
        }
        // The route arm a value selects. An enum emits as `[tag, ..]`, and the
        // gate only ever sees the subject of a route `match`, so the tag is the
        // first slot; anything else is a build with no chunk map, where every
        // arm reports ready.
        "__chunk_arm" => {
            "function __chunk_arm(value) {\n\
             \treturn Array.isArray(value) ? value[0] : -1;\n\
             }"
        }
        // An arm with no entry in the map needs no chunk — which is every arm of
        // every single-file build, so `swap_split` is `swap` there.
        "__chunk_ready" => {
            "function __chunk_ready(arm) {\n\
             \tconst chunks = __chunk_registry();\n\
             \treturn chunks.url[arm] === undefined || chunks.loaded[arm] === true;\n\
             }"
        }
        // A failed fetch reports and does NOT continue: the route signal never
        // advances, so the previous view stays and the navigation simply did not
        // happen (`bundle-splitting.md` §2). `failed` carries the reason to
        // `std::web::router::chunk_error` (§S3) — without it a failure left
        // `pending()` stuck true forever, since only the success path cleared
        // it. The in-flight promise is dropped on failure so the next attempt
        // refetches.
        "__chunk_load" => {
            "function __chunk_load(arm, then, failed) {\n\
             \tconst chunks = __chunk_registry();\n\
             \tif (chunks.url[arm] === undefined || chunks.loaded[arm] === true) {\n\
             \t\tthen();\n\
             \t\treturn;\n\
             \t}\n\
             \tlet inflight = chunks.pending[arm];\n\
             \tif (inflight === undefined) {\n\
             \t\tconst url = chunks.url[arm];\n\
             \t\tconst specifier = chunks.base === \"\" ? \"./\" + url : new URL(url, chunks.base).href;\n\
             \t\tinflight = import(specifier).then(() => {\n\
             \t\t\tchunks.loaded[arm] = true;\n\
             \t\t\tdelete chunks.pending[arm];\n\
             \t\t}, (error) => {\n\
             \t\t\tdelete chunks.pending[arm];\n\
             \t\t\tconsole.error(\"[vilan] route chunk \" + url + \" failed to load\", error);\n\
             \t\t\tthrow error;\n\
             \t\t});\n\
             \t\tchunks.pending[arm] = inflight;\n\
             \t}\n\
             \tinflight.then(then, (error) => {\n\
             \t\tfailed(String(error));\n\
             \t});\n\
             }"
        }
        // The boot preload's fire-and-forget half (`bundle-splitting.md` §S3);
        // `std::web::ui::chunk_preload` computes the arm and calls this. Failure is
        // silent — `__chunk_load` has already reported it, and the gate's own
        // load surfaces it on `chunk_error()`.
        "__chunk_preload" => {
            "function __chunk_preload(arm) {\n\
             \t__chunk_load(arm, () => {}, () => {});\n\
             }"
        }
        // `std::web::ui::mount_target` (A24, fullstack-dx.md §9.5): the one peek at
        // whether a host value is JS `null`/`undefined` — `Element` (and any
        // other opaque `external struct` handle) has no vilan-visible way to
        // ask this itself.
        "__is_null" => {
            "function __is_null(value) {\n\treturn value === null || value === undefined;\n}"
        }
        // A118: HALF-OPEN, `[low, high)` — the contract `docs/std/numbers.md`
        // has always stated, and the one the float twin below has always
        // implemented (`Math.random()` is itself `[0, 1)`). The `+ 1` made the
        // integer arm inclusive, so `random::range(1, 7)` answered 7 about one
        // run in eight while the doc beside it said `1..=6`. A degenerate range
        // answers `low`: `high - low` is 0, and there is nothing else to answer.
        "__random_int" => {
            "function __random_int(low, high) {\n\
             \treturn Math.floor(Math.random() * (high - low)) + low;\n\
             }"
        }
        "__random_float" => {
            "function __random_float(low, high) {\n\
             \treturn Math.random() * (high - low) + low;\n\
             }"
        }
        // `process::args()` — the script's own arguments: `process.argv` is
        // `[node, script, ...args]`, so the tail past index 2 is what the program
        // was invoked with. `slice` returns a fresh array (no aliasing the live
        // `argv`), matching `List` value semantics.
        "__args" => {
            "function __args() {\n\
             \treturn process.argv.slice(2);\n\
             }"
        }
        // `Shared::new(value)` — a one-field object cell. An object (not an array)
        // is returned by reference from `__clone`, so the cell is shared, not
        // snapshotted — exactly the `Shared` semantics.
        "__shared_new" => {
            "function __shared_new(value) {\n\
             \treturn { v: value };\n\
             }"
        }
        // `Shared.identity()` — the cell's identity, stamped on the first ask
        // and kept (M66). `??=` writes only when the property is absent, so the
        // first caller mints and every later one reads; the counter starts at 1
        // so no identity is ever `0 - 1`, the sentinel the rpc runtime's
        // capability table uses for "no cell identity applies".
        "__shared_identity" => {
            "let __shared_identity_next = 1;\n\
             function __shared_identity(cell) {\n\
             \treturn cell.__id ??= __shared_identity_next++;\n\
             }"
        }
        // `process::env(key): Option<str>` — a missing variable reads back
        // `undefined`, which becomes `None`; otherwise `Some(value)`.
        "__env" => {
            "function __env(key) {\n\
             \tconst value = process.env[key];\n\
             \treturn value === undefined ? [ 1 ] : [ 0, value ];\n\
             }"
        }
        // `List.get(i): Option<T>` — bounds-checked, returning the `Option` array
        // form. Clones the element so the returned value can't alias the list
        // (value semantics; views are second-class and can't escape).
        "__list_get" => {
            "function __list_get(list, index) {\n\treturn index >= 0 && index < list.length ? [ 0, __clone(list[index]) ] : [ 1 ];\n}"
        }
        // WebCrypto glue (std::crypto): HMAC-SHA-512 over `crypto.subtle`.
        "__hmac_sha512" => {
            "async function __hmac_sha512(key, data) {\n\
             \tconst imported = await crypto.subtle.importKey(\"raw\", key, { name: \"HMAC\", hash: \"SHA-512\" }, false, [ \"sign\" ]);\n\
             \treturn new Uint8Array(await crypto.subtle.sign(\"HMAC\", imported, data));\n\
             }"
        }
        // PBKDF2-HMAC-SHA-512 via `crypto.subtle.deriveBits`.
        "__pbkdf2_sha512" => {
            "async function __pbkdf2_sha512(password, salt, iterations, bits) {\n\
             \tconst imported = await crypto.subtle.importKey(\"raw\", password, \"PBKDF2\", false, [ \"deriveBits\" ]);\n\
             \treturn new Uint8Array(await crypto.subtle.deriveBits({ name: \"PBKDF2\", salt, iterations, hash: \"SHA-512\" }, imported, bits));\n\
             }"
        }
        // Unkeyed content digests (kolt.local 024) via `crypto.subtle.digest`.
        // Async because WebCrypto is — the std::crypto stance (`std/misc.md`);
        // a path that cannot suspend binds the host primitive as an extern
        // instead, so there is deliberately no sync twin here.
        "__sha256" => {
            "async function __sha256(data) {\n\treturn new Uint8Array(await crypto.subtle.digest(\"SHA-256\", data));\n}"
        }
        "__sha384" => {
            "async function __sha384(data) {\n\treturn new Uint8Array(await crypto.subtle.digest(\"SHA-384\", data));\n}"
        }
        "__sha512" => {
            "async function __sha512(data) {\n\treturn new Uint8Array(await crypto.subtle.digest(\"SHA-512\", data));\n}"
        }
        // Web Storage glue (std::web::storage): a missing key reads null; flatten to "".
        // A120 S3: one header off a host `fetch` Response. `Headers` is not a
        // plain object — its entries are not own properties, so the `JsonValue`
        // reading `std::http::Request::header` uses on node's request object
        // cannot serve here — and `Headers.get` answers `null` for a header
        // that is not there. The absent case is `""`, which is
        // `__local_get`'s convention at this boundary and is unambiguous: a
        // present header with an empty value and an absent one are the same
        // fact to every caller this has.
        "__response_header" => {
            "function __response_header(response, name) {\n\
             \treturn (response && response.headers ? response.headers.get(name) : null) ?? \"\";\n\
             }"
        }
        // M164: `std::http`'s lazy request body. Read whole on the FIRST call and
        // kept on the request object, so a later `bytes()` answers the same
        // promise; at most `limit` bytes — a declared `Content-Length` over it is
        // refused before a byte of the body is read, a chunked body is counted
        // per `data` event and refused at the chunk that crosses it. A refusal is
        // `__http_refusal`'s `413`, and the read rejects with its `AbortError`:
        // the handler ends as a cancelled task does, and `__http_respond` keeps
        // that quiet. A client that goes away mid-body (`error`, node's
        // `aborted`) ends it the same way — before M164 that rejection reached
        // node unhandled and ended the process. The `error` listener stays on:
        // node raises a request's `error` only to a listener, and a second one
        // with none would.
        "__http_read_body" => {
            "function __http_read_body(request, response, limit) {\n\
             \tif (request.__vilan_body !== undefined) return request.__vilan_body;\n\
             \trequest.__vilan_body = new Promise((resolve, reject) => {\n\
             \t\tconst refuse = () => reject(__http_refusal(request, response, 413, \"the request body is larger than \" + limit + \" bytes\"));\n\
             \t\trequest.on(\"error\", () => reject(__http_cancel(\"the client went away before the request body arrived\")));\n\
             \t\tif (request.readableEnded || response.writableEnded) {\n\
             \t\t\treject(__http_cancel(\"the request body was read after the request was answered\"));\n\
             \t\t\treturn;\n\
             \t\t}\n\
             \t\tconst declared = request.headers[\"content-length\"];\n\
             \t\tif (declared !== undefined && Number(declared) > limit) {\n\
             \t\t\trefuse();\n\
             \t\t\treturn;\n\
             \t\t}\n\
             \t\tconst chunks = [];\n\
             \t\tlet total = 0;\n\
             \t\trequest.on(\"data\", (chunk) => {\n\
             \t\t\ttotal += chunk.length;\n\
             \t\t\tif (total > limit) {\n\
             \t\t\t\tchunks.length = 0;\n\
             \t\t\t\trefuse();\n\
             \t\t\t\treturn;\n\
             \t\t\t}\n\
             \t\t\tchunks.push(chunk);\n\
             \t\t});\n\
             \t\trequest.once(\"end\", () => resolve(Buffer.concat(chunks, total)));\n\
             \t});\n\
             \treturn request.__vilan_body;\n\
             }"
        }
        // M176: `std::http`'s request body as a STREAM — `BodyReader::next`. The
        // first call starts it (the cap's declared-length check, then the
        // listeners); every call queues a waiter and pumps. The pump answers
        // waiters from what has arrived — at most `size` bytes each, a node
        // chunk split with `subarray` when it is longer (two disjoint views, so
        // neither is ever overwritten) — and RESUMES the request only while a
        // waiter has nothing to take, pausing it again the moment none is
        // waiting: a paused `IncomingMessage` stops node's parser reading the
        // socket once its buffer fills, so the client's writes stall rather
        // than the server buffering an upload nobody asked for yet. Every piece
        // is counted against `limit` as it arrives (`__http_refusal`'s `413`,
        // mid-stream too: the rest is never read); a client gone mid-body, a
        // refusal, or a read after the answer FAILS the stream, and every
        // waiter, then and later, rejects with that cancellation. The end is
        // `[ 1 ]` (`None`), a piece `[ 0, chunk ]`.
        "__http_body_next" => {
            "function __http_body_next(request, response, limit, size) {\n\
             \tlet stream = request.__vilan_stream;\n\
             \tif (stream === undefined) {\n\
             \t\tstream = request.__vilan_stream = { chunks: [], ended: false, failure: null, waiters: [] };\n\
             \t\tstream.pump = () => {\n\
             \t\t\twhile (stream.waiters.length > 0) {\n\
             \t\t\t\tif (stream.failure !== null) {\n\
             \t\t\t\t\tstream.waiters.shift().reject(stream.failure);\n\
             \t\t\t\t} else if (stream.chunks.length > 0) {\n\
             \t\t\t\t\tconst waiter = stream.waiters.shift();\n\
             \t\t\t\t\tconst chunk = stream.chunks[0];\n\
             \t\t\t\t\tif (chunk.length <= waiter.size) {\n\
             \t\t\t\t\t\tstream.chunks.shift();\n\
             \t\t\t\t\t\twaiter.resolve([ 0, chunk ]);\n\
             \t\t\t\t\t} else {\n\
             \t\t\t\t\t\tstream.chunks[0] = chunk.subarray(waiter.size);\n\
             \t\t\t\t\t\twaiter.resolve([ 0, chunk.subarray(0, waiter.size) ]);\n\
             \t\t\t\t\t}\n\
             \t\t\t\t} else if (stream.ended) {\n\
             \t\t\t\t\tstream.waiters.shift().resolve([ 1 ]);\n\
             \t\t\t\t} else {\n\
             \t\t\t\t\trequest.resume();\n\
             \t\t\t\t\treturn;\n\
             \t\t\t\t}\n\
             \t\t\t}\n\
             \t\t\tif (!stream.ended && stream.failure === null) request.pause();\n\
             \t\t};\n\
             \t\tstream.fail = (error) => {\n\
             \t\t\tif (stream.failure === null) stream.failure = error;\n\
             \t\t\tstream.chunks.length = 0;\n\
             \t\t\tstream.pump();\n\
             \t\t};\n\
             \t\tconst declared = request.headers[\"content-length\"];\n\
             \t\tif (request.readableEnded || response.writableEnded) {\n\
             \t\t\tstream.fail(__http_cancel(\"the request body was read after the request was answered\"));\n\
             \t\t} else if (declared !== undefined && Number(declared) > limit) {\n\
             \t\t\t__http_refusal(request, response, 413, \"the request body is larger than \" + limit + \" bytes\");\n\
             \t\t} else {\n\
             \t\t\tlet total = 0;\n\
             \t\t\trequest.on(\"error\", () => stream.fail(__http_cancel(\"the client went away before the request body arrived\")));\n\
             \t\t\trequest.on(\"data\", (chunk) => {\n\
             \t\t\t\ttotal += chunk.length;\n\
             \t\t\t\tif (total > limit) {\n\
             \t\t\t\t\t__http_refusal(request, response, 413, \"the request body is larger than \" + limit + \" bytes\");\n\
             \t\t\t\t\treturn;\n\
             \t\t\t\t}\n\
             \t\t\t\tstream.chunks.push(chunk);\n\
             \t\t\t\tstream.pump();\n\
             \t\t\t});\n\
             \t\t\trequest.once(\"end\", () => {\n\
             \t\t\t\tstream.ended = true;\n\
             \t\t\t\tstream.pump();\n\
             \t\t\t});\n\
             \t\t}\n\
             \t}\n\
             \treturn new Promise((resolve, reject) => {\n\
             \t\tstream.waiters.push({ size, resolve, reject });\n\
             \t\tstream.pump();\n\
             \t});\n\
             }"
        }
        // M176: the one-way-of-reading claim (`std::http`'s `claim_read`): the
        // first claim sticks to the request object — every copy of the vilan
        // `Request` is one host request — and the earlier one is answered.
        "__http_claim_body" => {
            "function __http_claim_body(request, how) {\n\
             \tconst earlier = request.__vilan_claim ?? \"\";\n\
             \tif (earlier === \"\") request.__vilan_claim = how;\n\
             \treturn earlier;\n\
             }"
        }
        // A cancellation, as `__http_respond` recognises one.
        "__http_cancel" => {
            "function __http_cancel(message) {\n\
             \tconst error = new Error(message);\n\
             \terror.name = \"AbortError\";\n\
             \treturn error;\n\
             }"
        }
        // M164/M176: every refusal of a request — a body over its cap (`413`),
        // a malformed form (`400`), a handler reading one body two ways
        // (`500`) — answered the one way. The body stops here: the `data`
        // listeners go, the request pauses, and `__http_linger` stops the
        // socket and keeps the answer from being overtaken by a reset. The
        // status goes out with `Connection: close` — node destroys the socket
        // once it is flushed — with node's own reason phrase, which the native
        // server's table follows (F151). A response already under way cannot
        // become a refusal, so its socket is cut instead. A `5xx` is the
        // server's own fault and is written to stderr too. Answers the
        // cancellation the caller rejects (or throws) with, after failing a
        // stream in progress with it, so a later `next` ends the same way.
        "__http_refusal" => {
            "function __http_refusal(request, response, status, message) {\n\
             \trequest.removeAllListeners(\"data\");\n\
             \trequest.pause();\n\
             \tif (status >= 500) console.error(\"std::http: \" + message);\n\
             \tif (!response.headersSent) {\n\
             \t\tresponse.statusCode = status;\n\
             \t\tresponse.setHeader(\"Content-Type\", \"text/plain\");\n\
             \t\tresponse.setHeader(\"Connection\", \"close\");\n\
             \t\t__http_linger(request);\n\
             \t\tresponse.end(message);\n\
             \t} else {\n\
             \t\trequest.socket.destroy();\n\
             \t}\n\
             \tconst error = __http_cancel(message);\n\
             \tif (request.__vilan_stream !== undefined) request.__vilan_stream.fail(error);\n\
             \treturn error;\n\
             }"
        }
        // `std::http`'s `refuse`: the refusal, thrown — the handler ends there.
        "__http_refuse" => {
            "function __http_refuse(request, response, status, message) {\n\
             \tthrow __http_refusal(request, response, status, message);\n\
             }"
        }
        // M177: where `needle` next occurs in `haystack` at or after `from` —
        // `Buffer.indexOf` over the same memory, which takes a byte sequence
        // where `Uint8Array.indexOf` takes one element. `[ 1 ]` (`None`) when it
        // does not.
        "__http_find" => {
            "function __http_find(haystack, needle, from) {\n\
             \tconst at = Buffer.from(haystack.buffer, haystack.byteOffset, haystack.byteLength).indexOf(needle, from);\n\
             \treturn at < 0 ? [ 1 ] : [ 0, at ];\n\
             }"
        }
        // M164's keep-alive rule: an UNREAD body the connection should not drain
        // — declared over the cap, or chunked (no length to bound the drain by).
        // A body within the cap is left to node, which discards it and keeps the
        // connection; `request.complete` is a body that already arrived whole.
        // M176: a STREAM the handler left unfinished is the same body, with the
        // stream's hold on it let go first (its listeners and what it buffered).
        // Node discards an unread body itself only when nothing ever read from
        // it (`_consuming`), so a started stream within the cap is resumed here
        // with no listener left — node's own discard, by hand.
        "__http_body_left_unread" => {
            "function __http_body_left_unread(request, limit) {\n\
             \tconst stream = request.__vilan_stream;\n\
             \tif (stream !== undefined) {\n\
             \t\trequest.removeAllListeners(\"data\");\n\
             \t\tstream.chunks.length = 0;\n\
             \t\tif (stream.ended || stream.failure !== null) return false;\n\
             \t}\n\
             \tif (request.__vilan_body !== undefined || request.complete) {\n\
             \t\tif (stream !== undefined) request.resume();\n\
             \t\treturn false;\n\
             \t}\n\
             \tconst declared = request.headers[\"content-length\"];\n\
             \tconst leaves = declared === undefined\n\
             \t\t? request.headers[\"transfer-encoding\"] !== undefined\n\
             \t\t: Number(declared) > limit;\n\
             \tif (leaves) __http_linger(request);\n\
             \telse if (stream !== undefined) request.resume();\n\
             \treturn leaves;\n\
             }"
        }
        // M164: a connection closing with body bytes possibly still on the
        // wire half-closes and waits 500 ms before it is destroyed, reading
        // nothing more. Node destroys a `Connection: close` socket the moment
        // the answer is flushed (`destroySoon`), and destroying a socket with
        // unread bytes in it sends a RESET, which can reach the client before it
        // has read its `413` or `401` — so `destroySoon` is this socket's own
        // half-close-and-wait (Go's `rstAvoidanceDelay`; the native server's
        // `LINGER` is the same wait). And node DISCARDS an unread request body
        // after the answer (`_dump`) by reading it to its end, which for a
        // refused upload is the whole upload's bandwidth: marking the request
        // already dumped keeps the socket paused, so the client's writes stall.
        // `_dumped` is node's own flag; were it renamed, node would read and
        // discard again, which is slower and still correct.
        //
        // B687: the socket stops reading HERE, at the decision, not at the
        // answer's flush — between the two, `_dumped` keeps node's parser from
        // ever pausing it, so a client already writing was read until the
        // flush. And it STAYS stopped: node's http server restarts a socket
        // from two places (`IncomingMessage._read` resumes it, and the socket's
        // own `_read` starts its handle), so both are made inert for the half
        // second the socket has left. What it reads after the decision anyway
        // is counted (`globalThis.__vilan_refused_body`, read by
        // `__http_refused_body_census`): an instrument, deciding nothing.
        "__http_linger" => {
            "function __http_linger(request) {\n\
             \tconst socket = request.socket;\n\
             \tif (!socket || socket.__vilan_linger) return;\n\
             \tsocket.__vilan_linger = true;\n\
             \trequest._dumped = true;\n\
             \tconst census = (globalThis.__vilan_refused_body ??= { read: 0, open: new Map() });\n\
             \tcensus.open.set(socket, socket.bytesRead);\n\
             \tsocket.once(\"close\", () => {\n\
             \t\tcensus.read += socket.bytesRead - census.open.get(socket);\n\
             \t\tcensus.open.delete(socket);\n\
             \t});\n\
             \tsocket.pause();\n\
             \tif (socket._handle && socket._handle.reading) {\n\
             \t\tsocket._handle.reading = false;\n\
             \t\tsocket._handle.readStop();\n\
             \t}\n\
             \tsocket.resume = function () {\n\
             \t\treturn this;\n\
             \t};\n\
             \tsocket._read = function () {};\n\
             \tsocket.destroySoon = function () {\n\
             \t\tthis.pause();\n\
             \t\tthis.end();\n\
             \t\tconst timer = setTimeout(() => this.destroy(), 500);\n\
             \t\tif (timer.unref) timer.unref();\n\
             \t};\n\
             }"
        }
        // M164: one request's answer, with a CANCELLATION ended quietly — node
        // ignores the promise a `createServer` callback returns, so a refused
        // body's `AbortError` would otherwise be an unhandled rejection, which
        // ends the process. M179: any other failure (a handler's panic) is
        // reported ONCE, in the line an unobserved task's failure prints (the
        // native server's executor prints the same one), and answered `500`
        // with `Connection: close` when the response has not started — cut off
        // when it has — and the server goes on serving.
        "__http_respond" => {
            "async function __http_respond(response, body) {\n\
             \ttry {\n\
             \t\tawait body();\n\
             \t} catch (error) {\n\
             \t\tif (error && error.name === \"AbortError\") return;\n\
             \t\tconsole.error(\"unhandled task error (spawned in an http request handler): \" + String(error));\n\
             \t\tif (!response.headersSent) {\n\
             \t\t\tresponse.statusCode = 500;\n\
             \t\t\tresponse.setHeader(\"Content-Type\", \"text/plain\");\n\
             \t\t\tresponse.setHeader(\"Connection\", \"close\");\n\
             \t\t\tresponse.end(\"internal server error\");\n\
             \t\t} else if (!response.writableEnded) {\n\
             \t\t\tresponse.destroy();\n\
             \t\t}\n\
             \t}\n\
             }"
        }
        // B687: how many body bytes the server took off its sockets after it
        // decided not to read them (`__http_linger` counts) — the open sockets
        // read live, so the figure is exact at the call. Zero is the contract.
        "__http_refused_body_census" => {
            "function __http_refused_body_census() {\n\
             \tconst census = globalThis.__vilan_refused_body;\n\
             \tif (!census) return 0;\n\
             \tlet read = census.read;\n\
             \tfor (const [socket, start] of census.open) read += socket.bytesRead - start;\n\
             \treturn read;\n\
             }"
        }
        "__local_get" => {
            "function __local_get(key) {\n\treturn localStorage.getItem(key) ?? \"\";\n}"
        }
        "__session_get" => {
            "function __session_get(key) {\n\treturn sessionStorage.getItem(key) ?? \"\";\n}"
        }
        // DOM glue (std::web::dom): `window` is a global property, and the
        // function-extern form addresses only callables — the same reason
        // `__router_path` exists. This is what makes `window` a listen TARGET
        // with the same verbs `Element` carries (`proposal/router.md` §5.1).
        "__dom_window" => "function __dom_window() {\n\treturn window;\n}",
        // `std::web::dom::active_element`: the SAME reason `__dom_window` exists —
        // `document.activeElement` is a global PROPERTY, and the
        // function-extern form addresses only callables, so
        // `[extern("document.activeElement")]` emits a CALL to it (A121; the
        // refusal that says so is `check_global_property_externs`).
        "__dom_active_element" => {
            "function __dom_active_element() {\n\treturn document.activeElement;\n}"
        }
        // `Element::computed_style`: the RESOLVED value of one property. Two
        // host calls behind one binding — `getComputedStyle` hands back a live
        // declaration block and the value is read off it — which is why this
        // is a helper and not a property path.
        "__dom_computed_style" => {
            "function __dom_computed_style(element, name) {\n\
             \treturn getComputedStyle(element).getPropertyValue(name);\n\
             }"
        }
        // `Element::bounding_rect`: ONE `getBoundingClientRect()` (which forces
        // layout) read into the four numbers `std::web::dom`'s `DomRect` carries.
        // The array IS the struct's runtime form — a struct is an array in
        // FIELD ORDER — so this builds a `DomRect` the same way `__parse_i32`
        // builds an `Option`. Its order is `left, top, width, height`, and
        // `DomRect`'s field order in `vilan/std/src/web/dom.vl` must match;
        // `ui_rows.rs`'s `a59_bounding_rect_reads_the_host_box` asserts the
        // four values by name, so a reorder is a red test rather than silence.
        "__dom_bounding_rect" => {
            "function __dom_bounding_rect(element) {\n\
             \tconst rect = element.getBoundingClientRect();\n\
             \treturn [ rect.left, rect.top, rect.width, rect.height ];\n\
             }"
        }
        // `Element::query_selector_all`: the scoped twin of the document-level
        // `Intrinsic::QuerySelectorAll`, and `Array.from` for the same reason —
        // `querySelectorAll` yields a NodeList, which a `List` would mishandle.
        "__dom_query_all" => {
            "function __dom_query_all(element, selector) {\n\
             \treturn Array.from(element.querySelectorAll(selector));\n\
             }"
        }
        // M187: a `std::web::ui` region's RUN of sibling nodes, walked by
        // `nextSibling` — what a DOM Range did before, without the Range. A
        // Range is LIVE until it is collected: the browser updates every one
        // still alive on every mutation of its document, so a Range per row
        // made closing a long list quadratic and slowed everything after it.
        // A walk leaves nothing behind. `__dom_cut_run` takes every node
        // strictly between `after` and `before` into a fresh fragment (a
        // row's order-pass cut); `__dom_remove_run` removes `from` and every
        // node after it up to, not including, `before` (a row's retirement,
        // a region's close).
        "__dom_cut_run" => {
            "function __dom_cut_run(after, before) {\n\
             \tconst fragment = document.createDocumentFragment();\n\
             \tfor (let node = after.nextSibling; node !== null && node !== before; ) {\n\
             \t\tconst next = node.nextSibling;\n\
             \t\tfragment.appendChild(node);\n\
             \t\tnode = next;\n\
             \t}\n\
             \treturn fragment;\n\
             }"
        }
        "__dom_remove_run" => {
            "function __dom_remove_run(from, before) {\n\
             \tfor (let node = from; node !== null && node !== before; ) {\n\
             \t\tconst next = node.nextSibling;\n\
             \t\tnode.remove();\n\
             \t\tnode = next;\n\
             \t}\n\
             }"
        }
        // M187: a run that is LEAVING the document whole, as the set of its
        // top-level nodes, and the question a region inside it asks — does a
        // walk up from my anchor meet one of them. A set, so that a closing
        // run of n rows answers each of the n nested regions in a walk as
        // deep as the nesting, not one as long as the run.
        "__dom_run_nodes" => {
            "function __dom_run_nodes(from, before) {\n\
             \tconst nodes = new Set();\n\
             \tfor (let node = from; node !== null && node !== before; node = node.nextSibling) nodes.add(node);\n\
             \treturn nodes;\n\
             }"
        }
        "__dom_run_holds" => {
            "function __dom_run_holds(nodes, node) {\n\
             \tfor (let walk = node; walk !== null; walk = walk.parentNode) {\n\
             \t\tif (nodes.has(walk)) return true;\n\
             \t}\n\
             \treturn false;\n\
             }"
        }
        // Router glue (std::web::router): `location.pathname` is a global property,
        // which the function-extern form can't address directly.
        "__router_path" => "function __router_path() {\n\treturn location.pathname;\n}",
        // M168: the directory the running module was loaded from — `dist/` for
        // a built server (`dist/server.mjs`), where `std::build` looks for a
        // leg's manifest first. `import.meta.dirname` is node's (20.11+), Deno's
        // and Bun's; a host without it answers `""`, and the working folder is
        // the fallback.
        "__module_dir" => {
            "function __module_dir() {\n\treturn typeof import.meta.dirname === \"string\" ? import.meta.dirname : \"\";\n}"
        }
        // M167: the current entry's state, when it is TEXT — the only kind
        // `std::web::router` writes. The first entry (state `null`) and one
        // another script pushed with an object both read as `""`.
        "__router_state" => {
            "function __router_state() {\n\treturn typeof history.state === \"string\" ? history.state : \"\";\n}"
        }
        // The whole relative URL, for the query and fragment `location.pathname`
        // leaves out. Deliberately NOT what `current_path()` tracks: a route
        // signal that advanced on every `#anchor` would re-render the page for a
        // scroll, so the path signal stays the pathname and this is the reach
        // for the rest.
        "__router_url" => {
            "function __router_url() {\n\treturn location.pathname + location.search + location.hash;\n}"
        }
        // `std::rpc`'s dial listening on its cancel signal (A179): run the
        // handler once on abort — at once when the signal already fired, the
        // way `__sleep` checks first — and hand back the means to take the
        // listener off again, so an abort after the dial settled reaches
        // nothing of the dial's and a long-lived signal does not keep one
        // listener per attempt.
        "__dial_on_abort" => {
            "function __dial_on_abort(signal, handler) {\n\
             \tif (signal.aborted) {\n\
             \t\thandler();\n\
             \t\treturn { detach() {} };\n\
             \t}\n\
             \tconst listener = () => handler();\n\
             \tsignal.addEventListener(\"abort\", listener, { once: true });\n\
             \treturn { detach() { signal.removeEventListener(\"abort\", listener); } };\n\
             }"
        }
        // `std::url::percent_encode` (M181): `encodeURIComponent`, made
        // TOTAL. The host function throws a `URIError` on a lone surrogate, which
        // a JS string can hold and a native (UTF-8) `str` cannot; the retry
        // encodes each one as U+FFFD (`%EF%BF%BD`), the replacement character,
        // rather than failing. The fast path is the host call alone.
        "__percent_encode" => {
            "function __percent_encode(text) {\n\
             \ttry {\n\
             \t\treturn encodeURIComponent(text);\n\
             \t} catch {\n\
             \t\treturn encodeURIComponent(text.replace(/[\\uD800-\\uDBFF](?![\\uDC00-\\uDFFF])|(?<![\\uD800-\\uDBFF])[\\uDC00-\\uDFFF]/g, \"\\uFFFD\"));\n\
             \t}\n\
             }"
        }
        // `std::url::percent_decode` (M181; `std::web::router` re-exports
        // it): `decodeURIComponent`, made TOTAL. The host function throws a
        // `URIError` on a malformed escape (`%zz`, a lone `%`) or on escapes
        // that are not UTF-8, and a URL is attacker-supplied text — a router
        // that crashes on one is a denial of service. So the host function is
        // applied to each MAXIMAL RUN of `%XX` escapes, and a run it refuses
        // stays as written; text that is no escape never reaches it.
        // `vilan_rt::url::percent_decode` is the native twin, rule for rule.
        "__percent_decode" => {
            "function __percent_decode(text) {\n\
             \treturn text.replace(/(?:%[0-9A-Fa-f]{2})+/g, (run) => {\n\
             \t\ttry {\n\
             \t\t\treturn decodeURIComponent(run);\n\
             \t\t} catch {\n\
             \t\t\treturn run;\n\
             \t\t}\n\
             \t});\n\
             }"
        }
        // HMR activity guard (std::web::dev, `hmr.md` §4/§5): true only when a `run
        // --watch` shim installed its `window.__VILAN_HMR__` singleton. A
        // self-contained `typeof` test (safe with no shim, in any host), so the
        // std hooks and `dev::*` calls that guard on it are inert in production
        // and under the interpreter (whose `__hmr_active` arm returns false).
        "__hmr_active" => {
            "function __hmr_active() {\n\treturn typeof globalThis.__VILAN_HMR__ !== \"undefined\";\n}"
        }
        // SQLite glue (std::db): parameter spreads and row/column reads the
        // extern binding forms can't express directly.
        "__db_run" => {
            "function __db_run(statement, parameters) {\n\
             \tconst result = statement.run(...__db_bind(parameters));\n\
             \treturn Number(result.lastInsertRowid ?? 0);\n\
             }"
        }
        "__db_all" => {
            "function __db_all(statement, parameters) {\n\treturn statement.all(...__db_bind(parameters));\n}"
        }
        "__db_get" => {
            "function __db_get(statement, parameters) {\n\
             \tconst row = statement.get(...__db_bind(parameters));\n\
             \treturn row === undefined ? [ 1 ] : [ 0, row ];\n\
             }"
        }
        // M165: the bind list as SQLite takes it, the native binder's rule
        // (`vilan-rt-sqlite`'s `bind`): a `bool` is the integer 0 or 1 (node
        // refuses a JS boolean), an `Option` already arrived as its payload or
        // `null`, and a `Bytes` is the BLOB it already is. Since M175 the public
        // bind list is `List<dyn SqlValue>`, which the checker types, and its
        // elements arrive here through their own `sql_value()`; so typed code
        // cannot reach the refusal below. It stays as the backstop for std's
        // internal `List<any>` caller (the migrator's guarded run), naming the
        // index rather than node's own sentence ("Unknown named parameter '0'").
        "__db_bind" => {
            "function __db_bind(parameters) {\n\
             \treturn parameters.map((value, index) => {\n\
             \t\tswitch (typeof value) {\n\
             \t\t\tcase \"number\":\n\
             \t\t\tcase \"bigint\":\n\
             \t\t\tcase \"string\":\n\
             \t\t\t\treturn value;\n\
             \t\t\tcase \"boolean\":\n\
             \t\t\t\treturn value ? 1 : 0;\n\
             \t\t}\n\
             \t\tif (value === null || value instanceof Uint8Array) {\n\
             \t\t\treturn value;\n\
             \t\t}\n\
             \t\tconst shape = Array.isArray(value) ? \"a struct, tuple, list or enum value\" : typeof value === \"function\" ? \"a closure\" : value === undefined ? \"an absent value\" : \"a host object\";\n\
             \t\tthrow new Error(\"std::db: cannot bind the parameter at index \" + index + \" of \" + parameters.length + \": \" + shape + \" is not a SQLite value (bind a number, a str, a bool, Bytes, or an Option of one)\");\n\
             \t});\n\
             }"
        }
        // M165: an `Option` landing at an `any` position is its payload or
        // `null`, unwrapped `depth` layers (`Program::any_option_coercions`) —
        // the native backend's `Any::from` at the same positions.
        "__any_option" => {
            "function __any_option(value, depth) {\n\
             \tfor (let level = 0; level < depth; level++) {\n\
             \t\tif (value[0] !== 0) {\n\
             \t\t\treturn null;\n\
             \t\t}\n\
             \t\tvalue = value[1];\n\
             \t}\n\
             \treturn value;\n\
             }"
        }
        // M175: SQL's NULL, as `Option`'s `SqlValue` impl answers it for `None`.
        "__db_null" => "function __db_null() {\n\treturn null;\n}",
        // M195: a BLOB column is the `Uint8Array` node answers; any other
        // column reads as the UTF-8 of its text, SQLite's `CAST(value AS BLOB)`
        // (`vilan-rt-sqlite`'s `Row::bytes` answers the same).
        "__db_bytes" => {
            "function __db_bytes(row, name) {\n\
             \tconst value = row[name];\n\
             \treturn value instanceof Uint8Array ? value : new TextEncoder().encode(String(value));\n\
             }"
        }
        "__db_column" => "function __db_column(row, name) {\n\treturn row[name];\n}",
        "__db_is_null" => {
            "function __db_is_null(row, name) {\n\treturn row[name] === null || row[name] === undefined;\n}"
        }
        // `Database`'s `Drop` closes the handle (destruction.md §9). No public
        // `close()` surfaces this — the destructor is the only caller.
        "__db_close" => "function __db_close(database) {\n\tdatabase.close();\n}",
        // The migrator's guard (`db-migrations.md` §6). `vilan` has no
        // `try`/`catch`, and `Database.migrate` has to name the step that
        // failed and roll its transaction back — so the catch lives here, in
        // the same `Option` array form `__db_get` and `__fs_stat` already use
        // at this boundary: `[ 1 ]` on success, `[ 0, message ]` on a throw.
        //
        // These are NOT public surface. Whether `std::db` should offer a
        // `Result`-returning `try_exec` is a real question about the module's
        // error posture — everything else in it throws — and it deserves its
        // own answer rather than arriving as a side effect of migrations.
        //
        // `error.message` is what `node:sqlite` puts the SQLite diagnosis in
        // (`no such table: taks`); the `String(error)` fallback covers a throw
        // of something that is not an Error at all.
        "__db_exec_guarded" => {
            "function __db_exec_guarded(database, sql) {\n\
             \ttry {\n\
             \t\tdatabase.exec(sql);\n\
             \t\treturn [ 1 ];\n\
             \t} catch (error) {\n\
             \t\treturn [ 0, error && error.message ? error.message : String(error) ];\n\
             \t}\n\
             }"
        }
        "__db_run_guarded" => {
            "function __db_run_guarded(statement, parameters) {\n\
             \ttry {\n\
             \t\tstatement.run(...__db_bind(parameters));\n\
             \t\treturn [ 1 ];\n\
             \t} catch (error) {\n\
             \t\treturn [ 0, error && error.message ? error.message : String(error) ];\n\
             \t}\n\
             }"
        }
        // The reactive core's two exception seams (`std::reactive`, tracker
        // B292). vilan has no `try`/`catch` syntax, so the runtime's is glue
        // here, in the `__db_*_guarded` shape above.
        //
        // `__with_finally` is the one the drain loop wants: an observer that
        // throws unwound past `draining = false` and left the turn draining
        // forever, and a FINALLY restores the flag without touching the throw
        // — the original error keeps its type, its message and its stack, and
        // leaves from where it was thrown. Nothing is allocated per call, which
        // is what lets the drain hot path carry it.
        "__with_finally" => {
            "function __with_finally(body, after) {\n\
             \ttry {\n\
             \t\tbody();\n\
             \t} finally {\n\
             \t\tafter();\n\
             \t}\n\
             }"
        }
        // The reactive trace's three seams (`std::reactive::trace`, E257 S8).
        // A line goes where `dbg` writes: stderr under a process (and so to
        // a debugger through the inspector's console events), the console in
        // the browser. A queued wake's task is made on the waking write's
        // stack (`console.createTask`), held by token on `globalThis` (the
        // helpers are declarations; state of their own would need a
        // declaration order), and the wake runs inside it — the host's async
        // stack tagging, which a debugger shows as the waking write under
        // the woken frame. A host without tasks runs the body plainly.
        "__trace_line" => {
            "function __trace_line(line) {\n\
             \tif (typeof process === \"object\") {\n\
             \t\tconsole.error(line);\n\
             \t} else {\n\
             \t\tconsole.log(line);\n\
             \t}\n\
             }"
        }
        "__trace_task" => {
            "function __trace_task(token, name) {\n\
             \tif (typeof console.createTask === \"function\") {\n\
             \t\t(globalThis.__vilan_trace_tasks ??= new Map()).set(token, console.createTask(name));\n\
             \t}\n\
             }"
        }
        "__trace_run" => {
            "function __trace_run(token, body) {\n\
             \tconst tasks = globalThis.__vilan_trace_tasks;\n\
             \tconst task = tasks === undefined ? undefined : tasks.get(token);\n\
             \tif (task === undefined) {\n\
             \t\tbody();\n\
             \t\treturn;\n\
             \t}\n\
             \ttasks.delete(token);\n\
             \ttask.run(body);\n\
             }"
        }
        // `__guarded` is the one a loop that must FINISH wants — `Owner`'s
        // cleanup group, where a throwing cleanup would otherwise leave every
        // later one in the group undisposed. `None` when `body` returned;
        // `Some(text)` with the host's own diagnosis when it threw, the same
        // `error.message`-else-`String(error)` reading as the db pair.
        "__guarded" => {
            "function __guarded(body) {\n\
             \ttry {\n\
             \t\tbody();\n\
             \t\treturn [ 1 ];\n\
             \t} catch (error) {\n\
             \t\treturn [ 0, error && error.message ? error.message : String(error) ];\n\
             \t}\n\
             }"
        }
        // `__guarded` for a body that SUSPENDS (`std::rpc`'s `HttpTransport`,
        // tracker B374). The sync twin cannot serve: a rejected host promise
        // is not a throw on the calling stack, so `try { body() }` around a
        // `fetch` catches nothing and the rejection leaves the process as an
        // unhandled one — which is exactly how an unreachable host used to
        // take the program down through a transport whose own contract says
        // `Err(reason)`. It answers the `Result` array form (`[ 0, value ]` /
        // `[ 1, reason ]`) rather than `__guarded`'s `Option`, because the
        // value is what the caller came for.
        //
        // The host's `fetch` rejection is the reason this reads `cause` too:
        // its own message is the bare "fetch failed", and everything an
        // operator needs — `connect ECONNREFUSED 127.0.0.1:59999` — is on the
        // cause undici hangs off it.
        "__guarded_async" => {
            "async function __guarded_async(body) {\n\
             \ttry {\n\
             \t\treturn [ 0, await body() ];\n\
             \t} catch (error) {\n\
             \t\tlet reason = error && error.message ? error.message : String(error);\n\
             \t\tif (error && error.cause && error.cause.message) {\n\
             \t\t\treason = reason + \": \" + error.cause.message;\n\
             \t\t}\n\
             \t\treturn [ 1, reason ];\n\
             \t}\n\
             }"
        }
        // `__with_finally` for a body that SUSPENDS (`std::time::Debounce`'s
        // driving loop, tracker B277). It is a separate helper rather than a
        // thenable test inside `__with_finally` on purpose: the sync one is on
        // the reactive drain's hot path and the async one is not, and "does
        // this body suspend" is a question the compiler already answered at the
        // call site. An abort — the nursery's cancellation reaching the loop's
        // parked `wait` — is an ordinary rejection through `await`, so the
        // `finally` runs on it exactly as it does on a normal return.
        "__with_finally_async" => {
            "async function __with_finally_async(body, after) {\n\
             \ttry {\n\
             \t\tawait body();\n\
             \t} finally {\n\
             \t\tafter();\n\
             \t}\n\
             }"
        }
        // `File`'s `Drop` (filesystem.md §5.1; kolt.local 031 Q1, ruled
        // (a)+(c) and scoped to `File` alone). `FileHandle.close()` returns a
        // promise and a destructor cannot await, so the drop INITIATES the
        // close without waiting: data already written is safe (a resolved
        // write was handed to the OS), and the process cannot exit under the
        // pending close (it holds the event loop). What is lost is the
        // close's own ERROR — reported here rather than left to take the
        // process down as an unhandled rejection. `with_file` is the spelling
        // in which the close is awaited and its failure observable.
        "__fs_close" => {
            "function __fs_close(file) {\n\
             \tfile.close().catch((error) => {\n\
             \t\tconsole.error(\"vilan: closing a dropped file failed:\", error);\n\
             \t});\n\
             }"
        }
        // `with_file`'s close — awaited, so a failure to close is a failure
        // of `with_file` itself. The handle's `Drop` still runs at scope end
        // and re-enters `close()` fire-and-forget; the host close is
        // idempotent (a second call resolves against the already-closed
        // handle), so the safety net stays benign behind the awaited path.
        "__fs_close_awaited" => {
            "async function __fs_close_awaited(file) {\n\tawait file.close();\n}"
        }
        // `std::fs::stat` (F13, fullstack-dx.md §9.3): `fs.promises.stat`
        // wrapped so a missing path reads back the `Option` array `None`
        // instead of throwing — vilan has no `try`/`catch`, so the ENOENT
        // catch has to live here. Every other failure re-throws, matching
        // `read_bytes`/`read_dir`/`read_file_to_str`'s posture. The dynamic
        // `import` is self-contained on purpose (no co-declared static
        // import to coordinate with, the same reason `__hmac_sha512` reaches
        // for the global `crypto` instead) and Node caches module resolution,
        // so a hot loop does not re-resolve the module per call.
        "__fs_stat" => {
            "async function __fs_stat(path) {\n\
             \tconst fsPromises = await import(\"node:fs/promises\");\n\
             \ttry {\n\
             \t\treturn [ 0, await fsPromises.stat(path) ];\n\
             \t} catch (error) {\n\
             \t\tif (error && error.code === \"ENOENT\") return [ 1 ];\n\
             \t\tthrow error;\n\
             \t}\n\
             }"
        }
        // `std::fs::read_dir_all` (kolt.local 019): `fs.promises.readdir`
        // under `{ recursive: true }` — an option-object argument the extern
        // binding forms cannot spell, so the call lives here (the same reason
        // `__fs_stat` does). No `try`/`catch`: a missing or unreadable
        // directory throws host-side, matching `read_dir`'s posture. The
        // dynamic `import` is self-contained on purpose, and Node caches
        // module resolution, so a hot loop does not re-resolve it per call.
        // Entries come back `/`-separated on every host. node's recursive
        // `readdir` joins with the PLATFORM separator, so on Windows a nested
        // entry arrived as `sub\\c.txt` — one component to `std::path`, which
        // is POSIX-shaped by ruling (kolt.local 017: a separator-aware path
        // module would make every derived cache key, asset url and golden
        // host-dependent). Normalizing here rather than in `read_dir_all`
        // keeps the whole language on one path shape, and this is the only
        // place in std where a host hands back a joined path.
        //
        // Gated on `path.sep`, NOT unconditional: a backslash is a LEGAL
        // filename byte on Linux, so rewriting it there would corrupt a real
        // name to fix a problem that platform does not have. On Windows a
        // filename cannot contain one, so splitting is unambiguous exactly
        // where it runs. (backlog N25)
        "__fs_read_dir_all" => {
            "async function __fs_read_dir_all(path) {\n\
             \tconst fsPromises = await import(\"node:fs/promises\");\n\
             \tconst nodePath = await import(\"node:path\");\n\
             \tconst entries = await fsPromises.readdir(path, { recursive: true });\n\
             \tif (nodePath.sep === \"/\") return entries;\n\
             \treturn entries.map((entry) => entry.split(nodePath.sep).join(\"/\"));\n\
             }"
        }
        // `std::fs::Watcher` (kolt.local 020, which owns the watch surface
        // whole). The mechanism is a stat-diffing POLL, not `node:fs`'s own
        // `watch`: that binding coalesces and duplicates events, folds
        // creation, deletion and renaming into one ambiguous `"rename"`,
        // varies by platform and node version on recursive watching, can
        // report a null filename on macOS, and throws outright on a path that
        // does not exist yet. Comparing two `stat`s promises strictly more —
        // Created / Modified / Removed, unambiguous everywhere — and it is the
        // choice the compiler made for its own `--watch` loop
        // (`proposals/proposal/watch-mode.md`).
        //
        // The loop lives here rather than in `fs.vl` for two reasons the
        // language decides: it must own a host timer and a wake queue, and a
        // walk of a live tree hits paths that vanish between the `readdir` and
        // the `stat`, which `vilan` has no `try`/`catch` to absorb. It calls
        // the same `fs.promises.stat` that `std::fs::stat` wraps and compares
        // the same `mtimeMs`/`size` that `Stat` exposes.
        //
        // A self-rescheduling `setTimeout`, deliberately NOT `setInterval`:
        // the scan is asynchronous, and an interval would stack overlapping
        // walks on a tree slower to read than the period. Entry keys are
        // `/`-separated on every host, the same normalization
        // `__fs_read_dir_all` applies and for the same ruling (kolt.local
        // 017), and gated on `path.sep` for the same reason — a backslash is a
        // legal filename byte on Unix.
        //
        // A directory's own mtime moves whenever its contents do, so a
        // directory reports Created and Removed but never Modified: that event
        // would restate an entry change the watcher has already reported
        // individually, and it does not fire uniformly across filesystems
        // anyway. A poll that fails for a reason other than absence reports to
        // stderr and keeps watching — a permissions error on one tick is not a
        // reason to silently stop observing.
        "__fs_watch" => {
            "class __Watcher {\n\
             \tconstructor(fsPromises, nodePath, root, recursive, intervalMs) {\n\
             \t\tthis.fs = fsPromises;\n\
             \t\tthis.nodePath = nodePath;\n\
             \t\tthis.root = nodePath.join(root, \".\");\n\
             \t\tthis.recursive = recursive;\n\
             \t\tthis.intervalMs = intervalMs;\n\
             \t\tthis.previous = new Map();\n\
             \t\tthis.queue = [];\n\
             \t\tthis.waiters = [];\n\
             \t\tthis.stopped = false;\n\
             \t\tthis.id = null;\n\
             \t}\n\
             \t__key(path) {\n\
             \t\treturn this.nodePath.sep === \"/\" ? path : path.split(this.nodePath.sep).join(\"/\");\n\
             \t}\n\
             \tasync __stat(path) {\n\
             \t\ttry {\n\
             \t\t\treturn await this.fs.stat(path);\n\
             \t\t} catch (error) {\n\
             \t\t\tif (error && (error.code === \"ENOENT\" || error.code === \"ENOTDIR\")) return null;\n\
             \t\t\tthrow error;\n\
             \t\t}\n\
             \t}\n\
             \tasync __snapshot() {\n\
             \t\tconst seen = new Map();\n\
             \t\tconst rootStat = await this.__stat(this.root);\n\
             \t\tif (rootStat === null) return seen;\n\
             \t\tseen.set(this.__key(this.root), { mtime: rootStat.mtimeMs, size: rootStat.size, dir: rootStat.isDirectory() });\n\
             \t\tif (!rootStat.isDirectory()) return seen;\n\
             \t\tlet names;\n\
             \t\ttry {\n\
             \t\t\tnames = await this.fs.readdir(this.root, { recursive: this.recursive });\n\
             \t\t} catch (error) {\n\
             \t\t\tif (error && error.code === \"ENOENT\") return seen;\n\
             \t\t\tthrow error;\n\
             \t\t}\n\
             \t\tfor (const name of names) {\n\
             \t\t\tconst full = this.nodePath.join(this.root, name);\n\
             \t\t\tconst entry = await this.__stat(full);\n\
             \t\t\tif (entry !== null) seen.set(this.__key(full), { mtime: entry.mtimeMs, size: entry.size, dir: entry.isDirectory() });\n\
             \t\t}\n\
             \t\treturn seen;\n\
             \t}\n\
             \t__diff(current) {\n\
             \t\tconst changes = [];\n\
             \t\tfor (const [ path, now ] of current) {\n\
             \t\t\tconst before = this.previous.get(path);\n\
             \t\t\tif (before === undefined) changes.push({ path: path, kind: [ 0 ] });\n\
             \t\t\telse if (!now.dir && (before.mtime !== now.mtime || before.size !== now.size)) changes.push({ path: path, kind: [ 1 ] });\n\
             \t\t}\n\
             \t\tfor (const path of this.previous.keys()) {\n\
             \t\t\tif (!current.has(path)) changes.push({ path: path, kind: [ 2 ] });\n\
             \t\t}\n\
             \t\tchanges.sort((a, b) => a.path < b.path ? -1 : a.path > b.path ? 1 : 0);\n\
             \t\treturn changes;\n\
             \t}\n\
             \t__arm() {\n\
             \t\tif (this.stopped) return;\n\
             \t\tthis.id = setTimeout(() => this.__tick(), this.intervalMs);\n\
             \t}\n\
             \tasync __tick() {\n\
             \t\tthis.id = null;\n\
             \t\tif (this.stopped) return;\n\
             \t\tlet current;\n\
             \t\ttry {\n\
             \t\t\tcurrent = await this.__snapshot();\n\
             \t\t} catch (error) {\n\
             \t\t\tconsole.error(\"vilan: a filesystem watch poll failed:\", error);\n\
             \t\t\tthis.__arm();\n\
             \t\t\treturn;\n\
             \t\t}\n\
             \t\tif (this.stopped) return;\n\
             \t\tfor (const change of this.__diff(current)) this.queue.push(change);\n\
             \t\tthis.previous = current;\n\
             \t\twhile (this.queue.length > 0 && this.waiters.length > 0) this.waiters.shift().resolve(this.queue.shift());\n\
             \t\tthis.__arm();\n\
             \t}\n\
             \tnext_change(signal) {\n\
             \t\tif (this.queue.length > 0) return Promise.resolve(this.queue.shift());\n\
             \t\tconst sig = signal && signal[0] === 0 ? signal[1] : undefined;\n\
             \t\treturn new Promise((resolve, reject) => {\n\
             \t\t\tif (this.stopped) {\n\
             \t\t\t\treject(\"the watcher was dropped while a change was awaited\");\n\
             \t\t\t\treturn;\n\
             \t\t\t}\n\
             \t\t\tif (sig && sig.aborted) {\n\
             \t\t\t\treject(sig.reason);\n\
             \t\t\t\treturn;\n\
             \t\t\t}\n\
             \t\t\tconst waiter = { resolve: resolve, reject: reject };\n\
             \t\t\tthis.waiters.push(waiter);\n\
             \t\t\tif (sig) sig.addEventListener(\"abort\", () => {\n\
             \t\t\t\tconst parked = this.waiters.indexOf(waiter);\n\
             \t\t\t\tif (parked >= 0) this.waiters.splice(parked, 1);\n\
             \t\t\t\treject(sig.reason);\n\
             \t\t\t}, { once: true });\n\
             \t\t});\n\
             \t}\n\
             \tstop() {\n\
             \t\tif (this.stopped) return;\n\
             \t\tthis.stopped = true;\n\
             \t\tif (this.id !== null) clearTimeout(this.id);\n\
             \t\tthis.id = null;\n\
             \t\tconst waiters = this.waiters;\n\
             \t\tthis.waiters = [];\n\
             \t\tfor (const waiter of waiters) waiter.reject(\"the watcher was dropped while a change was awaited\");\n\
             \t}\n\
             }\n\
             async function __fs_watch(root, recursive, intervalMs) {\n\
             \tconst fsPromises = await import(\"node:fs/promises\");\n\
             \tconst nodePath = await import(\"node:path\");\n\
             \tconst watcher = new __Watcher(fsPromises, nodePath, root, recursive, intervalMs);\n\
             \twatcher.previous = await watcher.__snapshot();\n\
             \twatcher.__arm();\n\
             \treturn watcher;\n\
             }"
        }
        // `Watcher`'s `Drop` — genuinely synchronous, unlike `File`'s
        // (`clearTimeout` is not a promise), so this resource needs no part of
        // Q1's exception. Idempotent: a second stop is a no-op, so the
        // destructor stays benign behind any earlier `drop(watcher)`. No
        // public `stop()` surfaces it — the destructor is the only caller.
        // `std::process`'s stdin (A173 S1, S2): ONE shared pump over
        // `process.stdin`, read incrementally — never to EOF first, so an
        // interactive program answers each line (or key) as it arrives. It
        // holds BYTES (S2: no `setEncoding`, because the key decoder wants
        // bytes), `'data'` appends and `'end'` marks the end, and waiters queue
        // and are answered in order. Two kinds of waiter share it, so a line
        // read and a key read never race for a byte:
        //
        // - a LINE waiter (`__stdin_line`, behind `read_line`/`scan`/`prompt`)
        //   takes the bytes up to the next line ending, decoded as UTF-8 per
        //   line. `\n`, `\r\n` and a lone `\r` each end a line: a `\r`
        //   answers at once and remembers it (`carriage`), so a `\n` arriving
        //   next — in this chunk or the next — is that same ending, and the
        //   split falls identically whatever the chunk boundaries were. At the
        //   end the remainder (if any) is a last line, then `None` (`[1]`);
        // - a BYTES waiter (`__stdin_bytes`, behind `process::Keys`) takes
        //   everything buffered, `None` at the end, and — given a `wait` — an
        //   EMPTY chunk if the wait runs out first: the key decoder's escape
        //   timeout on a terminal. The bytes left there stay for the next
        //   reader. (`vilan/std/src/process.vl`'s `KeyDecoder` decodes them.)
        //
        // The pump lets go of stdin whenever nobody waits: `pause()` stops the
        // reads and `unref()` stops the handle holding the event loop — without
        // it a PIPE whose writer stays open keeps the process alive after
        // `main` ends (3.4 s against 0.47 s in papers-54's probe). `ref()` +
        // `resume()` again while a waiter is pending: a pending promise is not
        // a handle, the `ref()` is what holds the loop for the read. (A file
        // redirect's stream has no `ref`/`unref`; it ends by itself.)
        //
        // An abort of the ambient cancel signal removes that waiter and
        // rejects it with the signal's reason, as `__sleep` does; what arrives
        // later stays buffered for the next reader — cancellation abandons the
        // WAIT, never a byte. The B?1 history: the helper S1 replaced called
        // `require("fs")` inside the emitted ES module (`.mjs` since B86b,
        // v0.33.0), and its own `catch` turned the `ReferenceError` into ""
        // for every call.
        // M185 (proposal/image.md §2): `std::image` on node is `vilan-image` —
        // the codec core the native backend links — built for wasm32 and
        // carried here as base64 (`vilan-core`'s build script writes this
        // statement from the committed `crates/vilan-image-wasm/vilan_image.wasm`).
        // Emitted only beside `__image_runtime`, so a program that never
        // reaches the codec carries none of it.
        "__image_wasm" => IMAGE_WASM,
        // The module, instantiated on FIRST use and kept (`std::image` is
        // `@process`: node, deno and bun all compile a module this size
        // synchronously), and the protocol `vilan-image-wasm`'s crate header
        // describes: bytes are written into a buffer the module allocates and
        // CONSUMES, one scratch picture lives in it between the calls of one
        // helper, and every result is COPIED out into a `Uint8Array` of the
        // program's own — so wasm memory holds nothing a vilan value points at,
        // and nothing leaks. A JS `Image` is `{ width, height, pixels }`.
        //
        // A trap inside the module (an allocation past wasm32's 4 GiB, a
        // codec bug) can leave its scratch state mid-update, so the instance
        // is dropped and the next call instantiates a fresh one; the trap
        // itself travels on as the throw it is, as a native panic would.
        // Refusals the surface types as `Result` arrive as status 1 with the
        // sentence in the module's output, and leave as `[ 1, sentence ]`.
        "__image_runtime" => {
            "let __image_exports;\n\
             function __image_runtime(body) {\n\
             \tif (__image_exports === undefined) {\n\
             \t\tconst bytes = typeof Buffer === \"function\" ? Buffer.from(__image_wasm, \"base64\") : Uint8Array.from(atob(__image_wasm), (c) => c.charCodeAt(0));\n\
             \t\t__image_exports = new WebAssembly.Instance(new WebAssembly.Module(bytes), {}).exports;\n\
             \t}\n\
             \tconst exports = __image_exports;\n\
             \ttry {\n\
             \t\treturn body(exports);\n\
             \t} catch (error) {\n\
             \t\t__image_exports = undefined;\n\
             \t\tthrow error;\n\
             \t}\n\
             }\n\
             function __image_put(exports, bytes) {\n\
             \tconst pointer = exports.image_alloc(bytes.length);\n\
             \tnew Uint8Array(exports.memory.buffer, pointer, bytes.length).set(bytes);\n\
             \treturn pointer;\n\
             }\n\
             function __image_load(exports, image) {\n\
             \texports.image_load(image.width, image.height, __image_put(exports, image.pixels), image.pixels.length);\n\
             }\n\
             function __image_take(exports) {\n\
             \tconst pixels = new Uint8Array(exports.memory.buffer, exports.image_pixels(), exports.image_pixels_len()).slice();\n\
             \treturn { width: exports.image_width(), height: exports.image_height(), pixels };\n\
             }\n\
             function __image_output(exports) {\n\
             \treturn new Uint8Array(exports.memory.buffer, exports.image_output(), exports.image_output_len()).slice();\n\
             }\n\
             function __image_refusal(exports) {\n\
             \treturn [ 1, new TextDecoder().decode(__image_output(exports)) ];\n\
             }"
        }
        "__image_decode" => {
            "function __image_decode(bytes, limit) {\n\
             \treturn __image_runtime((exports) => exports.image_decode(__image_put(exports, bytes), bytes.length, limit) === 0 ? [ 0, __image_take(exports) ] : __image_refusal(exports));\n\
             }"
        }
        "__image_sniff" => {
            "function __image_sniff(bytes) {\n\
             \treturn __image_runtime((exports) => exports.image_sniff(__image_put(exports, bytes), bytes.length));\n\
             }"
        }
        "__image_from_rgba" => {
            "function __image_from_rgba(width, height, pixels) {\n\
             \treturn __image_runtime((exports) => exports.image_load(width, height, __image_put(exports, pixels), pixels.length) === 0 ? [ 0, __image_take(exports) ] : __image_refusal(exports));\n\
             }"
        }
        // The three reads touch no codec: the JS `Image` holds its own size
        // and its own copy of the pixels, and `rgba` hands out a copy of that.
        "__image_width" => "function __image_width(image) {\n\treturn image.width;\n}",
        "__image_height" => "function __image_height(image) {\n\treturn image.height;\n}",
        "__image_rgba" => "function __image_rgba(image) {\n\treturn image.pixels.slice();\n}",
        "__image_resize" => {
            "function __image_resize(image, width, height, fit) {\n\
             \treturn __image_runtime((exports) => {\n\
             \t\t__image_load(exports, image);\n\
             \t\treturn exports.image_resize(width, height, fit) === 0 ? [ 0, __image_take(exports) ] : __image_refusal(exports);\n\
             \t});\n\
             }"
        }
        "__image_crop" => {
            "function __image_crop(image, x, y, width, height) {\n\
             \treturn __image_runtime((exports) => {\n\
             \t\t__image_load(exports, image);\n\
             \t\texports.image_crop(x, y, width, height);\n\
             \t\treturn __image_take(exports);\n\
             \t});\n\
             }"
        }
        "__image_encode" => {
            "function __image_encode(image, format, quality) {\n\
             \treturn __image_runtime((exports) => {\n\
             \t\t__image_load(exports, image);\n\
             \t\treturn exports.image_encode(format, quality) === 0 ? [ 0, __image_output(exports) ] : __image_refusal(exports);\n\
             \t});\n\
             }"
        }
        "__stdin_pump" => {
            "const __vilan_stdin = { buffer: Buffer.alloc(0), ended: false, carriage: false, started: false, waiters: [] };\n\
             function __stdin_start() {\n\
             \tconst state = __vilan_stdin;\n\
             \tif (state.started) return;\n\
             \tstate.started = true;\n\
             \tprocess.stdin.on(\"data\", (chunk) => {\n\
             \t\tstate.buffer = state.buffer.length === 0 ? chunk : Buffer.concat([ state.buffer, chunk ]);\n\
             \t\t__stdin_pump();\n\
             \t});\n\
             \tconst ended = () => {\n\
             \t\tstate.ended = true;\n\
             \t\t__stdin_pump();\n\
             \t};\n\
             \tprocess.stdin.on(\"end\", ended);\n\
             \tprocess.stdin.on(\"error\", ended);\n\
             }\n\
             function __stdin_pump() {\n\
             \tconst state = __vilan_stdin;\n\
             \twhile (state.waiters.length > 0) {\n\
             \t\tif (state.carriage && state.buffer.length > 0) {\n\
             \t\t\tif (state.buffer[0] === 10) state.buffer = state.buffer.subarray(1);\n\
             \t\t\tstate.carriage = false;\n\
             \t\t\tcontinue;\n\
             \t\t}\n\
             \t\tconst waiter = state.waiters[0];\n\
             \t\tif (waiter.bytes) {\n\
             \t\t\tif (state.buffer.length > 0) {\n\
             \t\t\t\tconst chunk = new Uint8Array(state.buffer);\n\
             \t\t\t\tstate.buffer = Buffer.alloc(0);\n\
             \t\t\t\tstate.waiters.shift().resolve([ 0, chunk ]);\n\
             \t\t\t\tcontinue;\n\
             \t\t\t}\n\
             \t\t\tif (state.ended) {\n\
             \t\t\t\tstate.waiters.shift().resolve([ 1 ]);\n\
             \t\t\t\tcontinue;\n\
             \t\t\t}\n\
             \t\t} else {\n\
             \t\t\tconst end = state.buffer.findIndex((byte) => byte === 10 || byte === 13);\n\
             \t\t\tif (end >= 0) {\n\
             \t\t\t\tconst line = state.buffer.toString(\"utf8\", 0, end);\n\
             \t\t\t\tstate.carriage = state.buffer[end] === 13;\n\
             \t\t\t\tstate.buffer = state.buffer.subarray(end + 1);\n\
             \t\t\t\tstate.waiters.shift().resolve([ 0, line ]);\n\
             \t\t\t\tcontinue;\n\
             \t\t\t}\n\
             \t\t\tif (state.ended) {\n\
             \t\t\t\tconst rest = state.buffer;\n\
             \t\t\t\tstate.buffer = Buffer.alloc(0);\n\
             \t\t\t\tstate.waiters.shift().resolve(rest.length > 0 ? [ 0, rest.toString(\"utf8\") ] : [ 1 ]);\n\
             \t\t\t\tcontinue;\n\
             \t\t\t}\n\
             \t\t}\n\
             \t\tprocess.stdin.ref?.();\n\
             \t\tprocess.stdin.resume();\n\
             \t\treturn;\n\
             \t}\n\
             \tif (state.started && !state.ended) {\n\
             \t\tprocess.stdin.pause();\n\
             \t\tprocess.stdin.unref?.();\n\
             \t}\n\
             }\n\
             function __stdin_wait(signal, bytes, wait) {\n\
             \tconst sig = signal && signal[0] === 0 ? signal[1] : undefined;\n\
             \treturn new Promise((resolve, reject) => {\n\
             \t\tif (sig && sig.aborted) {\n\
             \t\t\treject(sig.reason);\n\
             \t\t\treturn;\n\
             \t\t}\n\
             \t\tconst state = __vilan_stdin;\n\
             \t\t__stdin_start();\n\
             \t\tlet timer;\n\
             \t\tconst withdraw = () => {\n\
             \t\t\tconst parked = state.waiters.indexOf(waiter);\n\
             \t\t\tif (parked >= 0) state.waiters.splice(parked, 1);\n\
             \t\t\tif (sig) sig.removeEventListener(\"abort\", abort);\n\
             \t\t\tif (timer !== undefined) clearTimeout(timer);\n\
             \t\t};\n\
             \t\tconst abort = () => {\n\
             \t\t\twithdraw();\n\
             \t\t\treject(sig.reason);\n\
             \t\t\t__stdin_pump();\n\
             \t\t};\n\
             \t\tconst waiter = { bytes, resolve: (value) => {\n\
             \t\t\twithdraw();\n\
             \t\t\tresolve(value);\n\
             \t\t} };\n\
             \t\tstate.waiters.push(waiter);\n\
             \t\tif (sig) sig.addEventListener(\"abort\", abort, { once: true });\n\
             \t\tif (wait >= 0) timer = setTimeout(() => {\n\
             \t\t\twithdraw();\n\
             \t\t\tresolve([ 0, new Uint8Array(0) ]);\n\
             \t\t\t__stdin_pump();\n\
             \t\t}, wait);\n\
             \t\t__stdin_pump();\n\
             \t});\n\
             }"
        }
        "__stdin_line" => {
            "function __stdin_line(signal) {\n\
             \treturn __stdin_wait(signal, false, -1);\n\
             }"
        }
        "__stdin_bytes" => {
            "function __stdin_bytes(signal, wait) {\n\
             \treturn __stdin_wait(signal, true, wait);\n\
             }"
        }
        // `std::process::keys()`'s terminal mode (A173 S2): raw mode and
        // bracketed paste while a `Keys` lives, and nothing at all on a pipe
        // (terminal.md §4.3 — there is no terminal to tell). `-1` refuses a
        // second live `Keys`: two owners of one terminal mode cannot both
        // restore it, and `keys()` panics with that sentence. The paste
        // switch is written only when stdout is a terminal too, so a program
        // whose output is redirected never writes it into the file.
        //
        // The restore runs from `Keys`'s `Drop` (its last use, a `jump
        // break`, a panic, a cancelled task) and, while one lives, from
        // `'exit'` (`process::exit` and an uncaught failure; node's own
        // `ResetStdio` resets the termios then too, but not the paste switch)
        // and SIGTERM/SIGHUP/SIGINT, where the handler restores and re-raises the
        // signal with the handler gone, so the process still dies of it as it
        // would have (exit 128+n). `__term_leave` restores the terminal BEFORE
        // it drops the listeners: dropping one resets that signal's disposition
        // to the default at once, and a second copy of the signal (the kernel's
        // to the whole group plus `vilan run`'s forward of its own, E335) landing
        // between the two would otherwise end the process with the terminal
        // still raw and the paste switch on. Idempotent: `__term_leave` with
        // nothing live is a no-op.
        "__term_enter" => {
            "let __vilan_keys = null;\n\
             function __term_enter() {\n\
             \tif (__vilan_keys !== null) return -1;\n\
             \tif (!process.stdin.isTTY) {\n\
             \t\t__vilan_keys = { terminal: false };\n\
             \t\treturn 0;\n\
             \t}\n\
             \tconst keys = { terminal: true, paste: process.stdout.isTTY === true, exit: () => __term_leave() };\n\
             \tconst raise = (name) => () => {\n\
             \t\t__term_leave();\n\
             \t\tprocess.kill(process.pid, name);\n\
             \t};\n\
             \tkeys.term = raise(\"SIGTERM\");\n\
             \tkeys.hup = raise(\"SIGHUP\");\n\
             \tkeys.int = raise(\"SIGINT\");\n\
             \t__vilan_keys = keys;\n\
             \tprocess.stdin.setRawMode(true);\n\
             \tif (keys.paste) process.stdout.write(\"\\x1b[?2004h\");\n\
             \tprocess.on(\"exit\", keys.exit);\n\
             \tprocess.on(\"SIGTERM\", keys.term);\n\
             \tprocess.on(\"SIGHUP\", keys.hup);\n\
             \tprocess.on(\"SIGINT\", keys.int);\n\
             \treturn 1;\n\
             }"
        }
        "__term_leave" => {
            "function __term_leave() {\n\
             \tconst keys = __vilan_keys;\n\
             \tif (keys === null) return;\n\
             \t__vilan_keys = null;\n\
             \tif (!keys.terminal) return;\n\
             \tprocess.stdin.setRawMode(false);\n\
             \tif (keys.paste) process.stdout.write(\"\\x1b[?2004l\");\n\
             \tprocess.removeListener(\"exit\", keys.exit);\n\
             \tprocess.removeListener(\"SIGTERM\", keys.term);\n\
             \tprocess.removeListener(\"SIGHUP\", keys.hup);\n\
             \tprocess.removeListener(\"SIGINT\", keys.int);\n\
             }"
        }
        // `std::process::prompt`'s write (A173 S1, E?5): stdout with NO
        // newline. node writes stdout synchronously to a file and, on Linux, to
        // a pipe and a TTY, so the text is out before the read that follows
        // parks — and in order with `console.log`, which writes the same stream.
        "__stdout_write" => "function __stdout_write(text) {\n\tprocess.stdout.write(text);\n}",
        "__fs_watch_stop" => "function __fs_watch_stop(watcher) {\n\twatcher.stop();\n}",
        // Cryptographically random bytes.
        "__random_bytes" => {
            "function __random_bytes(length) {\n\treturn crypto.getRandomValues(new Uint8Array(length));\n}"
        }
        // `list[i]` — the checked subscript read: out of bounds panics (`get`
        // is the total, Option-returning form above).
        "__at" => {
            "function __at(list, index, location) {\n\
             \tif (index >= 0 && index < list.length) return list[index];\n\
             \tthrow __panic(\"index out of bounds: the length is \" + list.length + \" but the index is \" + index, location);\n\
             }"
        }
        // `dbg(..)`'s runtime (debugging.md S1): the layout and the scalar
        // spellings every generated `__show_*` printer builds on, written to
        // agree byte for byte with `vilan_rt::show`. A document is a string or
        // a group `{ o, c, p, e, f }`: open text, close text, whether the
        // entries are padded by a space (`Point { x = 1 }` against `[1, 2]`),
        // `[label, document]` entries, and whether a broken group FILLS its
        // lines (a list or set of scalars, E277). It lays out on one line when
        // that fits 80 columns from where it starts, else one entry per line
        // (or as many as fit, filled), two spaces deeper, each with a trailing
        // comma (Q1). Widths count characters.
        "__dbg" => {
            "function __dbg(write, location, entries) {\n\
             \tif (entries.length === 0) {\n\
             \t\twrite(\"[\" + location + \"]\");\n\
             \t\treturn;\n\
             \t}\n\
             \tfor (const entry of entries) {\n\
             \t\tconst head = \"[\" + location + \"] \" + entry[0] + \" = \";\n\
             \t\twrite(head + __dbg_layout(entry[1], __dbg_width(head), 0));\n\
             \t}\n\
             }\n\
             function __dbg_value(write, location, text, show, value) {\n\
             \t__dbg(write, location, [ [ text, show(value) ] ]);\n\
             \treturn value;\n\
             }\n\
             function __dbg_values(write, location, texts, shows, values, spread) {\n\
             \t__dbg(write, location, values.map((value, index) => [ texts[index], shows[index](value) ]));\n\
             \treturn spread ? values.flatMap((value, index) => spread[index] ? value : [ value ]) : values;\n\
             }\n\
             function __dbg_group(open, close, padded, entries, fill) {\n\
             \treturn { o: open, c: close, p: padded, e: entries, f: fill === true };\n\
             }\n\
             function __dbg_list(items, show, fill) {\n\
             \tconst entries = [];\n\
             \tconst shown = Math.min(items.length, 100);\n\
             \tfor (let index = 0; index < shown; index++) entries.push([ \"\", show(items[index]) ]);\n\
             \tif (items.length > shown) entries.push([ \"\", \"\u{2026} \" + (items.length - shown) + \" more\" ]);\n\
             \treturn __dbg_group(\"[\", \"]\", false, entries, fill);\n\
             }\n\
             const __dbg_seen = [];\n\
             function __dbg_shared(cell, show) {\n\
             \tif (__dbg_seen.includes(cell)) return \"<cycle>\";\n\
             \t__dbg_seen.push(cell);\n\
             \ttry {\n\
             \t\treturn __dbg_group(\"Shared(\", \")\", false, [ [ \"\", show(cell.v) ] ]);\n\
             \t} finally {\n\
             \t\t__dbg_seen.pop();\n\
             \t}\n\
             }\n\
             function __dbg_members(open, items, show, fill) {\n\
             \tconst entries = [];\n\
             \tfor (const item of items) {\n\
             \t\tif (entries.length === 100) {\n\
             \t\t\tentries.push([ \"\", \"\u{2026} \" + (items.length - 100) + \" more\" ]);\n\
             \t\t\tbreak;\n\
             \t\t}\n\
             \t\tentries.push(show(item));\n\
             \t}\n\
             \treturn __dbg_group(open, \"}\", true, entries, fill);\n\
             }\n\
             function __dbg_map(open, table, showKey, showValue) {\n\
             \tconst items = [];\n\
             \tfor (const entry of table[0].values()) if (entry[1][0] === 0) items.push([ entry[0], entry[1][1] ]);\n\
             \treturn __dbg_members(open, items, (entry) => [ __dbg_flat(showKey(entry[0])) + \" => \", showValue(entry[1]) ]);\n\
             }\n\
             function __dbg_set(open, table, show, fill) {\n\
             \tconst items = [];\n\
             \tfor (const entry of table[0].values()) if (entry[1][0] === 0) items.push(entry[0]);\n\
             \treturn __dbg_members(open, items, (item) => [ \"\", show(item) ], fill);\n\
             }\n\
             function __dbg_str(text) {\n\
             \tlet out = \"\\\"\";\n\
             \tfor (const character of text) {\n\
             \t\tif (character === \"\\\\\") out += \"\\\\\\\\\";\n\
             \t\telse if (character === \"\\\"\") out += \"\\\\\\\"\";\n\
             \t\telse if (character === \"\\n\") out += \"\\\\n\";\n\
             \t\telse if (character === \"\\t\") out += \"\\\\t\";\n\
             \t\telse if (character === \"\\r\") out += \"\\\\r\";\n\
             \t\telse if (character === \"\\0\") out += \"\\\\0\";\n\
             \t\telse if (character < \" \" || character === \"\\x7f\") out += \"\\\\u{\" + character.charCodeAt(0).toString(16) + \"}\";\n\
             \t\telse out += character;\n\
             \t}\n\
             \treturn out + \"\\\"\";\n\
             }\n\
             function __dbg_float(value) {\n\
             \tif (Object.is(value, -0)) return \"-0.0\";\n\
             \tconst text = String(value);\n\
             \treturn Number.isInteger(value) && !text.includes(\"e\") ? text + \".0\" : text;\n\
             }\n\
             function __dbg_width(text) {\n\
             \tlet width = 0;\n\
             \tfor (const _ of text) width++;\n\
             \treturn width;\n\
             }\n\
             function __dbg_flat(document) {\n\
             \tif (typeof document === \"string\") return document;\n\
             \tif (document.e.length === 0) return document.o + document.c;\n\
             \tconst inner = document.e.map((entry) => entry[0] + __dbg_flat(entry[1])).join(\", \");\n\
             \treturn document.p ? document.o + \" \" + inner + \" \" + document.c : document.o + inner + document.c;\n\
             }\n\
             function __dbg_layout(document, column, indent) {\n\
             \tconst flat = __dbg_flat(document);\n\
             \tif (typeof document === \"string\" || document.e.length === 0 || column + __dbg_width(flat) <= 80) return flat;\n\
             \tconst pad = \" \".repeat(indent + 2);\n\
             \tlet out = document.o + \"\\n\";\n\
             \tif (document.f) {\n\
             \t\tlet line = \"\";\n\
             \t\tfor (const entry of document.e) {\n\
             \t\t\tconst text = entry[0] + __dbg_flat(entry[1]) + \",\";\n\
             \t\t\tif (line === \"\") line = pad + text;\n\
             \t\t\telse if (__dbg_width(line) + 1 + __dbg_width(text) > 80) {\n\
             \t\t\t\tout += line + \"\\n\";\n\
             \t\t\t\tline = pad + text;\n\
             \t\t\t} else line += \" \" + text;\n\
             \t\t}\n\
             \t\treturn out + line + \"\\n\" + \" \".repeat(indent) + document.c;\n\
             \t}\n\
             \tfor (const entry of document.e) out += pad + entry[0] + __dbg_layout(entry[1], __dbg_width(pad + entry[0]), indent + 2) + \",\\n\";\n\
             \treturn out + \" \".repeat(indent) + document.c;\n\
             }"
        }
        // `dbg_stack()`'s runtime (debugging.md S2): the header line, then one
        // `  name: Type = value` line per binding, the value laid out from
        // where it starts with its broken entries two spaces under the
        // binding, and the binding's note after it — `vilan_rt::show::
        // dbg_stack`'s twin. Each entry is `[head, document, note]`.
        "__dbg_stack" => {
            "function __dbg_stack(write, location, title, entries) {\n\
             \twrite(\"[\" + location + \"] \" + title);\n\
             \tfor (const entry of entries) {\n\
             \t\tconst head = \"  \" + entry[0] + \" = \";\n\
             \t\twrite(head + __dbg_layout(entry[1], __dbg_width(head), 2) + entry[2]);\n\
             \t}\n\
             }"
        }
        // `panic(message)` (debugging.md S0): an `Error`, so a stack exists, whose
        // NAME carries the location — an uncaught one prints `panicked at
        // src/main.vl:12:5: message`, the line the native runtime writes, and a
        // catcher reading `error.message` (`__guarded`, the db pair) still sees
        // the message alone. `location` marks it as a vilan panic for the
        // nursery's task-origin decoration.
        "__panic" => {
            "function __panic(message, location) {\n\
             \tconst error = new Error(message);\n\
             \terror.name = \"panicked at \" + location;\n\
             \tObject.defineProperty(error, \"location\", { value: location });\n\
             \tif (Error.captureStackTrace) Error.captureStackTrace(error, __panic);\n\
             \treturn error;\n\
             }"
        }
        // `List.remove(i): T` — the checked splice read. `splice` is the native
        // `memmove`, but it reads a NEGATIVE index from the END and clamps one
        // past it, so a bare `list.splice(index, 1)[0]` would silently answer
        // exactly the indices `[]` panics on. The guard is `__at`'s, word for
        // word, so a caller cannot tell which of the two refused.
        "__remove_at" => {
            "function __remove_at(list, index, location) {\n\
             \tif (index >= 0 && index < list.length) return list.splice(index, 1)[0];\n\
             \tthrow __panic(\"index out of bounds: the length is \" + list.length + \" but the index is \" + index, location);\n\
             }"
        }
        // `List.insert(i, v)` — the checked splice write. `index == length`
        // appends (a `push`, which is what the vilan shift loop did); anything
        // outside `0..=length` panics in `__at`'s words.
        "__insert_at" => {
            "function __insert_at(list, index, value, location) {\n\
             \tif (index >= 0 && index < list.length) return void list.splice(index, 0, value);\n\
             \tif (index === list.length) return void list.push(value);\n\
             \tthrow __panic(\"index out of bounds: the length is \" + list.length + \" but the index is \" + index, location);\n\
             }"
        }
        // `list[i] = v` — the checked subscript write: writing never creates a
        // slot (growth is `push`), so out of bounds panics.
        "__at_put" => {
            "function __at_put(list, index, value, location) {\n\
             \tif (index >= 0 && index < list.length) return list[index] = value;\n\
             \tthrow __panic(\"index out of bounds: the length is \" + list.length + \" but the index is \" + index, location);\n\
             }"
        }
        // B711: a key's place (`s[k]`, `s[k] = v`, `&mut s[k]` at a scalar
        // field). A key is `std::key`'s layout, `[[parts]]`, each part
        // `[owner, index, name]`; the walk reads each part's `index`. A key
        // always names a real field, so none of the three can fail.
        "__key_at" => {
            "function __key_at(value, key) {\n\
             \tconst parts = key[0][0];\n\
             \tfor (let at = 0; at < parts.length; at++) value = value[parts[at][1]];\n\
             \treturn value;\n\
             }"
        }
        "__key_put" => {
            "function __key_put(value, key, field) {\n\
             \tconst parts = key[0][0];\n\
             \tconst last = parts.length - 1;\n\
             \tfor (let at = 0; at < last; at++) value = value[parts[at][1]];\n\
             \treturn value[parts[last][1]] = field;\n\
             }"
        }
        // B711 S3a: a `MaybeKey`'s place — `[container, slot]`, or `null`
        // where a step misses. A part is `[owner, index, name, kind]`, `kind`
        // `[0]` for a field, `[1, position, width]` for a variant's payload
        // slot, whose enum array is `[tag, ..payload]` (the step tests the
        // tag, then descends past it), `[2]` for a list's or an array's
        // position `index` (S3b: there while the array is longer) and `[3,
        // hash]` for a map's entry (S3b: `HashMap { table }`, the table the
        // pair `[ map, pending ]` holding `[ key, slot ]` under the hash, the
        // slot an `Option`, there while `Some`).
        "__mkey_reach" => {
            "function __mkey_reach(value, key) {\n\
             \tconst parts = key[0][0];\n\
             \tconst last = parts.length - 1;\n\
             \tfor (let at = 0; ; at++) {\n\
             \t\tconst part = parts[at];\n\
             \t\tconst kind = part[3][0];\n\
             \t\tlet slot = part[1];\n\
             \t\tif (kind === 1) {\n\
             \t\t\tif (value[0] !== slot) return null;\n\
             \t\t\tslot = 1 + part[3][1];\n\
             \t\t} else if (kind === 2) {\n\
             \t\t\tif (slot >= value.length) return null;\n\
             \t\t} else if (kind === 3) {\n\
             \t\t\tconst entry = value[0][0].get(part[3][1]);\n\
             \t\t\tif (entry === undefined || entry[1][0] !== 0) return null;\n\
             \t\t\tvalue = entry[1];\n\
             \t\t\tslot = 1;\n\
             \t\t}\n\
             \t\tif (at === last) return [ value, slot ];\n\
             \t\tvalue = value[slot];\n\
             \t}\n\
             }"
        }
        // `get`: the place copied out as an `Option` (`[0, v]` / `[1]`); an
        // aggregate is cloned, so the copy shares nothing with the subject.
        "__mkey_get" => {
            "function __mkey_get(value, key, copy) {\n\
             \tconst place = __mkey_reach(value, key);\n\
             \tif (place === null) return [ 1 ];\n\
             \tconst field = place[0][place[1]];\n\
             \treturn [ 0, copy ? __clone(field) : field ];\n\
             }"
        }
        // `view` / `change`: the place lent to `body` — the `(base, key)`
        // pair at a scalar, the aggregate itself otherwise.
        "__mkey_lend" => {
            "function __mkey_lend(value, key, body, scalar) {\n\
             \tconst place = __mkey_reach(value, key);\n\
             \tif (place === null) return false;\n\
             \tbody(scalar ? place : place[0][place[1]]);\n\
             \treturn true;\n\
             }"
        }
        "__mkey_put" => {
            "function __mkey_put(value, key, field) {\n\
             \tconst place = __mkey_reach(value, key);\n\
             \tif (place === null) return false;\n\
             \tplace[0][place[1]] = field;\n\
             \treturn true;\n\
             }"
        }
        // B711 S2b: a `[field_syntax]` door's key, resolved once at the
        // door's entry: its field's position for a one-step key, `-1` for a
        // path; the two `_at` forms take that step and walk only a path.
        "__key_step" => {
            "function __key_step(key) {\n\
             \tconst parts = key[0][0];\n\
             \treturn parts.length === 1 ? parts[0][1] : -1;\n\
             }"
        }
        "__key_at_step" => {
            "function __key_at_step(value, key, step) {\n\
             \treturn step >= 0 ? value[step] : __key_at(value, key);\n\
             }"
        }
        "__key_view_at" => {
            "function __key_view_at(value, key, step) {\n\
             \treturn step >= 0 ? [ value, step ] : __key_view(value, key);\n\
             }"
        }
        "__key_view" => {
            "function __key_view(value, key) {\n\
             \tconst parts = key[0][0];\n\
             \tconst last = parts.length - 1;\n\
             \tfor (let at = 0; at < last; at++) value = value[parts[at][1]];\n\
             \treturn [ value, parts[last][1] ];\n\
             }"
        }
        // `&mut list[i]` — the checked view mint: the scalar `(base, key)` pair
        // exists only for an in-bounds element.
        "__at_view" => {
            "function __at_view(list, index, location) {\n\
             \tif (index >= 0 && index < list.length) return [ list, index ];\n\
             \tthrow __panic(\"index out of bounds: the length is \" + list.length + \" but the index is \" + index, location);\n\
             }"
        }
        // B577: an enum value whose `variant` carries a scalar view's
        // `(base, key)` pair, with the pair read out — the option a call
        // handing back `Option<&str>` is where it is consumed as a value.
        "__payload_view_read" => {
            "function __payload_view_read(value, variant) {\n\
             \tif (value[0] === variant) return [ variant, value[1][0][value[1][1]] ];\n\
             \treturn value;\n\
             }"
        }
        // `str.substring(start, end)` — the checked slice. The native JS method
        // clamps a negative to 0 and SWAPS an inverted pair, so `s.substring(k,
        // -1)` quietly returns `s[0..k]`, the complement of the request; and it
        // clamps `end` past the length rather than saying so. One rule replaces
        // all three guesses: `0 <= start <= end <= len`, refused otherwise.
        //
        // B695 (strings.md, "A cut inside a surrogate pair"): a bound that falls
        // between the two halves of a pair moves back to the pair's start, so
        // no cut answers half a character — natively the half is
        // unrepresentable, and flooring keeps `s.substring(0, k) +
        // s.substring(k, s.len())` equal to `s` at every `k`.
        "__substring" => {
            "function __substring(text, start, end) {\n\
             \tif (0 <= start && start <= end && end <= text.length) return text.substring(__code_point_floor(text, start), __code_point_floor(text, end));\n\
             \tthrow \"substring out of range: the length is \" + text.length + \" but the range is \" + start + \"..\" + end + \" — substring requires 0 <= start <= end <= len and never clamps or swaps; to drop a known affix use strip_prefix/strip_suffix, and for the rest of the string pass s.len() as the end\";\n\
             }\n\
             function __code_point_floor(text, at) {\n\
             \treturn at > 0 && (text.charCodeAt(at) & 0xFC00) === 0xDC00 && (text.charCodeAt(at - 1) & 0xFC00) === 0xD800 ? at - 1 : at;\n\
             }"
        }
        // B695: `split` and `replace` over an EMPTY pattern cut between every
        // code UNIT on the host — `"😀".split("")` is two lone halves — where
        // natively they cut between characters. Over code points on both: the
        // helper is emitted only where the pattern is not a non-empty literal.
        "__str_split" => {
            "function __str_split(text, separator) {\n\
             \treturn separator === \"\" ? Array.from(text) : text.split(separator);\n\
             }"
        }
        "__str_replace" => {
            "function __str_replace(text, from, to) {\n\
             \tif (from !== \"\") return text.replaceAll(from, to);\n\
             \treturn text === \"\" ? to : to + Array.from(text).join(to) + to;\n\
             }"
        }
        // `List.pop(): Option<T>` — removes and returns the last element (no clone:
        // the element leaves the list), or `None` when empty.
        "__list_pop" => {
            "function __list_pop(list) {\n\treturn list.length === 0 ? [ 1 ] : [ 0, list.pop() ];\n}"
        }
        // `List.sort_by(cmp): List<T>` — a new list, so the sort runs on a copy
        // and the receiver survives (`sort_by` takes `self` by value, like
        // `map`/`filter`). `Ordering` lowers to -1/0/1, which IS the comparator
        // contract, so the vilan closure is passed straight through. Stability
        // comes from the host: ECMA-262 has required a stable `sort` since ES2019.
        "__list_sort_by" => {
            "function __list_sort_by(list, compare) {\n\treturn list.slice().sort(compare);\n}"
        }
        // `List.to_array<const N>(self): Option<[T; N]>` (A172) — `Some` of a
        // copy when the length is `N`, `None` otherwise: the array and the list
        // grow apart. A DEEP copy, because `self` is a loan (bare, not `own`,
        // so the caller hands the list itself) and the answer is a fresh value
        // nothing else copies: a shallow `slice()` shared every aggregate
        // element with the list, which `unwrap`'s payload copy hid until B691
        // let the caller's copy stand in for it.
        "__list_to_array" => {
            "function __list_to_array(list, length) {\n\treturn list.length === length ? [ 0, list.map(__clone) ] : [ 1 ];\n}"
        }
        // `Option.take(&mut self): Option<T>` — snapshot the slot (a structural
        // copy, not a deep clone: the payload MOVES out), then rewrite it to `None`
        // in place so the caller's binding sees the change. `[0, v]` -> the slot
        // becomes `[1]`, `[0, v]` is returned; `[1]` -> stays `[1]`.
        "__option_take" => {
            "function __option_take(slot) {\n\
             \tconst old = slot.slice();\n\
             \tslot.length = 1;\n\
             \tslot[0] = 1;\n\
             \treturn old;\n\
             }"
        }
        // `Option.replace(&mut self, value): Option<T>` — snapshot the slot, then
        // rewrite it to `Some(value)` in place; the old contents are returned.
        "__option_replace" => {
            "function __option_replace(slot, value) {\n\
             \tconst old = slot.slice();\n\
             \tslot[0] = 0;\n\
             \tslot[1] = value;\n\
             \tslot.length = 2;\n\
             \treturn old;\n\
             }"
        }
        // `Map.get(key): Option<V>` — returns the `Option` array form, cloning the
        // value so the result can't alias the map (value semantics).
        "__map_get" => {
            "function __map_get(map, key) {\n\treturn map.has(key) ? [ 0, __clone(map.get(key)) ] : [ 1 ];\n}"
        }
        // `NativeMap<K, V>` (M191, hash-map-lend.md §10): the table is the pair
        // `[ map, pending ]` — a JS `Map` from the hash to the entry `[ key,
        // slot ]`, the slot the `Option` array itself, so a view of it IS the
        // stored object (`__replace`, `take`, `replace` write it in place); and
        // the hash of the slot last lent by `slot`, which every write settles
        // first (a slot still `None` loses its key). A pair rather than an
        // expando on the `Map` so `__clone` (and the const-eval interpreter,
        // and a const value) carry the mark as they carry any array slot. A
        // `None` slot is a tombstone: every read below skips it.
        "__nmap_settle" => {
            "function __nmap_settle(table) {\n\
             \tconst hash = table[1];\n\
             \tif (hash === undefined) return;\n\
             \ttable[1] = undefined;\n\
             \tconst entry = table[0].get(hash);\n\
             \tif (entry !== undefined && entry[1][0] === 1) table[0].delete(hash);\n\
             }"
        }
        // An overwrite keeps the entry and replaces its slot with a FRESH one
        // (a copy taken out of the old slot stays what it was), unless the slot
        // already holds this very value — a set's `void`, a scalar written
        // again — where there is nothing to replace.
        "__nmap_insert" => {
            "function __nmap_insert(table, hash, key, value) {\n\
             \t__nmap_settle(table);\n\
             \tconst entry = table[0].get(hash);\n\
             \tif (entry === undefined) table[0].set(hash, [ key, [ 0, value ] ]);\n\
             \telse {\n\
             \t\tentry[0] = key;\n\
             \t\tif (entry[1][0] !== 0 || entry[1][1] !== value) entry[1] = [ 0, value ];\n\
             \t}\n\
             }"
        }
        "__nmap_get" => {
            "function __nmap_get(table, hash) {\n\
             \tconst entry = table[0].get(hash);\n\
             \treturn entry !== undefined && entry[1][0] === 0 ? [ 0, __clone(entry[1][1]) ] : [ 1 ];\n\
             }"
        }
        "__nmap_key" => {
            "function __nmap_key(table, hash) {\n\
             \tconst entry = table[0].get(hash);\n\
             \treturn entry !== undefined && entry[1][0] === 0 ? [ 0, __clone(entry[0]) ] : [ 1 ];\n\
             }"
        }
        // The slot IN PLACE, no `__clone`: the `&` discipline is what makes the
        // alias safe, as `descend`'s closures already rely on.
        "__nmap_lend" => {
            "function __nmap_lend(table, hash, read) {\n\
             \tconst entry = table[0].get(hash);\n\
             \treturn read(entry !== undefined ? entry[1] : [ 1 ]);\n\
             }"
        }
        "__nmap_slot" => {
            "function __nmap_slot(table, hash, key) {\n\
             \t__nmap_settle(table);\n\
             \tlet entry = table[0].get(hash);\n\
             \tif (entry === undefined) {\n\
             \t\tentry = [ key, [ 1 ] ];\n\
             \t\ttable[0].set(hash, entry);\n\
             \t}\n\
             \ttable[1] = hash;\n\
             \treturn entry[1];\n\
             }"
        }
        // Only the pending slot can be a tombstone (every write settles the last
        // one), so any other hash is a plain `has`.
        "__nmap_has" => {
            "function __nmap_has(table, hash) {\n\
             \tif (hash !== table[1]) return table[0].has(hash);\n\
             \tconst entry = table[0].get(hash);\n\
             \treturn entry !== undefined && entry[1][0] === 0;\n\
             }"
        }
        "__nmap_remove" => {
            "function __nmap_remove(table, hash) {\n\
             \t__nmap_settle(table);\n\
             \ttable[0].delete(hash);\n\
             }"
        }
        "__nmap_len" => {
            "function __nmap_len(table) {\n\
             \tconst hash = table[1];\n\
             \tif (hash !== undefined) {\n\
             \t\tconst entry = table[0].get(hash);\n\
             \t\tif (entry !== undefined && entry[1][0] === 1) return table[0].size - 1;\n\
             \t}\n\
             \treturn table[0].size;\n\
             }"
        }
        "__nmap_hashes" => {
            "function __nmap_hashes(table) {\n\
             \tconst out = [];\n\
             \tfor (const [ hash, entry ] of table[0]) if (entry[1][0] === 0) out.push(hash);\n\
             \treturn out;\n\
             }"
        }
        "__nmap_keys" => {
            "function __nmap_keys(table) {\n\
             \tconst out = [];\n\
             \tfor (const entry of table[0].values()) if (entry[1][0] === 0) out.push(entry[0]);\n\
             \treturn out.map(__clone);\n\
             }"
        }
        "__nmap_values" => {
            "function __nmap_values(table) {\n\
             \tconst out = [];\n\
             \tfor (const entry of table[0].values()) if (entry[1][0] === 0) out.push(entry[1][1]);\n\
             \treturn out.map(__clone);\n\
             }"
        }
        // `Map.keys()`/`Map.values(): List<_>` — a fresh array snapshot (cloned, so
        // it can't alias the map's stored entries) in insertion order.
        "__map_keys" => "function __map_keys(map) {\n\treturn [ ...map.keys() ].map(__clone);\n}",
        "__map_values" => {
            "function __map_values(map) {\n\treturn [ ...map.values() ].map(__clone);\n}"
        }
        // `for x in set`: `HashSet` is a struct `[table]` over a `NativeMap`, so the
        // elements are the table's stored KEYS, the originals, in insertion order
        // (I1, M191), tombstones skipped.
        "__set_iter" => {
            "function __set_iter(set) {\n\
             \tconst out = [];\n\
             \tfor (const entry of set[0][0].values()) if (entry[1][0] === 0) out.push(entry[0]);\n\
             \treturn out;\n\
             }"
        }
        // proposal/lazy.md §5 — the memo cell, and the ONE forcing helper both
        // lazy positions share (a `lazy` parameter and a `lazy let` module
        // binding). `{ state, value, thunk }` is the paper's shape; `name` is
        // the fourth slot, carried because the cycle and poison messages have
        // to say WHICH binding, and the forcing site has no other way to know.
        //
        // States: 0 pending, 1 running, 2 done, 3 poisoned. `running` IS the
        // cycle trap — an initializer that (transitively) touches its own
        // binding re-enters here and finds its own flag set, which is a clear
        // panic rather than a silent hang. A panicking thunk POISONS (§6a, the
        // user's call): the failure propagates at the touching site, and every
        // later touch re-panics naming the poison, because retrying would turn
        // "at most once" into "at least once per attempt".
        //
        // `thunk = null` after a successful force so the closure — and
        // everything it captured — is collectable once the value exists.
        "__lazy" => {
            "function __lazy(name, thunk) {\n\
             \treturn { name: name, state: 0, value: undefined, thunk: thunk };\n\
             }"
        }
        "__force" => {
            "function __force(cell) {\n\
             \tif (cell.state === 2) return cell.value;\n\
             \tif (cell.state === 1) throw \"lazy initialization cycle: `\" + cell.name + \"`\";\n\
             \tif (cell.state === 3) throw \"lazy `\" + cell.name + \"` is poisoned: its initializer panicked: \" + (cell.value && cell.value.location !== undefined ? cell.value.message : cell.value);\n\
             \tcell.state = 1;\n\
             \ttry {\n\
             \t\tcell.value = cell.thunk();\n\
             \t} catch (failure) {\n\
             \t\tcell.state = 3;\n\
             \t\tcell.value = failure;\n\
             \t\tthrow failure;\n\
             \t}\n\
             \tcell.state = 2;\n\
             \tcell.thunk = null;\n\
             \treturn cell.value;\n\
             }"
        }
        // The trap arm of an exhaustive `match` over a BACKED enum
        // (backed-enums.md §9): the enum lowers to a bare host primitive, so its
        // runtime domain is the host's, not the variant set the analyzer proved
        // total over. Reaching this means the subject holds a value outside the
        // set — a panic naming the enum and the raw value, rather than the
        // confident wrong variant a bare `else` used to answer. `JSON.stringify`
        // so a string backing is quoted and a number is not.
        "__enum_trap" => {
            "function __enum_trap(name, value) {\n\tthrow name + \": \" + JSON.stringify(value) + \" is not one of its values\";\n}"
        }
        // The externally-tagged enum discriminator: a bare `"Variant"` is its own
        // tag, a `{"Variant":..}` object's tag is its single key.
        //
        // A116: everything ELSE answers `""` — a tag no variant can be spelled
        // with, so the derived decoder's `_` arm reports "unknown variant"
        // instead of the helper throwing. `Object.keys(null)` is a `TypeError`,
        // which took `FromJson`'s never-crash contract (json.vl §"Decoding is
        // fallible and NEVER crashes") down over a document the caller did not
        // choose — a frame off a socket could abort the process. `null`, a
        // number, a boolean and an array are all "not a tagged enum", and so is
        // `{}`, whose first key is `undefined`: none of them names a variant,
        // and the decode error is the honest answer for all five. An object
        // with SEVERAL keys still tags by its first, exactly as before — a
        // document carrying extra keys beside the tag is not this item's
        // question.
        "__json_tag" => {
            "function __json_tag(value) {\n\
             \tif (typeof value === \"string\") return value;\n\
             \tif (value === null || typeof value !== \"object\" || Array.isArray(value)) return \"\";\n\
             \treturn Object.keys(value)[0] ?? \"\";\n\
             }"
        }
        // The normalized JSON type of a parsed value: `typeof` buckets arrays and
        // `null` as `"object"`, so name them explicitly. Basis for the decode
        // type checks (`JsonValue.kind()` in json.vl).
        "__json_kind" => {
            "function __json_kind(value) {\n\tif (value === null) return \"null\";\n\tif (Array.isArray(value)) return \"array\";\n\treturn typeof value;\n}"
        }
        // The canonical key of a value: a primitive keys as itself (JS keys those
        // by value), an aggregate (an object/array) canonicalizes to its JSON
        // string. Basis of `Hashable` / value-keyed `Map`/`Set`.
        "__hash" => {
            "function __hash(value) {\n\treturn (typeof value === \"object\" && value !== null) ? JSON.stringify(value) : value;\n}"
        }
        // Value-semantics deep clone. Structs/lists/enums/tuples are arrays and a
        // `Set`/`Map` is a JS `Set`/`Map`, so recurse into them; everything else —
        // primitives and closures — is returned by reference (a closure is
        // immutable, so sharing it is a copy). Unlike `structuredClone`, this
        // doesn't throw on functions.
        // `[value; n]` — value evaluated once (the argument), then n slots. A
        // primitive fills directly (copies are trivial); an aggregate is cloned
        // per slot so the slots are independent (value semantics).
        "__repeat" => {
            "function __repeat(value, n) {\n\
             \treturn typeof value === \"object\" && value !== null\n\
             \t\t? Array.from({ length: n }, () => __clone(value))\n\
             \t\t: new Array(n).fill(value);\n\
             }"
        }
        // The `Task<T>` handle an `async` spawn yields (async-polymorphism.md
        // Part B). Eager: the body closure runs to its first suspension inside
        // the constructor. The rejection handler attached AT CONSTRUCTION
        // absorbs the failure (it can never surface as a host unhandled
        // rejection); if nothing observes the task — `await` and every other
        // consumer go through `then`, the thenable protocol — the failure is
        // reported one macrotask later with the spawn origin, and the program
        // continues. A class instance passes through `__clone` untouched, so
        // copying a task refers to the same task (handle semantics).
        // `globalThis.setTimeout`: a module importing `setTimeout` (e.g. from
        // "node:timers/promises") shadows the global in the whole module
        // scope, helper included. A spawn inside a nursery's dynamic extent
        // registers via the third argument; an OWNED task that fails with a
        // real (non-cancellation) error notifies its nursery AT SETTLE TIME
        // (`__fail`: latch the earliest, abort the signal, wake the drain),
        // and never default-reports — the nursery observes it.
        "__task" => {
            "class __Task {\n\
             \tconstructor(run, origin, nursery) {\n\
             \t\tthis.origin = origin;\n\
             \t\tthis.observed = false;\n\
             \t\tthis.nursery = nursery;\n\
             \t\tthis.owned = !!nursery;\n\
             \t\tthis.rejected = false;\n\
             \t\tthis.error = undefined;\n\
             \t\tthis.promise = run();\n\
             \t\tthis.promise.then(null, (error) => {\n\
             \t\t\tthis.rejected = true;\n\
             \t\t\tthis.error = error;\n\
             \t\t\tif (this.owned && !__nursery_is_cancel(error)) this.nursery.__fail(this);\n\
             \t\t\tif (!this.observed && !this.owned) {\n\
             \t\t\t\tglobalThis.setTimeout(() => {\n\
             \t\t\t\t\tif (!this.observed) console.error(\"unhandled task error (spawned in \" + this.origin + \"): \" + String(error));\n\
             \t\t\t\t}, 0);\n\
             \t\t\t}\n\
             \t\t});\n\
             \t\tif (nursery) nursery.children.push(this);\n\
             \t}\n\
             \tthen(onFulfilled, onRejected) {\n\
             \t\tthis.observed = true;\n\
             \t\treturn this.promise.then(onFulfilled, onRejected);\n\
             \t}\n\
             }\n\
             function __task(run, origin, nursery) {\n\
             \treturn new __Task(run, origin, nursery);\n\
             }"
        }
        // The nursery handle: children + an AbortController. `cancel()` (and
        // the join's first-error abort) fires the signal std IO listens on;
        // a child nursery chains to its parent's signal at creation, so an
        // outer cancel reaches every nested extent. The vilan-side methods
        // (`cancel`/`is_cancelled`/`signal_of`) bind via `[extern(method)]`.
        "__nursery_new" => {
            "class __Nursery {\n\
             \tconstructor(parent) {\n\
             \t\tthis.children = [];\n\
             \t\tthis.failedTask = undefined;\n\
             \t\tthis.failWake = undefined;\n\
             \t\tthis.controller = new AbortController();\n\
             \t\tif (parent) {\n\
             \t\t\tconst signal = parent.controller.signal;\n\
             \t\t\tif (signal.aborted) this.controller.abort(signal.reason);\n\
             \t\t\telse signal.addEventListener(\"abort\", () => this.controller.abort(signal.reason), { once: true });\n\
             \t\t}\n\
             \t}\n\
             \tcancel() {\n\
             \t\tthis.controller.abort();\n\
             \t}\n\
             \t__fail(task) {\n\
             \t\tif (this.failedTask === undefined) {\n\
             \t\t\tthis.failedTask = task;\n\
             \t\t\tthis.controller.abort();\n\
             \t\t\tif (this.failWake) this.failWake();\n\
             \t\t}\n\
             \t}\n\
             \tis_cancelled() {\n\
             \t\treturn this.controller.signal.aborted;\n\
             \t}\n\
             \tsignal_of() {\n\
             \t\treturn this.controller.signal;\n\
             \t}\n\
             }\n\
             function __nursery_new(parent) {\n\
             \treturn new __Nursery(parent && parent[0] === 0 ? parent[1] : undefined);\n\
             }"
        }
        // A DETACHED nursery — the one an `OwnedNursery` owns (destruction.md
        // §9). It is never joined, so it must not silently absorb a child's
        // failure the way the join does. `detached` marks the mode, and the
        // per-instance `__fail` override reopens the free-task reporting path:
        // a real (non-cancellation) child failure reports to the console with
        // its spawn origin and does NOT abort the controller, so siblings keep
        // running (ownership is lifetime, not fate-sharing). `__task` only
        // calls `__fail` for non-cancellation errors, so cancellation echoes
        // (an owner's `cancel`/`drop`) never reach here and stay silent. Reuses
        // the base `__Nursery` (co-emitted) untouched — so a plain `nursery`
        // program stays byte-identical.
        // Whether any task ever registered with a nursery (M92): a pipe stage
        // carries a nursery no task registered with into its next run instead
        // of cancelling and replacing it. Reads `__Nursery`'s child list, so
        // only a nursery a `__nursery_new*` made ever reaches it.
        "__nursery_has_spawned" => {
            "function __nursery_has_spawned(n) {\n\
             \treturn n.children.length > 0;\n\
             }"
        }
        "__nursery_new_detached" => {
            "function __nursery_new_detached() {\n\
             \tconst n = __nursery_new(undefined);\n\
             \tn.detached = true;\n\
             \tn.__fail = function (task) {\n\
             \t\tif (!task.observed) {\n\
             \t\t\tglobalThis.setTimeout(() => {\n\
             \t\t\t\tif (!task.observed) console.error(\"unhandled task error (spawned in \" + task.origin + \"): \" + String(task.error));\n\
             \t\t\t}, 0);\n\
             \t\t}\n\
             \t};\n\
             \treturn n;\n\
             }"
        }
        // The nursery join (async-polymorphism.md Part B): run the body, then
        // drain the children — the list may grow while draining (children
        // spawn grandchildren). Failure reaction is AT SETTLE TIME: a failing
        // owned task latched itself via `__fail` (earliest-settled by
        // construction) and aborted the signal, and the drain races every
        // child against the wake so a fast failure behind a slow healthy
        // sibling is seen immediately. Cancellation-classified rejections
        // (`AbortError`) are echoes, never winners. On failure every child
        // is absorbed — observed, so no unobserved-failure reports; results
        // discarded — the body's throw wins (it always happens before the
        // join, and a cancellation interrupting the body propagates as the
        // nursery's outcome), and a string winner (a vilan panic) carries
        // its spawn origin into the message.
        "__nursery_run" => {
            "function __nursery_is_cancel(error) {\n\
             \treturn !!error && error.name === \"AbortError\";\n\
             }\n\
             async function __nursery_run(n, body) {\n\
             \tlet result;\n\
             \tlet bodyError;\n\
             \tlet bodyFailed = false;\n\
             \ttry {\n\
             \t\tresult = await body();\n\
             \t} catch (error) {\n\
             \t\tbodyFailed = true;\n\
             \t\tbodyError = error;\n\
             \t}\n\
             \tif (bodyFailed) n.controller.abort();\n\
             \tconst failed = new Promise((resolve) => {\n\
             \t\tn.failWake = resolve;\n\
             \t\tif (n.failedTask !== undefined) resolve();\n\
             \t});\n\
             \tlet index = 0;\n\
             \twhile (!bodyFailed && n.failedTask === undefined && index < n.children.length) {\n\
             \t\ttry {\n\
             \t\t\tawait Promise.race([n.children[index], failed]);\n\
             \t\t} catch (error) {}\n\
             \t\tif (n.failedTask === undefined) index += 1;\n\
             \t}\n\
             \tif (!bodyFailed && n.failedTask === undefined) return result;\n\
             \tfor (const task of n.children) task.then(null, () => {});\n\
             \tif (bodyFailed) throw bodyError;\n\
             \tconst winner = n.failedTask;\n\
             \tconst failure = winner.error;\n\
             \tif (typeof failure === \"string\") throw failure + \" (in task spawned in \" + winner.origin + \")\";\n\
             \tif (failure && failure.location !== undefined) throw __panic(failure.message + \" (in task spawned in \" + winner.origin + \")\", failure.location);\n\
             \tthrow failure;\n\
             }"
        }
        // The abortable timer behind `std::time::sleep`: resolve after `ms`,
        // or reject with the abort reason (clearing the timer) when the
        // ambient cancel signal — an `Option<CancelSignal>` in the [0, s] /
        // [1] array form — fires first.
        "__sleep" => {
            "function __sleep(ms, signal) {\n\
             \tconst sig = signal && signal[0] === 0 ? signal[1] : undefined;\n\
             \treturn new Promise((resolve, reject) => {\n\
             \t\tif (sig && sig.aborted) {\n\
             \t\t\treject(sig.reason);\n\
             \t\t\treturn;\n\
             \t\t}\n\
             \t\tconst timer = setTimeout(() => resolve(), ms);\n\
             \t\tif (sig) sig.addEventListener(\"abort\", () => {\n\
             \t\t\tclearTimeout(timer);\n\
             \t\t\treject(sig.reason);\n\
             \t\t}, { once: true });\n\
             \t});\n\
             }"
        }
        // The cancelable host timer behind `std::time::Timer` — `setTimeout`
        // and `clearTimeout` as one value. The handle memoizes a VERDICT:
        // `true` once the timer fired, `false` once `cancel()` settled it
        // first, and the first settlement wins forever. Every waiter — the
        // ones already parked and the ones that arrive afterwards — observes
        // that same verdict, so `wait()` past settlement is an immediate
        // answer rather than a second timer.
        //
        // `wait` bridges an ambient cancel signal the way `__sleep` does, with
        // the one difference that is the point of the type: an abort rejects
        // THAT waiter (the structured teardown of the task awaiting) and
        // leaves the verdict unsettled and the host timer running. The timer
        // belongs to whoever holds the value, not to the nursery that happened
        // to await it, so its other holders can still wait or cancel. A
        // settled timer answers from the memo without consulting the signal —
        // there is nothing left to tear down.
        "__timer" => {
            "class __Timer {\n\
             \tconstructor(ms) {\n\
             \t\tthis.settled = false;\n\
             \t\tthis.verdict = false;\n\
             \t\tthis.waiters = [];\n\
             \t\tthis.id = setTimeout(() => this.__settle(true), ms);\n\
             \t}\n\
             \t__settle(verdict) {\n\
             \t\tif (this.settled) return;\n\
             \t\tthis.settled = true;\n\
             \t\tthis.verdict = verdict;\n\
             \t\tconst waiters = this.waiters;\n\
             \t\tthis.waiters = [];\n\
             \t\tfor (const wake of waiters) wake(verdict);\n\
             \t}\n\
             \tcancel() {\n\
             \t\tif (this.settled) return;\n\
             \t\tclearTimeout(this.id);\n\
             \t\tthis.__settle(false);\n\
             \t}\n\
             \twait(signal) {\n\
             \t\tif (this.settled) return Promise.resolve(this.verdict);\n\
             \t\tconst sig = signal && signal[0] === 0 ? signal[1] : undefined;\n\
             \t\treturn new Promise((resolve, reject) => {\n\
             \t\t\tif (sig && sig.aborted) {\n\
             \t\t\t\treject(sig.reason);\n\
             \t\t\t\treturn;\n\
             \t\t\t}\n\
             \t\t\tthis.waiters.push(resolve);\n\
             \t\t\tif (sig) sig.addEventListener(\"abort\", () => {\n\
             \t\t\t\tconst parked = this.waiters.indexOf(resolve);\n\
             \t\t\t\tif (parked >= 0) this.waiters.splice(parked, 1);\n\
             \t\t\t\treject(sig.reason);\n\
             \t\t\t}, { once: true });\n\
             \t\t});\n\
             \t}\n\
             }\n\
             function __timer(ms) {\n\
             \treturn new __Timer(ms);\n\
             }"
        }
        // Reads `__task`'s third argument out of a safe holder's
        // `Option<Nursery>` ([0, n] = Some, [1] = None).
        "__nursery_of" => {
            "function __nursery_of(option) {\n\treturn option[0] === 0 ? option[1] : undefined;\n}"
        }
        // Writing a whole aggregate through a view: REPLACE the pointee's
        // contents, keeping its identity so every alias sees the new value.
        // `Object.assign` alone is a merge — it never removes a slot the source
        // does not reach — so the length is set first (backlog B89). Both sides
        // are arrays for every aggregate the view machinery reaches (structs,
        // tuples, enums and `List` are arrays; a `Map` is a one-slot array); the
        // guard keeps an object-backed pointee on the plain merge.
        "__replace" => {
            "function __replace(target, value) {\n\
             \tif (Array.isArray(target) && Array.isArray(value)) target.length = value.length;\n\
             \treturn Object.assign(target, value);\n\
             }"
        }
        "__clone" => {
            "function __clone(value) {\n\
             \tif (Array.isArray(value)) return value.map(__clone);\n\
             \tif (value instanceof Set) return new Set([ ...value ].map(__clone));\n\
             \tif (value instanceof Map) return new Map([ ...value ].map(([ k, v ]) => [ __clone(k), __clone(v) ]));\n\
             \treturn value;\n\
             }"
        }
        _ => "",
    }
}

/// Builds a binary expression, gluing adjacent string literals at compile time
/// so concatenations like `"" + "Hello, " + "!"` collapse to a single literal.
/// Because `+` is left-associative, folding here folds whole static runs.
fn binary<'src>(op: BinaryOp, lhs: js::Node<'src>, rhs: js::Node<'src>) -> js::Node<'src> {
    match (op, lhs, rhs) {
        (BinaryOp::Add, js::Node::String(left), js::Node::String(right)) => {
            let mut glued = left.into_owned();
            glued.push_str(&right);
            js::Node::String(Cow::Owned(glued))
        }
        (op, lhs, rhs) => js::Node::Binary(op, Box::new(lhs), Box::new(rhs)),
    }
}

/// How a dispatched trait-member call lowers, once resolved to a concrete type's
/// member. The member may be an intrinsic or an `[extern]` external (a host form),
/// not just a normal emitted function — so resolution is split from emission, and
/// `args` is consumed only once the form is known (see `resolve_dispatch`).
///
/// It had two more variants until N109 — `ListNew` and `ListPush`, for the only
/// two compiler-lowered externals the `intrinsics` table did not carry. They
/// were B359's fix rather than its cause: a dispatch resolving to one had no
/// arm at all and minted a mangled name for a function nothing emits. Both are
/// `Intrinsic` rows now, so the class is closed at the table instead of
/// patched at each reader.
enum Dispatch<'src> {
    /// A built-in lowering (`str.len()` → `.length`, etc.).
    Intrinsic(Intrinsic),
    /// An `[extern]`-bound external: the external's id and its host binding.
    Extern(Id, ExternBinding<'src>),
    /// A normal emitted function: its JS name and whether it is async.
    Call(String, bool),
    /// A124 R3: the receiver is a TRAIT OBJECT, so the member is read out of
    /// the pair's own table at runtime. The blanket, as a dispatch rule: a
    /// generic body written over `S: Trait` reaches this arm whenever `S` bound
    /// to a `dyn Trait`, so nothing has to be written as an
    /// `impl dyn Trait with Trait`. The flag is whether the trait DECLARES the
    /// member async: a call through a table is emitted once for every value
    /// the object may hold, so the declaration decides the await
    /// (trait-objects.md §5 (i); the analyzer refuses a coercion whose
    /// implementation is async under a sync declaration).
    Object(String, bool),
}

/// One lowered `match` leg, kept in pieces until the whole match is compiled:
/// the shape it is emitted in depends on whether ANY leg needs a statement slot
/// (see `Expr::Match`), which is only known once every guard has been walked.
struct MatchLeg<'src> {
    /// The variant/shape test, `None` for an irrefutable pattern.
    pattern_condition: Option<js::Node<'src>>,
    /// Statements that must run after the pattern test and before the guard:
    /// the guard's own temporaries and the copies its captures owe. Empty
    /// unless the guard needs them — an empty prelude is what keeps a plain
    /// guard in the else-if chain, byte for byte.
    prelude: Vec<js::Node<'src>>,
    /// The guard test, `None` for an unguarded leg.
    guard_condition: Option<js::Node<'src>>,
    body: Vec<js::Node<'src>>,
}

/// One BACKED-enum test inside a match leg's pattern, and where the value it
/// tests is read from (`backed_enum_name`'s enum, `compile_pattern`'s accessor).
/// The trap arm names both (backed-enums.md §9.4, §11.6).
struct BackedTest<'src> {
    enum_name: &'src str,
    enum_id: Id,
    value: js::Node<'src>,
}

/// B318 S4 — one member lookup the per-importer namespace turned down, kept so
/// the never-silent check can report the author's imports instead of an
/// internal error. See [`Transformer::admission_miss`].
struct AdmissionMiss {
    /// The member the body asked for.
    member: String,
    /// The file the emitting body was DECLARED in — the file whose imports
    /// decided this (`visibility.md` §3.5), which is NOT necessarily the file
    /// that instantiated the body.
    importer: crate::analyzer::SourceId,
    /// E185: the body itself, so the refusal can NAME the importing module.
    /// `importer` is `[derive(..)]`-synthesized code's sentinel source
    /// ([`crate::analyzer::DERIVED_SOURCE`]) whenever the emitting body is a
    /// generated one — which is every `Wire` visitor, and so every miss the
    /// sweep actually saw — and that sentinel is outside `sources`, so the
    /// module name came out as the placeholder `that module`, sixteen times in
    /// one report. The entity resolves through `note_source_of` to the file the
    /// derive was WRITTEN in, which is the file whose import the reader has to
    /// widen.
    importing_body: Option<Id>,
    /// The file declaring the `impl` the lookup would otherwise have taken.
    declared_in: crate::analyzer::SourceId,
}

/// What [`Transformer::enter_instance`] displaces while a body is emitted, and
/// [`Transformer::restore_instance`] puts back. A named record rather than a
/// tuple since B318 S4 made it a fourth field: three positional `saved.2`s were
/// already at the limit of what a reader can hold.
struct SavedInstance<'src> {
    adapted: Vec<Id>,
    instance: Option<crate::analyzer::AdaptedInstance>,
    origin: Option<&'src str>,
    admitting_file: Option<crate::analyzer::SourceId>,
}

struct Transformer<'src> {
    formatter: Formatter,
    ng: NameGenerator,
    print_fn_id: Id,
    panic_fn_id: Option<Id>,
    drop_fn_id: Option<Id>,
    program: &'src Program<'src>,
    required_functions: IndexMap<Id, js::Node<'src>>,
    // Functions whose body is currently being walked. A recursive (or mutually
    // recursive) call inside that body must not re-enter and re-emit it — the
    // call site only needs the function's name, which is available regardless.
    // Kept separate from `required_functions` (which records *finished* bodies)
    // so the callee-before-caller insertion order is preserved.
    emitting: HashSet<Id>,
    // The active generic-parameter substitution while emitting a monomorphized
    // function body (constraint id -> concrete type id).
    current_substitution: HashMap<TypeId, TypeId>,
    // The adapted-instance context while emitting a body
    // (async-polymorphism.md A.1): WHICH parameters are async in the
    // instance being emitted, and its await/instantiation decisions. Base
    // (un-adapted) bodies carry their base entry when they instantiate
    // adapted callees.
    current_adapted: Vec<Id>,
    current_instance: Option<crate::analyzer::AdaptedInstance>,
    // The source name of the function whose body is being emitted — the spawn
    // ORIGIN stamped into `__task` calls, so an unobserved task failure can
    // name where it was spawned. `None` at module level ("top level").
    current_origin: Option<&'src str>,
    // B318 S4 (`visibility.md` §3.5) — the FILE whose admitted-impl set this
    // body's member lookups run under: the file the body was DECLARED in, not
    // the file that instantiated it.
    //
    // A generic function in `a.vl` means what `a.vl`'s imports say it means, at
    // every instantiation. That is `prelude.md` §7's rule ("a consumer cannot
    // change what a dependency's source means") and it is the only rule under
    // which a library is analysable at all — the alternative, resolving a
    // monomorphized body under the INSTANTIATING file's set, makes one source
    // text mean different things in different callers.
    //
    // It matters here and nowhere else in emission because `select_member`
    // takes `maxima(..).first()`: with two equally specific inherent impls both
    // declaring the name it picks one arbitrarily, which is exactly the silent
    // pick B57 exists to prevent. Until S4 that pair was impossible (the
    // declaration-site rule refused it program-wide); now it is a per-FILE
    // fact, so the file has to travel with the lookup.
    //
    // `None` while nothing in the program restricts anything — the estate's
    // path, and `admitting_file`'s own short-circuit.
    current_admitting_file: Option<crate::analyzer::SourceId>,
    // B318 S4 — the FIRST member lookup this emission lost to the per-importer
    // namespace: a member `select_member` would have found with no file scope
    // and did not find under the emitting body's own file.
    //
    // A body-less call target is the never-silent check's business (B55), and
    // its message says "internal … please report this program" because until
    // S4 every way of reaching it WAS a compiler bug. It is now also a legal
    // program's honest outcome: a file whose selector admits no `tag` and whose
    // generic body calls `.tag()` has written something the compiler must
    // refuse, and refuse in the author's own terms. So the losing lookup leaves
    // its evidence here and the check reads it.
    //
    // A `RefCell` because the lookup sites are `&self` — they resolve, they do
    // not emit — and threading `&mut` through them to carry a diagnostic would
    // put the sink in four signatures to serve one message.
    admission_miss: std::cell::RefCell<Option<AdmissionMiss>>,
    // Every entity emitted as a VALUE reference (the `Expr::Local` arm) —
    // consulted at assembly to tree-shake module-level bindings (F6): a
    // binding emits only if something reachable referenced it.
    referenced_globals: HashSet<Id>,
    // Monomorphized function variants, keyed by (generic function, concrete
    // type arguments) so each distinct instantiation is emitted exactly once.
    instances: HashMap<(Id, Vec<String>, Vec<Id>), String>,
    // The concrete type a trait default method is currently being specialized
    // for, so `self.method()` calls in its body re-dispatch to that type's impl.
    current_self_type: Option<TypeId>,
    // Trait default methods specialized per concrete type, keyed by
    // (default function, concrete type) so each is emitted once.
    default_instances: HashMap<(Id, String), String>,
    /// A124 R3: the emitted vtable for each coerced `(trait, type)` pair, by
    /// its JS name. One table per pair, reachability-driven (§6.2) — a pair
    /// nothing coerces emits nothing.
    vtables: HashMap<(Id, String), String>,
    /// M89: the emitted tables by SLOT SET — every slot a named function, in
    /// order — so two pairs whose tables would be identical share one object.
    vtables_by_slots: HashMap<Vec<(String, String)>, String>,
    /// B711: the hoisted constant for each distinct key literal, by its steps —
    /// `Task.meta.owner` allocates nothing where it is written, however often
    /// that runs.
    key_literals: HashMap<Vec<KeyLiteralStep>, String>,
    /// B711 S3a: one accessor function per partial key literal and the
    /// continuation it serves ([`Transformer::emit_maybe_key_accessor`]).
    maybe_key_accessors: HashMap<(Vec<KeyLiteralStep>, MaybeKeyAccess), String>,
    /// B711 S4: the hoisted shape constant for each root type a
    /// `shape_of<S>()` names, by the type's shape key.
    key_shapes: HashMap<String, String>,
    // Per-type `__drop` helpers (destruction.md §7), keyed by `type_key`. `None`
    // records a type whose destruction is a complete no-op (no `Drop` impl, no
    // resource members) so callers skip it; `Some(name)` is the emitted helper.
    drop_helpers: HashMap<String, Option<String>>,
    // Emitted instance BODIES, by their subject and their canonical text
    // (backlog M16). The memos above key on the instantiation, which is the
    // right question for "have I emitted this instantiation" and the wrong one
    // for "have I emitted this code": a generic body that does not depend on
    // `T` renders identically at every `T` and used to be copied per
    // instantiation. `Transformer::push_or_share` owns the entries and states
    // when a body may join them.
    shared_bodies: HashMap<(SharedBodySubject, String), SharedBody>,
    monomorphized: Vec<js::Node<'src>>,
    // `dbg`'s generated printers (debugging.md S1, `transformer/dbg.rs`): by
    // type key the printer's name, the names taken, and the declarations.
    printers: HashMap<String, String>,
    printer_names: HashSet<String>,
    printer_functions: Vec<js::Node<'src>>,
    // What `dbg(..)` does in this build (`[build] dbg`, debugging.md Q4).
    dbg_policy: crate::options::DbgPolicy,
    // Captures introduced by an `is` test, aliased to the subject's payload
    // slots (e.g. `t[1]`) since they can't be JS bindings in expression position.
    is_bindings: HashMap<Id, js::Node<'src>>,
    // Expressions already evaluated into a temp, which every occurrence names
    // instead of re-evaluating: a compound assignment's INDEXED target subscript,
    // walked once for the write and once for the synthesized re-read (B105).
    // Scoped to that one statement (B713): an id is walked again each time its
    // body is emitted, and a stale entry named another emission's temp.
    hoisted_values: HashMap<Id, js::Node<'src>>,
    /// G24: while a closure SNAPSHOT is being written out, the compile-time
    /// value each binding it closed over held — substituted wherever the body
    /// reads one, so the emitted arrow carries literals instead of names it
    /// could not resolve at runtime. Empty outside a snapshot, and SCOPED (a
    /// nested snapshot extends it and restores on the way out).
    const_capture_values: HashMap<Id, js::Node<'src>>,
    /// G24: the snapshot bodies currently being written out. A `const let`'s
    /// initializer IS its own result's site, so walking the closure would find
    /// the snapshot again; this is what makes the body's one emission
    /// terminate.
    emitting_snapshots: HashSet<Id>,
    // While `Some`, every `is_bindings` lookup records the capture it resolved.
    // A match guard is walked with this on, so the leg's lowering can tell
    // whether the guard READS a capture whose copy has to be declared ahead of
    // it (B59) — the guard's reference is to the copy, not the subject's slot.
    is_binding_reads: Option<HashSet<Id>>,
    // B577: the `match` subject being walked, while it is — the one position
    // where a call handing back a scalar view in its payload keeps the
    // `(base, key)` pair, because the leg's capture binds the view
    // (`wrapped_view_captures`). Saved and restored around each subject, so a
    // `match` nested in the subject's own arguments answers for itself.
    payload_view_subject: Option<Id>,
    // B577: per callee, the variants whose single payload it hands back as a
    // scalar view's pair ([`Self::payload_view_variants`]) —
    // decided by the analyzer's verdict on each payload, which an instance
    // never re-decides, so one answer serves every call.
    payload_view_variants_memo: HashMap<Id, Vec<usize>>,
    // Runtime helper functions (`__parse_i32`, `__env`, `__random_int`) an
    // intrinsic call needs; emitted as a prelude only when used.
    used_helpers: BTreeSet<&'static str>,
    // Host imports an `[extern]` call needs, as module -> imported symbols;
    // emitted as `import { a, b } from "module";` lines at the top.
    used_imports: BTreeMap<String, BTreeSet<String>>,
    // Emit HMR instrumentation (`hmr.md` §5): wrap each transferable module-level
    // binding's initializer in an `__hmr_adopt` thunk and emit a matching
    // `__hmr_expose` getter at the module tail. Set only by an HMR-active `run
    // --watch`; false keeps output byte-identical.
    hmr: bool,
    // Never-silent guard (B55): functions emitted as a call target that have NO
    // source body — a trait's signature-only requirement. Such an emission is
    // always a resolution failure (a generic that never got bound), and its
    // output is `function f(self) {\n}`: a clean compile whose first use of the
    // result is a runtime `TypeError`. Collected here and turned into a hard
    // compile error at assembly, so the class cannot recur silently.
    // E190 adds the REQUESTER: the function whose body was being emitted when
    // the requirement was first reached, as `(bodyless function, requester)`.
    // The bodyless function's own span is the requirement's NAME in std, which
    // the CLI never renders — the refusal printed one bare `Error:` line with no
    // file, no line and no hint which of kolt's 19 files to look in, and the
    // integrator had to instrument this seam by hand to learn that `app_shell`
    // was the frame that asked. That frame is the only location the reader can
    // act on, so it is recorded WITH the emission rather than reconstructed
    // afterwards.
    bodyless_emissions: Vec<(Id, Option<Id>)>,
    // E190: the emission frames currently on the stack, innermost last.
    // `emitting` above is a SET (its question is "am I already inside this
    // body?", which order cannot answer), and `function_with_name` is the one
    // funnel every emitted callable passes through, so the stack is kept here.
    emitting_stack: Vec<Id>,
    // B135: memo for `reaches_bare_requirement` — whether a function's body,
    // transitively through the program call graph, contains a dispatch that
    // would fall through to a bodyless trait requirement if emitted without a
    // substitution. Keyed by the queried root only (the walk's per-query
    // visited set keeps cycles finite without poisoning other roots).
    bare_requirement_memo: HashMap<Id, bool>,
    // Never-silent guard (B68, affine-moves.md §9.4): `drop(x)` sink calls whose
    // argument type did not resolve at the rewrite. Such a call lowers to the
    // bare argument — indistinguishable from the legitimate data no-op — so a
    // resource handed to it is destroyed nowhere, from a compile that reported
    // nothing. Collected here and turned into a hard compile error at assembly,
    // so the class cannot recur silently.
    unresolved_drop_sinks: Vec<Id>,
    /// Array-length folds (`[value; n]`, `arr.len()`) whose length id did not
    /// resolve to a number in the instance being emitted — a length parameter
    /// no substitution reached. Never-silent, as `unresolved_drop_sinks` is.
    unresolved_array_lengths: Vec<Id>,
    // Never-silent guard (B176): `str + value` sites the analyzer admitted on a
    // generic parameter's render bound, whose `to_string` could not be resolved
    // at this monomorphization. Falling through emits the raw host `+` — the
    // exact miscompile the routing exists to remove, and a clean compile that
    // prints the value's runtime shape. Collected here and turned into a hard
    // compile error at assembly, so the class cannot recur silently.
    unrendered_concatenations: Vec<Id>,
    // C11 (`temporary-drop.md`): the resource temporaries lifted out of the
    // statement currently being emitted, innermost last. Each records where its
    // `const` landed in the statement list, so the emitter can close a
    // `try`/`finally` around everything after it. Empty between statements.
    pending_temporaries: Vec<PendingTemporary>,
    /// F138: which `mut` bindings a closure captures — per function being
    /// emitted (a local is captured only by a closure written inside the
    /// function that declares it: the closures whose spans its span holds),
    /// and over the whole program for a module-level binding, each computed
    /// at the first call that could hand one on — see
    /// `transformer/argument_order.rs`.
    captured_mut_bindings: std::cell::OnceCell<HashSet<Id>>,
    function_captures: std::cell::RefCell<HashMap<Id, Rc<HashSet<Id>>>>,
    closure_captures: std::cell::RefCell<crate::captures::ClosureCaptures>,
    closure_spans: std::cell::OnceCell<Vec<argument_order::ClosureSpan>>,
    module_bindings: std::cell::OnceCell<HashSet<Id>>,
    // Route-chunk partition (`bundle-splitting.md` S2): function id -> chunk
    // index, plus how many chunks there are. Empty for every build that did not
    // ask to split, which is what keeps single-file emission byte-identical —
    // the partition is the ONLY thing this feature adds to the walk.
    chunk_members: HashMap<Id, usize>,
    chunk_count: usize,
    // The route gate. `None` for every build that is not splitting.
    chunk_gate: Option<ChunkGate>,
    // The emitted name each gate call resolved to, paired with the name of the
    // boot preload for the same route type (`bundle-splitting.md` §S3). Recorded
    // at emission, so these are PRE-rename names — which is what the planting
    // pass, which runs before the rename, matches against.
    gate_call_names: BTreeMap<String, (String, usize)>,
    // The const pass's per-emission attribution (`const-eval.md` §10.6). `None`
    // for every other transform — an entry build records nothing, and the field
    // is what keeps the emission path it shares with the const pass unchanged.
    recorder: Option<EmissionRecorder>,
    // Set by [`diagnose`]: this walk is being run for its REFUSALS and its
    // output will be dropped, so the cosmetic tail of `assemble` is skipped
    // (backlog M34). `false` for every emitting transform, which is what keeps
    // the emitted text byte-identical.
    diagnose_only: bool,
    // F1 M2: the first NATIVE-ONLY host helper a call reached (a `std::window`
    // `__window_*` or a `std::gfx` `__gfx_*` extern), with the module that
    // declares it. The JavaScript backend has no implementation to emit, so
    // an emitting build refuses the program by the module's name
    // ([`native_only_refusal`]); a check does not, because `vilan check` is
    // the same for both backends.
    native_only_reached: Option<(&'src str, NativeOnly)>,
    // gfx-dev-host.md 3.4: the first `std::gfx` or `std::ui` extern a call
    // reached. Under the dev host ([`DevHost::Addon`]) the call reads its
    // function from the loaded addon and the prelude loads it; otherwise an
    // emitting build refuses the program ([`gpu_refusal`]).
    gpu_reached: Option<&'src str>,
    // Where the GPU externs go: the build's `dev_host` option.
    dev_host: DevHost,
    // E257 S5: leave source-map marks in the tree — a `Mark` before each
    // statement and tail, an `At` around each call. Set only by
    // [`transform_with_source_map`]; every other walk (a plain build, a
    // check's `diagnose`, the const world, the macro interpreter) builds the
    // tree it always did.
    source_marks: bool,
    // E257 S7: record each emitted user function's bindings for the
    // `.vdbg.json` sidecar. Set beside `source_marks` by
    // [`transform_with_source_map`]; it reads the walk and never emits.
    debug_recorder: Option<Box<debug_info::DebugRecorder>>,
}

/// One thing the shared const world declares: a concrete function, or a KEYED
/// emission — a generic instance, a specialized trait default, or a per-type
/// drop helper, all of which land in [`Transformer::monomorphized`]. A keyed
/// emission's identity is reserved BEFORE its body is walked (its
/// `monomorphized` slot is not known until after), so a self- or mutually
/// recursive requirement inside that body still resolves to it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum EmissionId {
    Function(Id),
    Keyed(usize),
}

/// What an emitted body is offered for SHARING under (backlog M16) — the thing
/// being instantiated, so two instances of one generic function can share a
/// body and two unrelated functions that happen to render alike cannot. The
/// two constructors keep the two keyed-emission paths from colliding on a
/// shared `Id` space.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum SharedBodySubject {
    /// A generic function's monomorphized instance.
    Instance(Id),
    /// A trait default method specialized for a concrete type.
    Default(Id),
}

/// An emitted body a later, identical emission may point at instead of
/// pushing its own copy (backlog M16).
#[derive(Clone)]
struct SharedBody {
    /// The surviving instance's emitted name.
    name: String,
    /// Its keyed identity, so the const pass's site accounting can require the
    /// body that survived. `None` outside the const pass, where there is no
    /// accounting to do.
    emission: Option<EmissionId>,
}

/// One emitted instance body as text, with the instance's OWN name and every
/// generated name the body BINDS normalized away — the key
/// [`Transformer::push_or_share`] compares bodies by.
///
/// The names are removed through the same [`rename_node`] walk the release
/// rename uses, not by substituting text: a string LITERAL that happened to
/// contain another instance's name would make two different bodies look alike
/// to a textual swap, and that would be a miscompile rather than a missed
/// optimization. `@` is not an identifier character, so the placeholders
/// cannot collide with a real name.
///
/// **The local gensyms are normalized too (backlog M80), and that is what
/// makes the key about the CODE rather than about the counter.** The
/// generator's anonymous temporaries are minted from one monotonic counter, so
/// two monomorphizations of one function get different ones — and then their
/// bodies, identical in every other character, stopped sharing. C14 S3 gave
/// `std::reactive`'s `observe` two compiler-minted temporaries and the
/// function was emitted TWICE in `reactive-flatten.mjs` and
/// `reactive-on-change.mjs` where it had been emitted once, `$D`/`$H`
/// identical modulo `$E$F` against `$I$J`.
///
/// Two conditions keep the wider equivalence exact rather than merely
/// plausible, and both are needed:
///
///  - only names in the generator's `minted` set are renamed. One generated
///    name is one binding program-wide — `allocate_scope`'s `debug_assert` is
///    that invariant — so a minted name the body binds cannot ALSO be a free
///    reference to something else in the same body, which is the one way a
///    scope-blind rename could make two different bodies look alike. A source
///    name is left alone precisely because it can shadow;
///  - only names the body itself BINDS are renamed, collected through the same
///    hand-written walk the release rename uses. That walk may be incomplete
///    (`rename_for_scopes` reserves the complement for exactly that reason),
///    and an incomplete answer here costs a missed share and nothing else: an
///    unnormalized name simply makes two bodies compare unequal.
///
/// Numbered in walk order, which is deterministic for a given body, so two
/// bodies that differ only in their temporaries' numbering render the same
/// text.
fn canonical_instance_body(node: &js::Node, name: &str, minted: &HashSet<String>) -> String {
    let mut probe = node.clone();
    let mut rename: HashMap<String, String> = HashMap::default();
    rename.insert(name.to_string(), "@".to_string());
    let mut declarations = Vec::new();
    let mut children = Vec::new();
    collect_declarations(
        std::slice::from_ref(node),
        minted,
        &mut declarations,
        &mut children,
    );
    let scope = JsScope {
        declarations,
        children,
    };
    let mut bound = Vec::new();
    collect_bound_names_in_order(&scope, &mut bound);
    for (position, name) in bound.into_iter().enumerate() {
        rename.entry(name).or_insert_with(|| format!("@{position}"));
    }
    rename_node(&mut probe, &rename);
    // The tightest rendering: whitespace options are a fact about the output
    // file, and two bodies are the same body or not regardless of how they
    // will be printed.
    Formatter::from_options(false, false).node(&probe, "", 0)
}

/// Every binding name a scope tree accounts for, in WALK order and without
/// repeats — [`canonical_instance_body`]'s numbering. [`collect_reached_names`]
/// answers the same question as a set, which is the right shape for reserving
/// the complement and the wrong one for numbering.
fn collect_bound_names_in_order(scope: &JsScope, into: &mut Vec<String>) {
    for name in &scope.declarations {
        if !into.contains(name) {
            into.push(name.clone());
        }
    }
    for child in &scope.children {
        collect_bound_names_in_order(child, into);
    }
}

/// B711 S3b: the operands of a key literal's value steps, out of the key
/// [`Transformer::emit_key_value`] built for it (`[[[part, ..]]]`, a
/// position's operand at its part's `index`, an entry's in its kind), in step
/// order. Empty for a literal with no value step; `None` when the key is no
/// such array (a hoisted temp names it).
fn key_value_operands<'src>(
    steps: &[KeyLiteralStep],
    key: &js::Node<'src>,
) -> Option<Vec<js::Node<'src>>> {
    if crate::analyzer::key_operands(steps).next().is_none() {
        return Some(Vec::new());
    }
    let js::Node::Array(outer) = key else {
        return None;
    };
    let [js::Node::Array(erased)] = outer.as_slice() else {
        return None;
    };
    let [js::Node::Array(parts)] = erased.as_slice() else {
        return None;
    };
    let mut operands = Vec::new();
    for (step, part) in steps.iter().zip(parts) {
        let js::Node::Array(fields) = part else {
            continue;
        };
        match step {
            KeyLiteralStep::Position(_) => operands.push(fields.get(1)?.clone()),
            KeyLiteralStep::Entry(_) => {
                let js::Node::Array(kind) = fields.get(3)? else {
                    return None;
                };
                operands.push(kind.get(1)?.clone());
            }
            _ => {}
        }
    }
    Some(operands)
}

/// B711 S3a: what a `MaybeKey` literal's accessor function does at its
/// place, once the walk found it there.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MaybeKeyAccess {
    /// `get`: the place as `Some`, cloned when it is an aggregate.
    Get { copy: bool },
    /// `view` / `change`: the place lent to the body, as its `(base, key)`
    /// pair when it is a scalar.
    Lend { scalar: bool },
    /// `put`: the place written.
    Put,
}

/// What one emission contributed DIRECTLY, recorded the first — and, in the
/// shared world, only — time it is lowered (`const-eval.md` §10.6).
///
/// A per-site mini-program used to re-walk every function its expression
/// reached, and that walk was where the site learned three things besides the
/// code: which module-level bindings it reads (its prelude, and the
/// `unresolved` diagnostics), which runtime helpers it needs, and which host
/// imports it reaches (what `check_capabilities` refuses on). Lowering each
/// function once would lose all three for every site after the first — so each
/// emission records them, together with what it directly required, and a site
/// recovers its exact set by closing over `requires` from its own walk.
#[derive(Clone, Default)]
struct EmissionRecord {
    globals: HashSet<Id>,
    helpers: BTreeSet<&'static str>,
    imports: BTreeMap<String, BTreeSet<String>>,
    /// Everything this body required directly, whether or not the requirement
    /// was already emitted — a memo hit contributes to the reaching site's set
    /// exactly as a fresh emission does.
    requires: Vec<EmissionId>,
}

/// The per-emission records, plus the open frames they are captured in. Present
/// only on the const pass's transformer.
#[derive(Default)]
struct EmissionRecorder {
    frames: Vec<EmissionRecord>,
    records: HashMap<EmissionId, EmissionRecord>,
    /// Where each keyed emission's node landed in `monomorphized`, by reserved
    /// index. `None` until the body is walked and pushed.
    keyed_slots: Vec<Option<usize>>,
    /// The reserved identity of each keyed emission, by the memo key its own
    /// emitter uses — consulted on a memo hit, the one place the identity is
    /// not already in hand.
    instances: HashMap<(Id, Vec<String>, Vec<Id>), EmissionId>,
    defaults: HashMap<(Id, String), EmissionId>,
    drops: HashMap<String, EmissionId>,
    /// G25: a trait object's table, by its emitted NAME — the memo answers a
    /// name, and an M89 alias names the table it repeats.
    vtables: HashMap<String, EmissionId>,
    /// B711: a key literal's hoisted constant, by its emitted name.
    key_literals: HashMap<String, EmissionId>,
}

thread_local! {
    /// How many function bodies the const pass has LOWERED on this thread since
    /// [`reset_const_lowering_count`]. The instrument behind M4-A's pin
    /// (`const-eval.md` §10.6), on the same argument as the call-graph and
    /// name-seed counters beside it: a world lowered once per pass and a world
    /// lowered once per site produce IDENTICAL results — the sharing is
    /// behaviour-neutral by construction — so only a counter can tell them
    /// apart, and only a counter can catch the per-site rebuild creeping back.
    ///
    /// Bumped only under a recorder, so it counts the const pass and nothing
    /// else; one `Cell` bump against a whole function-body walk is
    /// unmeasurable.
    static CONST_LOWERING_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// M147 (3): how many requirement CLOSURES the const pass walked on this
    /// thread since [`reset_const_reach_walks`] — one per requirement, however
    /// many sites require it, once the memo serves the rest. The same argument
    /// as [`CONST_LOWERING_COUNT`]'s: a memoized reach and a re-walked one are
    /// the same set, so only the count tells them apart.
    static CONST_REACH_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many requirement closures the const pass walked on this thread since
/// the last [`reset_const_reach_walks`]. See [`CONST_REACH_WALKS`].
pub fn const_reach_walks() -> usize {
    CONST_REACH_WALKS.with(std::cell::Cell::get)
}

/// Zeroes this thread's [`const_reach_walks`].
pub fn reset_const_reach_walks() {
    CONST_REACH_WALKS.with(|count| count.set(0));
}

/// How many function bodies the const pass has lowered on this thread since the
/// last [`reset_const_lowering_count`]. See [`CONST_LOWERING_COUNT`].
pub fn const_lowering_count() -> usize {
    CONST_LOWERING_COUNT.with(std::cell::Cell::get)
}

/// Zeroes this thread's [`const_lowering_count`].
pub fn reset_const_lowering_count() {
    CONST_LOWERING_COUNT.with(|count| count.set(0));
}

thread_local! {
    /// The source name of every generic function a monomorphization INSTANCE
    /// was minted for on this thread since [`reset_instance_log`] — one entry
    /// per distinct instance KEY, memo hits excluded.
    ///
    /// The instrument the B95/B102 pins need since backlog M16 (`push_or_share`).
    /// Those pins ask whether the instance key discriminates two
    /// instantiations, and they used to ask it by counting how many copies of
    /// a distinctive body the emission carried — a faithful proxy only while
    /// one key meant one emitted copy. It no longer does: a body that renders
    /// the same at every `T` is now emitted ONCE however many keys reach it,
    /// which is the whole point of M16 and would have quietly turned every one
    /// of those pins into a tautology. So the question is asked of the memo
    /// directly, exactly as the const pass's name-seed and call-graph pins ask
    /// theirs of a counter rather than of the output.
    ///
    /// One `String` push per minted instance, against building a whole JS
    /// function body — the same always-on argument `leak_tally` makes, and for
    /// the same reason: a `cfg(test)` instrument would not survive
    /// `vilan-core` being built as a non-test dependency of another crate's
    /// test binary.
    static INSTANCE_LOG: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The functions this thread minted monomorphization instances for since the
/// last [`reset_instance_log`], in mint order. See [`INSTANCE_LOG`].
pub fn instance_log() -> Vec<String> {
    INSTANCE_LOG.with(|log| log.borrow().clone())
}

thread_local! {
    /// The largest composed substitution any instance emission on this thread
    /// has walked a body under since [`reset_substitution_peak`] — the entry
    /// count of `current_substitution`, at its high-water mark.
    ///
    /// B244 made `emit_instance` COMPOSE the enclosing substitution with the
    /// instantiation's own rather than replace it, which is what keeps a
    /// constructor-headed binding's inner parameter reachable through however
    /// many constructors sit between it and its concrete type. The composition
    /// is also the only thing in the transformer that GROWS with monomorphization
    /// depth: every nested emission clones the map in force and extends it, so a
    /// chain n deep clones n times and the innermost map carries every outer
    /// entry the inner ones did not shadow. Nothing measured that (tracker N62),
    /// which means nothing would notice a program whose chain made the clone the
    /// dominant cost of its emission.
    ///
    /// The peak and not a total, because the question is what the deepest point
    /// of a compile costs, and a `Cell<usize>` max on a path that already clones
    /// a `HashMap` is not a cost anyone can measure. Always on, for
    /// [`INSTANCE_LOG`]'s reason: a `cfg(test)` instrument does not survive
    /// `vilan-core` being built as a non-test dependency of another crate's test
    /// binary.
    static SUBSTITUTION_PEAK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The largest composed substitution an instance emission on this thread has
/// walked a body under since the last [`reset_substitution_peak`]. See
/// [`SUBSTITUTION_PEAK`].
pub fn substitution_peak() -> usize {
    SUBSTITUTION_PEAK.with(std::cell::Cell::get)
}

/// Puts this thread's [`substitution_peak`] back to zero.
pub fn reset_substitution_peak() {
    SUBSTITUTION_PEAK.with(|peak| peak.set(0));
}

/// Empties this thread's [`instance_log`].
pub fn reset_instance_log() {
    INSTANCE_LOG.with(|log| log.borrow_mut().clear());
}

/// The three accumulating sets a frame borrows while it is open.
type FrameSets = (
    HashSet<Id>,
    BTreeSet<&'static str>,
    BTreeMap<String, BTreeSet<String>>,
);

/// What a split build's route gate rewires: a recognized `swap` call becomes
/// its `swap_split` twin — the `View` METHOD or, since A85, the free VALUE form
/// — and `std::web::ui::chunk_preload` is planted ahead of the statement that mounts
/// each one. `retarget`'s third element is the emitted call's route-source
/// argument index, which differs between the two shapes (the method carries its
/// receiver first).
struct ChunkGate {
    retarget: Vec<(Id, Id, usize)>,
    preload: Id,
    calls: HashSet<Id>,
}

/// One entry's emission, partitioned. `chunks` is empty unless the transformer
/// was given a route-chunk partition; the eager `nodes` are then exactly the
/// nodes a single-file build would emit minus the chunked function
/// declarations, renamed identically (one walk, one rename, then the split).
struct Assembled<'src> {
    imports: Vec<String>,
    helpers: Vec<&'static str>,
    nodes: Vec<js::Node<'src>>,
    chunks: Vec<Vec<js::Node<'src>>>,
    /// Where `main`'s inlined body starts in `nodes` — the seam a split build
    /// files the chunk map and the registrations into, after every module
    /// binding has initialized and before anything can navigate.
    main_body_start: usize,
    /// E257 S7: the sidecar's records, renamed with the script.
    debug: Option<crate::debug_info::RecordedDebug>,
}

/// How a resource-owning scope's tail value is used when it is restructured into
/// `try`/`finally` (destruction.md §7).
#[derive(Clone)]
enum TailDisposition {
    /// A function body: the tail is `return`ed, flowing out through the finallys.
    Return,
    /// A statement-position scope (a `{}` block used as a statement, a loop body,
    /// a discarded branch): the tail runs for effect, its value dropped.
    Discard,
    /// A value-position `{}` block: the tail is assigned to this temp (declared
    /// before the tries), so the block's value survives the finallys.
    AssignTo(String),
    /// A value-position `if`/`match` arm: the tail assigns to the result temp, or
    /// — if it diverges (`ret`/`jump`) — runs as-is (`push_result_or_divergence`),
    /// inside the drop scope so teardown precedes the branch's result.
    ResultOrDivergence(String),
}

/// One resource temporary lifted out of the statement being emitted
/// (`temporary-drop.md` §7.1): the index of its minted `const` in that
/// statement's node list, the name it was given, and the type whose destructor
/// the closing `finally` calls.
struct PendingTemporary {
    at: usize,
    name: String,
    type_id: TypeId,
}

/// What a direct statement of a scope owes at the scope's end (destruction.md
/// §7). Classified with `&self` so the (`&mut self`) emission can borrow freely.
enum ScopeTeardown {
    /// Nothing — the statement declares no resource this scope destroys.
    None,
    /// A resource `let` still owned at the scope's end.
    Binding(Id),
    /// B62: the resource payloads a `let`-pattern captured out of a consumed
    /// subject, in declaration order.
    Captures(Vec<Id>),
}

impl<'src> Transformer<'src> {
    fn new(program: &'src Program<'src>, options: &BuildOptions) -> Self {
        Self::with_name_seed(program, options, Rc::new(NameSeed::build(program, options)))
    }

    /// [`Transformer::new`] over an ALREADY-BUILT name seed — the entry a caller
    /// that transforms the same program many times uses, so the seed is built
    /// once instead of once per transform. See [`NameSeed`] and
    /// [`ConstProgramSeed`].
    fn with_name_seed(
        program: &'src Program<'src>,
        options: &BuildOptions,
        names: Rc<NameSeed>,
    ) -> Self {
        // `std::io::print`, captured by the analyzer beside `panic`. It used to
        // be looked up in std's package-root scope, which only ever worked
        // because `lib.vl` re-exported it there under the short name — an
        // alias deleted by prelude.md §10.2.
        let print_fn_id = program
            .print_fn_id
            .expect("missing print function in std::io");

        Self {
            formatter: Formatter::from_options(options.indent, options.spaces),
            ng: NameGenerator::new(names),
            print_fn_id,
            panic_fn_id: program.panic_fn_id,
            drop_fn_id: program.drop_fn_id,
            program,
            required_functions: IndexMap::new(),
            emitting: HashSet::default(),
            current_substitution: HashMap::default(),
            current_adapted: Vec::new(),
            current_instance: None,
            current_origin: None,
            current_admitting_file: None,
            admission_miss: std::cell::RefCell::new(None),
            referenced_globals: HashSet::default(),
            instances: HashMap::default(),
            current_self_type: None,
            default_instances: HashMap::default(),
            vtables: HashMap::default(),
            key_literals: HashMap::default(),
            key_shapes: HashMap::default(),
            maybe_key_accessors: HashMap::default(),
            vtables_by_slots: HashMap::default(),
            drop_helpers: HashMap::default(),
            shared_bodies: HashMap::default(),
            monomorphized: Vec::new(),
            printers: HashMap::default(),
            printer_names: HashSet::default(),
            printer_functions: Vec::new(),
            dbg_policy: options.dbg,
            is_bindings: HashMap::default(),
            hoisted_values: HashMap::default(),
            const_capture_values: HashMap::default(),
            emitting_snapshots: HashSet::default(),
            is_binding_reads: None,
            payload_view_subject: None,
            payload_view_variants_memo: HashMap::default(),
            used_helpers: BTreeSet::new(),
            used_imports: BTreeMap::new(),
            hmr: options.hmr,
            bodyless_emissions: Vec::new(),
            emitting_stack: Vec::new(),
            bare_requirement_memo: HashMap::default(),
            unresolved_drop_sinks: Vec::new(),
            unresolved_array_lengths: Vec::new(),
            unrendered_concatenations: Vec::new(),
            pending_temporaries: Vec::new(),
            captured_mut_bindings: std::cell::OnceCell::new(),
            function_captures: std::cell::RefCell::default(),
            closure_captures: std::cell::RefCell::default(),
            closure_spans: std::cell::OnceCell::new(),
            module_bindings: std::cell::OnceCell::new(),
            chunk_members: HashMap::default(),
            chunk_count: 0,
            chunk_gate: None,
            gate_call_names: BTreeMap::new(),
            recorder: None,
            diagnose_only: false,
            native_only_reached: None,
            gpu_reached: None,
            dev_host: options.dev_host,
            source_marks: false,
            debug_recorder: None,
        }
    }

    /// The entry's JavaScript, with the source-map marks its printing
    /// recorded (none unless the printer records them).
    fn transform_entry(self) -> Result<Printed, Error> {
        let formatter = self.formatter.clone();
        let line_break = formatter.line_break;
        let assembled = self.assemble()?;
        debug_assert!(
            assembled.chunks.is_empty(),
            "a single-file build splits nothing"
        );
        let body = formatter.file(&assembled.nodes);
        let (mut text, runtime) = with_prelude(&assembled.imports, &assembled.helpers, body);
        text.push_str(line_break);
        Ok(Printed {
            text,
            marks: formatter.take_marks(),
            runtime,
            debug: assembled.debug,
        })
    }

    fn transform_entry_ast(self) -> Result<JsProgram<'src>, Error> {
        let assembled = self.assemble()?;
        debug_assert!(
            assembled.chunks.is_empty(),
            "a single-file build splits nothing"
        );
        Ok(JsProgram {
            imports: assembled.imports,
            helpers: assembled.helpers,
            nodes: assembled.nodes,
        })
    }

    fn assemble(mut self) -> Result<Assembled<'src>, Error> {
        let global_scope = self
            .program
            .scopes
            .get(&self.program.global_scope_id)
            .unwrap();

        let main_fn = global_scope
            .name_to_id_map
            .get("main")
            .and_then(|id| self.program.functions.get(id))
            .ok_or_else(|| Error {
                trace: Vec::new(),
                note: None,
                msg: "Cannot execute program without a main function".to_string(),
                span: Span::new((), 0..0),
            })?;
        let main_is_async = self.program.async_functions.contains(&main_fn.id);

        // Every module-level binding, in INITIALIZATION order — dependency
        // order over the load-time relation, ties broken by the canonical key
        // (`b33-emission-order.md`). A module-level `let` emits a non-hoisted
        // `const`, so declaration order IS initialization order: a binding
        // whose initializer evaluates another must be declared after it. The
        // call graph serves both this and the reachability filter below — and
        // it is the one the post-`analyze()` cycle check already built
        // ([`Program::call_graph`]), not a second build of the same thing.
        let graph = self.program.call_graph();
        let global_variables = crate::init_order::initialization_order(self.program, graph);

        // Walk the module-level bindings the entry can REACH, in initialization
        // order, keeping each binding's nodes separate (F6 — a binding emits
        // only if something reachable references it; the stated semantics: a
        // dropped binding's initializer does not run — module state exists
        // only if something reaches it; top-level side effects are not a
        // promise). Reachability comes from the call graph — the same edges
        // platform coloring admits over — so a dropped binding is never even
        // walked: its initializer can't retain callees, nor drag their host
        // `import ... from "node:..."` lines into a bundle that never runs
        // it. Assembly still keeps only bindings that emitted code actually
        // referenced (dispatch candidates over-approximate reachability, like
        // everywhere else — such a binding is walked but then dropped here,
        // and it was admission-checked by the same graph).
        // The route gate is a second root: nothing in source calls
        // `View.swap_split`, so its own module state (the pending signal) is
        // invisible to a walk from `main` alone.
        let gate_roots: Vec<Id> = self
            .chunk_gate
            .as_ref()
            .map(|gate| {
                let mut roots: Vec<Id> = gate.retarget.iter().map(|(_, to, _)| *to).collect();
                roots.push(gate.preload);
                roots
            })
            .unwrap_or_default();
        let reachable_bindings =
            crate::platform_color::reachable_bindings(self.program, graph, main_fn.id, &gate_roots);
        let binding_nodes: Vec<(Id, Vec<js::Node<'src>>)> = global_variables
            .iter()
            .filter(|binding| reachable_bindings.contains(binding))
            .map(|&binding| (binding, self.walk_module_binding(binding)))
            .collect();

        let saved_instance = self.enter_instance(main_fn.id, Vec::new());
        // A `main` owning resource locals is restructured into `try`/`finally`
        // teardown (destruction.md §7); one owning none emits exactly as before.
        // `process.exit` does NOT run pending `finally` blocks, so a non-void exit
        // code is captured to a temp *inside* the drop scope, the finallys (drops)
        // run, and only THEN does `process.exit` fire — teardown genuinely precedes
        // exit. A void tail (or a host without `process.exit`, e.g. the browser)
        // needs no capture: teardown runs and `main` falls through, the tail's side
        // effects preserved.
        let mut t_main_fn_body = if self.scope_needs_drops(&main_fn.body.0) {
            let tail_is_void = self.main_tail_is_void(main_fn.body.1);
            if tail_is_void || !self.program.platform.has_process_exit() {
                let mut body = self.walk_scope_body(
                    &main_fn.body.0,
                    0,
                    main_fn.body.0.len(),
                    Some((main_fn.body.1, TailDisposition::Discard)),
                );
                // B214: no exit code to carry — a `ret` here just leaves.
                if !main_is_async {
                    wrap_main_returns(&mut body, None);
                }
                body
            } else {
                let exit_temp = self.ng.next_name();
                let mut body = vec![js::Node::LetVariable(js::Variable {
                    name: exit_temp.clone(),
                    value: Box::new(js::Node::Void),
                })];
                let mut wrapped = self.walk_scope_body(
                    &main_fn.body.0,
                    0,
                    main_fn.body.0.len(),
                    Some((main_fn.body.1, TailDisposition::AssignTo(exit_temp.clone()))),
                );
                // B214: the label wraps the BODY only — the temp is declared
                // before it and the `process.exit` runs after it, so an early
                // `ret` that breaks out still exits with the code it set.
                if !main_is_async {
                    wrap_main_returns(&mut wrapped, Some(&exit_temp));
                }
                body.extend(wrapped);
                body.push(js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(js::Node::Local("process".to_string())),
                        "exit".to_string(),
                    )),
                    vec![js::Node::Local(exit_temp)],
                ));
                body
            }
        } else {
            let mut t_main_fn_body = self.walk_list(&main_fn.body.0);

            // Emit main's trailing expression (and any statements it expands to). On
            // Node a non-void result is forwarded to `process.exit` (the exit code); a
            // void tail (e.g. a block ending in a loop) exits normally. The browser has
            // no exit code, so the tail is emitted as a plain statement — its side
            // effects still run (a `main` that ends in `render()`), the value discarded.
            let tail = self
                .walk_entity(main_fn.body.1, &mut t_main_fn_body)
                .filter(|value| !matches!(value, js::Node::Void));
            // B152: a tail that already LEAVES the scope (`ret` / `jump` written
            // as `main`'s final expression) is the statement it is under every
            // disposition — exiting or assigning one emits `process.exit(return)`.
            let tail = match tail {
                Some(value) if value.is_divergent() => {
                    t_main_fn_body.push(value);
                    None
                }
                // std-54's B?1: a tail whose TYPE is void — a `match` of void
                // arms, a call written without its `;` — has no exit code to
                // forward, so it is a plain statement and `main` falls
                // through: `process.exit` would end the process under a
                // spawned task still pending, which the native backend waits
                // for.
                Some(value) if self.main_tail_is_void(main_fn.body.1) => {
                    t_main_fn_body.push(value);
                    None
                }
                other => other,
            };
            // B214: a `ret` in this `main` needs the labeled-block wrapper, and
            // the wrapper has to sit between the exit-code temp and the
            // `process.exit` that reads it — so the exit is decided here rather
            // than by pushing the tail straight into the body. A `main` with no
            // such `ret` takes the `None` arm, which is the emission that shipped.
            let exit_code_temp = (!main_is_async
                && returns_at_module_scope(&t_main_fn_body)
                && tail.is_some()
                && self.program.platform.has_process_exit())
            .then(|| self.ng.next_name());
            match (tail, &exit_code_temp) {
                // An exit code AND an early `ret`: the tail lands in the temp
                // inside the block, every `ret` assigns the same temp on its way
                // out, and one `process.exit` after the block reads it.
                (Some(value), Some(temp)) => {
                    t_main_fn_body.push(js::Node::Assignment(
                        Box::new(js::Node::Local(temp.clone())),
                        Box::new(value),
                    ));
                }
                // A host with `process.exit` (Node) forwards `main`'s result as the
                // exit code; the browser (and the host-less `none`, which the CLI
                // refuses to *build*) has none, so the tail is a plain statement.
                (Some(value), None) => {
                    let statement = if self.program.platform.has_process_exit() {
                        js::Node::Call(
                            Box::new(js::Node::Property(
                                Box::new(js::Node::Local("process".to_string())),
                                "exit".to_string(),
                            )),
                            vec![value],
                        )
                    } else {
                        value
                    };
                    t_main_fn_body.push(statement);
                }
                (None, _) => {}
            }
            if !main_is_async {
                wrap_main_returns(&mut t_main_fn_body, exit_code_temp.as_deref());
            }
            if let Some(temp) = exit_code_temp {
                t_main_fn_body.insert(
                    0,
                    js::Node::LetVariable(js::Variable {
                        name: temp.clone(),
                        value: Box::new(js::Node::Void),
                    }),
                );
                t_main_fn_body.push(js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(js::Node::Local("process".to_string())),
                        "exit".to_string(),
                    )),
                    vec![js::Node::Local(temp)],
                ));
            }
            t_main_fn_body
        };
        self.record_main_frame(main_fn);

        self.restore_instance(saved_instance);

        // An async `main` (it awaits) runs inside an invoked async arrow, since
        // module initialization is synchronous and there is no top-level await
        // to lift it into (`execution.md` §7.1): `(async () => { .. })()`.
        //
        // That promise used to be DISCARDED (J6). A rejection then reached the
        // host only as an unhandled-rejection event, so what a failing `main`
        // did was the host's default policy rather than vilan's: Node ≥15
        // happens to rethrow and exit non-zero, but it buries the program's
        // error under `UnhandledPromiseRejection` and an engine-internal
        // stack, and a host configured otherwise (or an older Node) exits 0.
        // A *sync* `main` that panics has always terminated with the message
        // and a non-zero code, and async `main` is the substitute vilan steers
        // people to instead of top-level await — so the two must agree.
        //
        // `.catch` and not `await`: attaching a handler does not delay
        // anything, so a `main` that never settles (a listening server) is
        // untouched — it keeps running, and the handler simply never fires.
        // `process.exit` rather than `exitCode`, for the same reason in
        // reverse: a rejection while some other handle is still live (that
        // same listener) would otherwise set a code and then hang forever.
        // The unwind through `main` has already run its `finally` blocks by
        // the time the handler sees the error, so exiting here does not skip
        // teardown the way §7.1's exit-code path would.
        if main_is_async {
            let invocation = js::Node::Call(
                Box::new(js::Node::Closure(js::Closure {
                    parameters: Vec::new(),
                    body: t_main_fn_body,
                    is_async: true,
                    // E331: with a map, the wrapper's head is a mark at `main`
                    // itself, so a debugger finds `main`'s frame (and the
                    // sidecar's record of it) in the arrow an async `main`
                    // runs in. Without one it stays an origin-less arrow.
                    origin: self.source_marks.then_some(main_fn.id),
                })),
                Vec::new(),
            );
            // The browser has no exit code; its unhandled-rejection path
            // already reports to the console, so there is nothing to add.
            t_main_fn_body = if self.program.platform.has_process_exit() {
                let error_name = self.ng.next_name();
                vec![js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(invocation),
                        "catch".to_string(),
                    )),
                    vec![js::Node::Closure(js::Closure {
                        parameters: vec![js::Parameter {
                            name: error_name.clone(),
                        }],
                        body: vec![
                            js::Node::Call(
                                Box::new(js::Node::Property(
                                    Box::new(js::Node::Local("console".to_string())),
                                    "error".to_string(),
                                )),
                                vec![js::Node::Call(
                                    Box::new(js::Node::Local("String".to_string())),
                                    vec![js::Node::Local(error_name)],
                                )],
                            ),
                            js::Node::Call(
                                Box::new(js::Node::Property(
                                    Box::new(js::Node::Local("process".to_string())),
                                    "exit".to_string(),
                                )),
                                vec![js::Node::Number("1".to_string(), None)],
                            ),
                        ],
                        is_async: false,
                        origin: None,
                    })],
                )]
            } else {
                vec![invocation]
            };
        }

        // Assembly-time tree-shake: keep a binding's declaration only when
        // something emitted referenced it.
        let emitted_bindings: Vec<Id> = binding_nodes
            .iter()
            .filter(|(binding, _)| self.referenced_globals.contains(binding))
            .map(|(binding, _)| *binding)
            .collect();
        let t_global_variables: Vec<js::Node<'src>> = binding_nodes
            .into_iter()
            .filter(|(binding, _)| self.referenced_globals.contains(binding))
            .flat_map(|(_, nodes)| nodes)
            .collect();

        // HMR (`hmr.md` §5): one `__hmr_expose` getter per non-excluded binding
        // that actually emitted, at the module tail (after the globals, before
        // main). The getter closes over the live binding, so capture at swap time
        // reads the current value; a payload getter reads the value cell
        // (`Signal` -> `[0].v`, `Shared` -> `.v`). Referenced by the binding's
        // emitted identifier, so `rename_for_scopes` rewrites both consistently.
        let mut hmr_expose: Vec<js::Node<'src>> = Vec::new();
        if self.hmr {
            for binding in &emitted_bindings {
                let Some(hmr_binding) = self.program.hmr_bindings.get(binding) else {
                    continue;
                };
                if hmr_binding.form == TransferForm::Excluded {
                    continue;
                }
                let key = hmr_binding.key.clone();
                let fingerprint = hmr_binding.fingerprint;
                let form = hmr_binding.form;
                let name = self.ng.name_for(*binding);
                let getter_body = match form {
                    TransferForm::Value => js::Node::Local(name),
                    TransferForm::SignalPayload => js::Node::Property(
                        Box::new(js::Node::PropertyIndex(
                            Box::new(js::Node::Local(name)),
                            Box::new(js::Node::Number("0".to_string(), None)),
                        )),
                        "v".to_string(),
                    ),
                    TransferForm::SharedPayload => {
                        js::Node::Property(Box::new(js::Node::Local(name)), "v".to_string())
                    }
                    // A102: the getter reads the memo cell WITHOUT forcing it —
                    // exposing a lazy binding must not run the initializer the
                    // program chose not to run — and throws when the cell is not
                    // `done`, which is how the capture already spells "this key
                    // carries nothing" (`hmr.md` §3 step 1 skips a throwing
                    // getter). So a pending or poisoned binding re-mints, and a
                    // forced one hands over its value.
                    TransferForm::LazyValue => js::Node::Call(
                        Box::new(js::Node::Local("__hmr_lazy_value".to_string())),
                        vec![js::Node::Local(name)],
                    ),
                    TransferForm::Excluded => unreachable!("filtered above"),
                };
                let getter = js::Node::Closure(js::Closure {
                    parameters: Vec::new(),
                    body: vec![js::Node::Return(Box::new(getter_body))],
                    is_async: false,
                    origin: None,
                });
                hmr_expose.push(js::Node::Call(
                    Box::new(js::Node::Local("__hmr_expose".to_string())),
                    vec![
                        js::Node::String(Cow::Owned(key)),
                        js::Node::Number(fingerprint.to_string(), None),
                        getter,
                    ],
                ));
            }
        }

        // B318 S4 (`visibility.md` §3.5): the body-less target below is USUALLY
        // a compiler bug, and since the per-importer namespace it can also be a
        // legal program's honest outcome — a generic body whose DECLARING file
        // admits no implementation of the member it calls. That is the author's
        // to fix and the message has to say so, in the author's own terms,
        // rather than asking them to report a program that is working exactly
        // as ruled. Checked FIRST because it is the specific diagnosis of the
        // general symptom below.
        if let Some(miss) = self.admission_miss.borrow_mut().take() {
            let module = |source: crate::analyzer::SourceId| -> Option<String> {
                self.program
                    .canonical_sources
                    .get(source.0 as usize)
                    .and_then(|path: &std::path::PathBuf| path.file_stem())
                    .and_then(|stem| stem.to_str())
                    .map(str::to_owned)
            };
            let member = miss.member;
            let declaring = module(miss.declared_in).unwrap_or_else(|| "that module".to_string());
            // E185: the importing module's SPELLED name. The body that asked
            // may be `[derive(..)]`-synthesized, whose source id is the
            // sentinel outside `sources` — `note_source_of` resolves it to the
            // file the derive was written in, which is the file whose import
            // the steer below asks the reader to widen.
            let here = miss
                .importing_body
                .and_then(|body| self.program.note_source_of(body))
                .and_then(module)
                .or_else(|| module(miss.importer))
                .unwrap_or_else(|| "that module".to_string());
            let error = Error {
                trace: Vec::new(),
                note: None,
                span: Span::default(),
                msg: format!(
                    "'{member}' is provided by an `impl` in module `{declaring}`, and module \
                     `{here}` does not admit it: a generic body resolves under the file it was \
                     DECLARED in, not the file that instantiated it, so widening the import at \
                     the CALLER does not reach it. Widen `{here}`'s own import of \
                     `{declaring}` — `(impl *)` admits every implementation it declares"
                ),
            };
            // E185: and PLACED — through the one anchoring rule every
            // post-`analyze` pass uses (E16), which re-spans generated code at
            // the attribute that generated it. The file rides in the note, the
            // channel the CLI reads a transformer refusal's location from; the
            // refusal used to carry `0..0` against the entry, so it rendered at
            // the entry's first byte whatever module it was about.
            let Some(body) = miss.importing_body else {
                return Err(error);
            };
            let (mut error, source) = self.program.anchored(error, body);
            error.note = Some(Note {
                span: error.span,
                msg: format!("`{here}` is the module whose import decides this"),
                source: Some(source),
            });
            return Err(error);
        }

        // Never-silent (B55): refuse to ship a program that emitted a body-less
        // function as a call target. The emitted body is empty, so the call
        // yields `undefined` and the first use of the result is a runtime
        // `TypeError` — from a compile that reported nothing. Whatever failed to
        // resolve upstream, it must not leave here quietly.
        if let Some(&(function_id, requester)) = self.bodyless_emissions.first() {
            let function = self.program.functions.get(&function_id);
            let name = function.map(|function| function.name).unwrap_or("?");
            let declaring_trait = self
                .program
                .traits
                .values()
                .find(|trait_| trait_.declarations.values().any(|id| *id == function_id))
                .map(|trait_| trait_.name);
            let source = match declaring_trait {
                Some(trait_name) => format!("`{trait_name}`'s requirement `{name}`"),
                None => format!("`{name}`"),
            };
            // E190: the frame that asked. The requirement's own name span sits
            // in std (or wherever the trait is declared), and the CLI attributes
            // a transformer refusal to the ENTRY — so the span rendered nothing
            // at all. The requester's name span is a real location in a file the
            // author owns, and the note carries the file so the attribution can
            // follow it.
            let requester = requester.and_then(|id| {
                let frame = self.program.functions.get(&id)?;
                let file = self.program.source_of(id);
                let path = file
                    .and_then(|source| self.program.source_path(source))
                    .map(|path| path.display().to_string());
                Some((frame.name, frame.name_span, file, path))
            });
            let asked = bodyless_refusal_frame(
                requester
                    .as_ref()
                    .map(|(frame, _, _, path)| (*frame, path.as_deref())),
            );
            let span = match &requester {
                Some((_, name_span, _, _)) => *name_span,
                None => function
                    .map(|function| function.name_span)
                    .unwrap_or_default(),
            };
            let note = requester.as_ref().map(|(frame, name_span, file, _)| Note {
                span: *name_span,
                msg: format!("`{frame}` is the body that reached the requirement"),
                source: *file,
            });
            return Err(Error {
                trace: Vec::new(),
                note,
                span,
                msg: format!(
                    "internal: a call resolved to {source}, which has no body — \
                     emitting it would produce an empty function and a runtime \
                     `TypeError`. The receiver's type could not be resolved to a \
                     concrete implementation at this call{asked}; please report \
                     this program"
                ),
            });
        }

        // Never-silent (B68, affine-moves.md §9.4): refuse to ship a program with
        // a `drop(x)` whose argument type did not resolve. The rewrite decides
        // between a destructor and the data no-op purely by that type, so an
        // unresolved one silently picks the no-op — and a resource handed to the
        // sink is destroyed nowhere, from a compile that reported nothing. This
        // is the class `drop(f(x))` belonged to; it must not leave here quietly.
        if let Some(&call_id) = self.unresolved_drop_sinks.first() {
            return Err(Error {
                trace: Vec::new(),
                note: None,
                span: self
                    .program
                    .span_map
                    .get(&call_id)
                    .map(|span| **span)
                    .unwrap_or_default(),
                msg: "internal: the type of this `drop` argument could not be \
                      resolved, so the sink cannot tell a resource from data and \
                      would tear nothing down; please report this program"
                    .to_string(),
            });
        }

        if let Some(&expr_id) = self.unresolved_array_lengths.first() {
            return Err(Error {
                trace: Vec::new(),
                note: None,
                span: self
                    .program
                    .span_map
                    .get(&expr_id)
                    .map(|span| **span)
                    .unwrap_or_default(),
                msg: "internal: this array length did not resolve to a number in the \
                      instance being emitted; please report this program"
                    .to_string(),
            });
        }

        // Never-silent (B176): refuse to ship a program whose admitted `str +
        // value` could not reach the render bound's `to_string`. The
        // concatenation was admitted BECAUSE the bound promises a string form;
        // emitting the raw `+` instead prints the value's runtime shape from a
        // compile that reported nothing — the miscompile itself, and the one
        // this routing exists to remove.
        if let Some(&binary_id) = self.unrendered_concatenations.first() {
            return Err(Error {
                trace: Vec::new(),
                note: None,
                span: self
                    .program
                    .span_map
                    .get(&binary_id)
                    .map(|span| **span)
                    .unwrap_or_default(),
                msg: format!(
                    "internal: this concatenation was admitted on a generic \
                     parameter's `{RENDER_MEMBER}` bound, but no implementation \
                     could be resolved for it here — concatenating the operand \
                     directly would print the value's runtime shape; please \
                     report this program"
                ),
            });
        }

        // E323/E324: what the sidecar can name only once the walk is over —
        // the functions a written `Debug` impl prints by, the tables each
        // trait object can hold (a listed arm: it records, it emits nothing).
        self.finish_debug_recording();

        let mut t_functions = self.required_functions.into_iter().collect::<Vec<_>>();
        let program = self.program;
        t_functions.sort_by_key(|a| program.canonical_declaration_key(a.0));

        // The route-chunk partition (`bundle-splitting.md` §1): a function
        // reachable from exactly one route arm and nothing eager leaves the
        // entry bundle. Everything else — module bindings included, which is
        // what keeps B33's initialization order whole — stays. The buckets are
        // assembled into ONE node vector below and split apart only after the
        // rename, so a chunk's declarations are named exactly as they would
        // have been in the single-file build and can never collide with the
        // eager scope they read through the registry.
        let mut eager_functions: Vec<js::Node<'src>> = Vec::new();
        let mut chunked: Vec<Vec<js::Node<'src>>> = vec![Vec::new(); self.chunk_count];
        for (id, node) in t_functions {
            match self.chunk_members.get(&id) {
                Some(&chunk) => chunked[chunk].push(node),
                None => eager_functions.push(node),
            }
        }
        let t_functions = eager_functions.into_iter();

        // Monomorphized variants are plain function declarations too; ordering
        // among declarations is irrelevant since JS hoists them. They carry no
        // function id, so they are never chunked — a conservative eager
        // placement, correct at the cost of a chunk-exclusive instantiation
        // riding along.
        // `dbg`'s printers (debugging.md S1) ride with the instances: plain
        // declarations, eager, never chunked.
        let t_instances = self
            .monomorphized
            .into_iter()
            .chain(std::mem::take(&mut self.printer_functions));

        let mut nodes = t_functions.collect::<Vec<_>>();
        // Each chunk's declarations occupy one contiguous run, recorded so the
        // rename below can see the whole program in one scope tree and the runs
        // can then be lifted out intact.
        let mut chunk_ranges: Vec<(usize, usize)> = Vec::with_capacity(chunked.len());
        for bucket in chunked {
            let start = nodes.len();
            nodes.extend(bucket);
            chunk_ranges.push((start, nodes.len()));
        }
        nodes.extend(t_instances);
        nodes.extend(t_global_variables);
        nodes.extend(hmr_expose);
        let mut main_body_start = nodes.len();
        nodes.extend(t_main_fn_body);

        // The boot preload (`bundle-splitting.md` §S3). The gate's chunk fetch
        // is issued when `swap_split` runs, and `swap_split` is the LAST call in
        // the view chain that mounts it — so today the whole shell subtree is
        // built before the boot route's chunk is even asked for. Planting
        // `__chunk_preload(<route signal>)` immediately before that statement
        // puts the fetch on the wire first and the shell build in its shadow.
        // Runs before the rename, so the planted names are renamed with every
        // other reference to the same binding.
        let mut preloads = 0usize;
        let planted = plant_boot_preloads(&mut nodes, &self.gate_call_names, &mut preloads);
        main_body_start += planted.iter().filter(|at| **at < main_body_start).count();

        // Host imports (`import { a, b } from "module";`) from `[extern]` calls,
        // then runtime helpers (`__parse_i32`, ...) — both a prelude before the body.
        let imports = self
            .used_imports
            .iter()
            .map(|(module, symbols)| {
                let names = symbols.iter().cloned().collect::<Vec<_>>().join(", ");
                format!("import {{ {} }} from \"{}\";", names, module)
            })
            .collect::<Vec<_>>();
        // M185: a compiler without the image codec refuses a program that
        // needs it, rather than emitting a bundle with no codec in it. Here,
        // where the helper set is final: every emission is done.
        if let Some(error) = image_codec_refusal(&self.used_helpers) {
            return Err(error);
        }
        // F1 M2: a native-only module, refused by name — except by a check.
        if !self.diagnose_only
            && let Some((symbol, native_only)) = self.native_only_reached
        {
            return Err(native_only_refusal(symbol, native_only, self.dev_host));
        }
        // gfx-dev-host.md 3.4: the GPU externs, on the dev host or refused.
        let mut imports = imports;
        if !self.diagnose_only
            && let Some(symbol) = self.gpu_reached
        {
            if let Some(refusal) = gpu_refusal(symbol, self.program.platform, self.dev_host) {
                return Err(refusal);
            }
            if let DevHost::Addon(addon) = self.dev_host {
                imports.push(dev_host_prelude(addon));
            }
        }
        let mut helpers = self.used_helpers.into_iter().collect::<Vec<_>>();
        close_helper_dependencies(&mut helpers);

        // Re-allocate names over the JS scope tree so disjoint scopes share them
        // (readable: both sibling `value`s stay `value`; release: reuse short
        // names per function).
        //
        // Everything this function can REFUSE has already been decided above —
        // the missing `main` at the top, then B55's body-less emission, B68's
        // unresolved `drop` sink, B176's unrendered concatenation and M185's
        // missing image codec — and this
        // pass returns `()`, so there is nothing left here for a `check` to
        // learn. It is also 5.8% of a cold check's instructions (backlog M34),
        // which is why a caller that is going to drop the text says so rather
        // than paying for names nobody will read.
        if !self.diagnose_only {
            let rename = rename_for_scopes(&self.ng, self.program, &mut nodes);
            if let Some(recorder) = self.debug_recorder.as_mut() {
                recorder.recorded.rename(&rename);
            }
        }
        // Lift the chunk runs out, last first so the earlier ranges stay valid.
        let mut chunks: Vec<Vec<js::Node<'src>>> = Vec::with_capacity(chunk_ranges.len());
        for (start, end) in chunk_ranges.iter().rev() {
            chunks.push(nodes.drain(start..end).collect());
            main_body_start -= end - start;
        }
        chunks.reverse();
        Ok(Assembled {
            imports,
            helpers,
            nodes,
            chunks,
            main_body_start,
            debug: self.debug_recorder.map(|recorder| recorder.recorded),
        })
    }

    /// Push an expression-position result into `body`: normally an
    /// assignment into `result_name`, but a DIVERGING value (`return`,
    /// `break`, `continue` — a `Never`-typed match leg or if branch) is a
    /// statement of its own; `x = return e` is not JavaScript.
    fn push_result_or_divergence(
        &mut self,
        result_name: &str,
        value: js::Node<'src>,
        body: &mut Vec<js::Node<'src>>,
    ) {
        match value {
            value if value.is_divergent() => body.push(value),
            value => body.push(js::Node::Assignment(
                Box::new(js::Node::Local(result_name.to_string())),
                Box::new(value),
            )),
        }
    }

    /// One MODULE-LEVEL binding, walked under the file that DECLARES it
    /// (B349, `visibility.md` §3.5).
    ///
    /// `current_admitting_file` had exactly one writer — `enter_instance`, a
    /// FUNCTION-body seam — so a top-level initializer resolved its members
    /// under `None`, which is "no file restricts anything": every impl in the
    /// program was admissible from a module-level `let`, however narrow the
    /// declaring file's own `(impl ..)` selector was. It was harmless in the
    /// estate only because a module binding sits in the file that declares it
    /// and that file admits its own blocks — a coincidence of where the code
    /// is written, not the rule §3.5 states — and a binding whose initializer
    /// calls a GENERIC whose body needs an impl the declaring file does not
    /// admit went through the hole.
    ///
    /// `admitting_file` answers `None` when nothing in the program restricts
    /// anything, so a program with no selector walks exactly as before.
    fn walk_module_binding(&mut self, binding: Id) -> Vec<js::Node<'src>> {
        let file = self.program.admitting_file(binding);
        let saved = std::mem::replace(&mut self.current_admitting_file, file);
        let nodes = self.walk_list(&[binding]);
        self.current_admitting_file = saved;
        nodes
    }

    fn walk_list(&mut self, list: &[Id]) -> Vec<js::Node<'src>> {
        let mut block = Vec::new();
        self.walk_entities(list, &mut block);
        block
    }

    fn walk_entities(&mut self, ids: &[Id], block: &mut Vec<js::Node<'src>>) {
        for id in ids {
            self.emit_statement(*id, block);
        }
    }

    /// Emit one statement into `block`, then close the `finally` of every
    /// resource temporary the statement lifted (C11) — the whole of what
    /// "a temporary is owned by its statement" means, in one place.
    ///
    /// A statement that lifts nothing takes exactly the path it always did,
    /// which is what keeps every resource-free program byte-identical.
    fn emit_statement(&mut self, id: Id, block: &mut Vec<js::Node<'src>>) {
        let mark = self.pending_temporaries.len();
        let statement_mark = self.mark_statement(id, block);
        let base = block.len();
        if let Some(node) = self.walk_entity(id, block) {
            // A statement whose value is discarded and is `undefined` (e.g.
            // the trailing void of a block used as a statement) is a no-op.
            if !matches!(node, js::Node::Void) {
                block.push(node);
            }
        }
        Self::drop_bare_mark(statement_mark, block);
        self.close_temporaries(mark, base, block);
    }

    /// E257 S5: a statement mark for `id` at the end of `block`, when this
    /// walk leaves marks — its index, for [`Self::drop_bare_mark`]. Placed
    /// BEFORE the statement is walked, so the lifted temporaries and
    /// preludes its lowering pushes sit after it and the map points the
    /// whole run of JS at the one source statement.
    fn mark_statement(&self, id: Id, block: &mut Vec<js::Node<'src>>) -> Option<usize> {
        if !self.source_marks {
            return None;
        }
        block.push(js::Node::Mark(id));
        Some(block.len() - 1)
    }

    /// Drops a statement mark the statement emitted nothing after, so a mark
    /// is never the last item of its list and a list that was empty without
    /// marks stays empty with them — every `last()` and `is_empty()` the
    /// lowering asks of a list answers as it did.
    fn drop_bare_mark(statement_mark: Option<usize>, block: &mut Vec<js::Node<'src>>) {
        if let Some(index) = statement_mark
            && index + 1 == block.len()
        {
            block.pop();
        }
    }

    /// E257 S5: a tail's mark, pushed just before the statement the tail
    /// becomes (`return <tail>`, an assignment to a result temp, the bare
    /// value) — after the tail's own preludes, which is the one place a tail
    /// has: its value is not known until they ran.
    fn mark_tail(&self, tail: Id, block: &mut Vec<js::Node<'src>>) {
        if self.source_marks {
            block.push(js::Node::Mark(tail));
        }
    }

    /// E257 S7: what a closure's `return` or a match leg's value maps to —
    /// the tail its body block ends with (`|value| { let total = ..; total }`
    /// returns at `total`'s line, where a breakpoint on it binds), or the body
    /// itself when it is no block or its tail has no text of its own.
    fn tail_anchor(&self, body: Id) -> Id {
        if !self.source_marks {
            return body;
        }
        match self.program.entity_map.get(&body) {
            Some(Expr::Block((_, tail)))
                if self
                    .program
                    .span_map
                    .get(tail)
                    .is_some_and(|span| span.start != span.end) =>
            {
                *tail
            }
            _ => body,
        }
    }

    /// E257 S5: a call mark around a lowered CALL, when this walk leaves
    /// marks — `At(id, call)`, or `await` around a marked call. Placed here,
    /// inside the ownership seams, so a return-position `__clone(f(x))` marks
    /// the user's call and not the copy around it. Anything else a call
    /// lowers to — a property read, an operator, `undefined` for a stripped
    /// `dbg` — is left alone: the mark wraps only what prints as a call, so
    /// every question the lowering asks of the node's shape is asked of the
    /// shape it had.
    fn mark_call(&self, id: Id, node: js::Node<'src>) -> js::Node<'src> {
        if !self.source_marks {
            return node;
        }
        // The shape first: it is a field read, where the entity's kind is a
        // table lookup this would otherwise pay for every expression lowered.
        let is_call = match &node {
            js::Node::Call(..) => true,
            js::Node::Await(operand) => matches!(**operand, js::Node::Call(..)),
            _ => false,
        };
        if !is_call || !matches!(self.program.entity_map.get(&id), Some(Expr::Call(_))) {
            return node;
        }
        match node {
            js::Node::Await(operand) => js::Node::Await(Box::new(js::Node::At(id, operand))),
            node => js::Node::At(id, Box::new(node)),
        }
    }

    /// Give a resource temporary a name and remember where it landed.
    ///
    /// The `const` goes into the STATEMENT's node list rather than into the
    /// expression, because a `finally` needs a statement to sit after — and it
    /// goes there before the rest of the statement is emitted, so the value is
    /// acquired outside the `try` it will be destroyed by (`destruction.md`
    /// §7's mid-acquisition law, which a temporary obeys for the same reason a
    /// `let` does). A type that destroys nothing is not lifted at all.
    fn lift_resource_temporary(
        &mut self,
        type_id: TypeId,
        node: js::Node<'src>,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        if !teardown::drops_nontrivially(self.program, type_id) {
            return node;
        }
        let name = self.ng.next_name();
        block.push(js::Node::ConstVariable(js::Variable {
            name: name.clone(),
            value: Box::new(node),
        }));
        self.pending_temporaries.push(PendingTemporary {
            at: block.len() - 1,
            name: name.clone(),
            type_id,
        });
        js::Node::Local(name)
    }

    /// Close every temporary lifted since `mark`, innermost first, by wrapping
    /// everything after its `const` in a `try` whose `finally` destroys it.
    ///
    /// Popping in reverse is what gives §7.1's reverse construction order among
    /// the temporaries of one statement, and it nests them correctly: the last
    /// one born is the innermost `try` and the first one destroyed. Every exit
    /// — a throw mid-statement included (P8) — leaves through the `finally`.
    ///
    /// An entry whose `const` did not land in THIS list belongs to an emitter
    /// further out and is left for it.
    fn close_temporaries(&mut self, mark: usize, base: usize, block: &mut Vec<js::Node<'src>>) {
        if self.pending_temporaries.len() <= mark {
            return;
        }
        self.hoist_declaration_out_of(mark, base, block);
        while self.pending_temporaries.len() > mark {
            let Some(pending) = self.pending_temporaries.pop() else {
                return;
            };
            if pending.at < base || pending.at >= block.len() {
                continue;
            }
            let tail = block.split_off(pending.at + 1);
            let value = js::Node::Local(pending.name);
            match self.resource_drop_of(pending.type_id, value) {
                Some(drop) => block.push(js::Node::Try(tail, vec![drop])),
                None => block.extend(tail),
            }
        }
    }

    /// Wraps a call in `await` when its target is async (the implicit await), so
    /// the value flows as the resolved `T` rather than a promise.
    fn maybe_await(&self, target_id: Id, node: js::Node<'src>) -> js::Node<'src> {
        // `async_values`: a call through an `async || T`-typed parameter or
        // binding awaits like a direct async call (J2).
        if self.program.async_functions.contains(&target_id)
            || self.program.async_values.contains(&target_id)
        {
            js::Node::Await(Box::new(node))
        } else {
            node
        }
    }

    /// H9 (proposal/mut-parameters.md): the body-entry statements realizing
    /// `mut x = x'` — `x = __clone(x)` for an aggregate `mut` parameter
    /// (rule 1's copy), `x = [x]` for a scalar one some view roots in (the
    /// boxed cell its `(base, key)` views write through). Run before
    /// anything else in the body, including tuple-parameter destructures
    /// and resource teardown wrapping.
    fn parameter_entry_preludes(&mut self, parameter_ids: &[Id]) -> Vec<js::Node<'src>> {
        parameter_ids
            .iter()
            .filter_map(|parameter_id| {
                let name = self.ng.name_for(*parameter_id);
                // A boxed parameter is a scalar at this instance (a generic
                // `mut x: T` can be both recorded and boxed), and a scalar's
                // copy is itself: the cell is what it owes.
                if self.local_is_boxed(*parameter_id) {
                    Some(js::Node::Assignment(
                        Box::new(js::Node::Local(name.clone())),
                        Box::new(js::Node::Array(vec![js::Node::Local(name)])),
                    ))
                } else if self.program.parameter_entry_clones.contains(parameter_id) {
                    self.used_helpers.insert("__clone");
                    Some(js::Node::Assignment(
                        Box::new(js::Node::Local(name.clone())),
                        Box::new(js::Node::Call(
                            Box::new(js::Node::Local("__clone".to_string())),
                            vec![js::Node::Local(name)],
                        )),
                    ))
                } else if self.is_door_key(*parameter_id) && self.subscripts_through(*parameter_id)
                {
                    // B711 S2b: a door's key, resolved once
                    // ([`Self::door_key_step`]).
                    self.used_helpers.insert("__key_step");
                    Some(js::Node::ConstVariable(js::Variable {
                        name: format!("{name}$step"),
                        value: Box::new(js::Node::Call(
                            Box::new(js::Node::Local("__key_step".to_string())),
                            vec![js::Node::Local(name)],
                        )),
                    }))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Rule 1 (value semantics): wrap a value in `__clone(...)` when the analyzer
    /// marked this binding, assignment, or STORE as copying an aggregate place
    /// that would otherwise alias its source. `__clone` (not `structuredClone`)
    /// so a value holding closures can be copied.
    fn maybe_clone(&mut self, value_id: Id, node: js::Node<'src>) -> js::Node<'src> {
        // B571: an ascription's copy is decided at its VALUE (the analyzer's
        // `peel_ascriptions`), where its coercion is keyed too.
        let mut value_id = value_id;
        while self.program.has_ascriptions
            && let Some(Expr::Ascribe(inner)) = self.program.entity_map.get(&value_id)
        {
            value_id = *inner;
        }
        // M90: a read-only `let` of a stable place shares it — nothing can
        // write either side while the binding lives, and it never leaves the
        // frame (`Analyzer::compute_shared_place_lets`).
        if self.program.shared_place_inits.contains(&value_id) {
            return node;
        }
        if self.copy_applies(self.program.clone_sites.get(&value_id)) {
            self.used_helpers.insert("__clone");
            js::Node::Call(Box::new(js::Node::Local("__clone".to_string())), vec![node])
        } else {
            node
        }
    }

    /// Whether a recorded copy decision fires AT THIS EMISSION. A value whose
    /// type no instantiation can change always copies; a generic-dependent one
    /// is re-decided here, per monomorphization — `__clone` is identity on
    /// scalars and correct on aggregates, but on a RESOURCE it mints a second
    /// owner (divergent state, a second destructor run), and R11
    /// (`docs/spec/memory.md`) requires `Option::unwrap(self): T` to pass with
    /// no copies. A constraint this instance leaves unbound keeps the
    /// conservative copy.
    fn copy_applies(&self, decision: Option<&CopyDecision>) -> bool {
        match decision {
            None => false,
            Some(CopyDecision::Always) => true,
            Some(CopyDecision::UnlessResource(constraint_ids)) => {
                !constraint_ids.iter().any(|constraint_id| {
                    self.current_substitution
                        .get(constraint_id)
                        .map(|bound| self.resolve_type_id(*bound))
                        .is_some_and(|bound| self.program.resource_types.contains(&bound))
                })
            }
        }
    }

    /// §4's TRAIT path for a region: `s₁.and_then(|x₁| … sₙ.map(|xₙ| body))`
    /// — the user-`Lift` chain lowering, nested. Each split becomes a call on
    /// its own receiver with the rest of the region as a closure, so
    /// short-circuiting and laziness are the container's own `and_then`, not
    /// a tag branch; a hoisted eval binds where it sits, inside the enclosing
    /// continuation, which is what keeps effects in source order.
    ///
    /// Returns the region's value directly — unlike the std form there is no
    /// result temp to assign into.
    fn emit_lift_region_trait_steps(
        &mut self,
        steps: &[(Id, Id, bool)],
        body_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let Some(((step_id, binder_id, is_split), rest)) = steps.split_first() else {
            // The bottom: the body computes on the aliased elements. No
            // rewrap — the innermost `map` (or `and_then`, when the body
            // yields the container) does that.
            return self.walk_entity(body_id, block).unwrap_or(js::Node::Void);
        };
        let value = self.walk_entity(*step_id, block).unwrap_or(js::Node::Void);
        if !is_split {
            let step_name = self.ng.next_name();
            block.push(js::Node::ConstVariable(js::Variable {
                name: step_name.clone(),
                value: Box::new(value),
            }));
            self.is_bindings
                .insert(*binder_id, js::Node::Local(step_name));
            return self.emit_lift_region_trait_steps(rest, body_id, block);
        }
        // The analyzer records one dispatch per split, under its binder id.
        let Some(LiftDispatch::Trait {
            member_id,
            impl_subject,
            subject_type_id,
            own_generic_value,
        }) = self.program.lift_dispatch.get(binder_id).cloned()
        else {
            return js::Node::Void;
        };
        let dispatch = self.dispatch_to_member(
            member_id,
            impl_subject,
            subject_type_id,
            &[own_generic_value],
        );
        let Dispatch::Call(member_name, _) = dispatch else {
            // A Lift impl's members are ordinary vilan methods.
            return js::Node::Void;
        };
        let parameter = self.ng.next_name();
        self.is_bindings
            .insert(*binder_id, js::Node::Local(parameter.clone()));
        let mut closure_body = Vec::new();
        let continuation = self.emit_lift_region_trait_steps(rest, body_id, &mut closure_body);
        closure_body.push(js::Node::Return(Box::new(continuation)));
        js::Node::Call(
            Box::new(js::Node::Local(member_name)),
            vec![
                value,
                js::Node::Closure(js::Closure {
                    parameters: vec![js::Parameter { name: parameter }],
                    body: closure_body,
                    is_async: false,
                    origin: None,
                }),
            ],
        )
    }

    /// One step of an expression-lifting region, then the rest nested inside
    /// its good branch (a split) or plainly after it (an eval) —
    /// `expression-lifting.md` §4's std lowering. The recursion bottoms out by
    /// assigning the (map-wrapped or flattened) body to the result temp.
    fn emit_lift_region_steps(
        &mut self,
        region_id: Id,
        steps: &[(Id, Id, bool)],
        body_id: Id,
        result_name: &str,
        block: &mut Vec<js::Node<'src>>,
    ) {
        let Some(((step_id, binder_id, is_split), rest)) = steps.split_first() else {
            let value = self.walk_entity(body_id, block).unwrap_or(js::Node::Void);
            let wrapped = match self.program.lift_dispatch.get(&region_id) {
                Some(LiftDispatch::Std { flatten: true, .. }) | None => value,
                Some(LiftDispatch::Std {
                    flatten: false,
                    enum_id,
                }) => self.variant_value(*enum_id, 0, vec![value]),
                // A trait-path region never reaches the std emitter — the
                // `Expr::LiftRegion` arm routes it to
                // `emit_lift_region_trait_steps` before this runs.
                Some(LiftDispatch::Trait { .. } | LiftDispatch::TraitRegion) => unreachable!(),
            };
            block.push(js::Node::Assignment(
                Box::new(js::Node::Local(result_name.to_string())),
                Box::new(wrapped),
            ));
            return;
        };
        let value = self.walk_entity(*step_id, block).unwrap_or(js::Node::Void);
        let step_name = self.ng.next_name();
        block.push(js::Node::ConstVariable(js::Variable {
            name: step_name.clone(),
            value: Box::new(value),
        }));
        if !is_split {
            self.is_bindings
                .insert(*binder_id, js::Node::Local(step_name));
            self.emit_lift_region_steps(region_id, rest, body_id, result_name, block);
            return;
        }
        self.is_bindings.insert(
            *binder_id,
            js::Node::PropertyIndex(
                Box::new(js::Node::Local(step_name.clone())),
                Box::new(js::Node::Number("1".to_string(), None)),
            ),
        );
        let bad_body = vec![js::Node::Assignment(
            Box::new(js::Node::Local(result_name.to_string())),
            Box::new(js::Node::Local(step_name.clone())),
        )];
        let mut good_body = Vec::new();
        self.emit_lift_region_steps(region_id, rest, body_id, result_name, &mut good_body);
        block.push(js::Node::If(js::IfBranch::If(
            Box::new(js::Node::Binary(
                BinaryOp::Eq,
                Box::new(js::Node::PropertyIndex(
                    Box::new(js::Node::Local(step_name)),
                    Box::new(js::Node::Number("0".to_string(), None)),
                )),
                Box::new(js::Node::Number("1".to_string(), None)),
            )),
            bad_body,
            Some(Box::new(js::IfBranch::Else(good_body))),
        )));
    }

    /// An assignment statement, after its compound subscripts are hoisted
    /// (`hoist_compound_target`): the overwritten value's drop (R2), the new
    /// value, and the write in whichever form the target place needs.
    fn walk_assignment(
        &mut self,
        id: Id,
        target_id: Id,
        value_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Option<js::Node<'src>> {
        // R2 (destruction.md §5): assigning onto a place that still holds
        // a resource drops the OLD value first, then moves the new one in.
        // The analyzer flagged the assignment and resolved the overwritten
        // value's type; three target shapes reach here and each names the
        // same storage the write is about to clobber — a resource `Local`,
        // (B94) the synthetic `Dereference` of a writable view, whose
        // pointee is the caller's value, and (B99) a COMPONENT projection,
        // whose read is the drop's operand. The drop reads that storage
        // before the write clobbers it — and, on the view path, before
        // `__replace` truncates the payload out from under it (B89) — so
        // the target place is read HERE, in source order, ahead of the
        // new value's own effects.
        let overwrite_drop = match self.program.overwrite_drops.get(&id) {
            Some(&type_id) => {
                let target = target_id;
                let overwritten = match self.program.entity_map.get(&target) {
                    Some(Expr::Local(binding)) => Some(js::Node::Local(self.ng.name_for(*binding))),
                    Some(Expr::Dereference(operand)) => {
                        let operand = *operand;
                        self.walk_entity(operand, block)
                    }
                    Some(Expr::Field(_, _, _) | Expr::TupleIndex(_, _, _) | Expr::Index(_, _)) => {
                        self.walk_entity(target, block)
                    }
                    _ => None,
                };
                overwritten.and_then(|overwritten| self.resource_drop_of(type_id, overwritten))
            }
            None => None,
        };
        // B151: the new value is computed BEFORE the old one is
        // destroyed. Emitting the drop first left a window between the
        // destructor and the write that a throwing right-hand side
        // escaped through, and the scope-end `finally` then walked over
        // the corpse — a double `close()` on the JS backend and a double
        // free on a native one. R2's sentence survives the move: it
        // promises the old value drops before the new one is MOVED IN,
        // and the drop still sits between the two.
        let mut evaluated: Vec<js::Node<'src>> = Vec::new();
        let value = self
            .walk_entity(value_id, &mut evaluated)
            .unwrap_or(js::Node::Void);
        let value = self.maybe_clone(value_id, value);
        let value = match overwrite_drop {
            None => {
                block.append(&mut evaluated);
                value
            }
            // An INERT right-hand side — a tree of literals and reads of
            // locals, needing no prelude — can neither throw nor observe
            // the destructor, so the two orders are indistinguishable and
            // the drop stays where it was. This is what keeps every
            // existing R2 golden byte-identical: the corpus writes
            // constructor literals.
            Some(drop) if evaluated.is_empty() && Self::node_is_inert(&value) => {
                block.push(drop);
                value
            }
            Some(drop) => {
                block.append(&mut evaluated);
                let name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: name.clone(),
                    value: Box::new(value),
                }));
                block.push(drop);
                js::Node::Local(name)
            }
        };
        // B538: a tuple target a JS destructuring pattern cannot spell —
        // an element (`(list[0], x) = ..`, whose read is `__at`), a
        // nested tuple (`((x, y), z)`), or a tuple-typed element (`(p,
        // z)`, a reslice) — is the value in a temporary and one
        // ordinary write per leaf, at the leaf's flat offset. A tuple
        // of plain places keeps the destructuring it always had.
        if let Some(Expr::Tuple(_)) = self.program.entity_map.get(&target_id)
            && !self.tuple_target_destructures(target_id)
        {
            let temporary = self.ng.next_name();
            block.push(js::Node::ConstVariable(js::Variable {
                name: temporary.clone(),
                value: Box::new(value),
            }));
            self.assign_tuple_target_leaves(target_id, &js::Node::Local(temporary), 0, block);
            return None;
        }
        // Writing a *whole value* through a view. A `Shared` write is a
        // single-slot view (`cell.v`): rebind the slot, so every handle to
        // the cell sees the new value (`cell.v = value`). An ordinary
        // aggregate view REPLACES the pointee's contents in place
        // (`__replace`), so the target and its aliases update rather than
        // rebinding a local.
        // A primitive view's `*c` is a `[0]` slot write — the normal path.
        if let Some(Expr::Dereference(operand)) = self.program.entity_map.get(&target_id) {
            if self.is_shared_write(*operand) {
                // Take the `v` slot directly rather than walking the
                // call: a SCALAR pointee now lowers the call to the
                // `(base, key)` pair, and assigning to the pair would
                // write the pair, not the cell.
                let operand = *operand;
                let slot = self
                    .shared_write_slot(operand, block)
                    .or_else(|| self.walk_entity(operand, block))
                    .unwrap_or(js::Node::Void);
                return Some(js::Node::Assignment(Box::new(slot), Box::new(value)));
            }
            if !self.derefs_scalar_view(*operand) {
                // `Object.assign` was the write for years and is a MERGE:
                // it copies the value's slots over the pointee's and
                // leaves any TRAILING slot the value does not reach
                // standing (backlog B89). Every aggregate whose width can
                // shrink is wrong under it — an enum reassigned to a
                // shorter variant keeps the old payload in the tail
                // (unreachable through the enum's API, but present), and a
                // `&mut List<T>` written with a shorter list keeps its old
                // elements outright (`len` still counts them). The write
                // means REPLACE, so it emits replace.
                let base = self.walk_entity(*operand, block).unwrap_or(js::Node::Void);
                self.used_helpers.insert("__replace");
                return Some(js::Node::Call(
                    Box::new(js::Node::Local("__replace".to_string())),
                    vec![base, value],
                ));
            }
        }
        // `pair.0 = v` on a multi-slot (tuple-typed) element: write
        // each slot of the region from the value (evaluated once).
        // Statically-known width keeps this plain slot assignments —
        // the const-eval interpreter runs them like any other write.
        if let Some(&Expr::TupleIndex(subject_id, baked_offset, baked_width)) =
            self.program.entity_map.get(&target_id)
            && let (offset, width) = self.tuple_index_slot(target_id, (baked_offset, baked_width))
            && width > 1
        {
            let subject = self
                .walk_entity(subject_id, block)
                .unwrap_or(js::Node::Void);
            let value_name = self.ng.next_name();
            block.push(js::Node::ConstVariable(js::Variable {
                name: value_name.clone(),
                value: Box::new(value),
            }));
            for slot in 0..width {
                block.push(js::Node::Assignment(
                    Box::new(js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number((offset + slot).to_string(), None)),
                    )),
                    Box::new(js::Node::PropertyIndex(
                        Box::new(js::Node::Local(value_name.clone())),
                        Box::new(js::Node::Number(slot.to_string(), None)),
                    )),
                ));
            }
            return None;
        }
        // `list[i] = v` — the checked write (`__at_put`): writing never
        // creates a slot (growth is `push`), so an out-of-bounds write
        // panics. The read side is `__at`; an assignment target can't
        // be a call, so the write gets its own helper.
        if let Some(&Expr::Index(subject_id, index_id)) = self.program.entity_map.get(&target_id)
            && self.program.key_subscripts.contains(&target_id)
        {
            return Some(self.key_subscript_write(subject_id, index_id, value, block));
        }
        if let Some(&Expr::Index(subject_id, index_id)) = self.program.entity_map.get(&target_id) {
            let subject = self
                .walk_entity(subject_id, block)
                .unwrap_or(js::Node::Void);
            let index = self.walk_entity(index_id, block).unwrap_or(js::Node::Void);
            let location = self.subscript_location(target_id, block);
            self.used_helpers.insert("__at_put");
            return Some(js::Node::Call(
                Box::new(js::Node::Local("__at_put".to_string())),
                vec![subject, index, value, location],
            ));
        }
        let target = self.walk_entity(target_id, block).unwrap_or(js::Node::Void);
        Some(js::Node::Assignment(Box::new(target), Box::new(value)))
    }

    /// The compound-assignment subscript hoist (B105). `x[i] op= v` desugars to
    /// `x[i] = x[i] op v`, and the two `x[i]`s are two independent walks of the
    /// same source place — so every effectful subscript in the target ran TWICE
    /// (`ys[bump()] += 1` emitted `__at_put(ys, bump(), __at(ys, bump()) + 1)`).
    /// Each is evaluated ONCE into a temp declared ahead of the statement, and
    /// both occurrences name the temp.
    ///
    /// The compound-ness comes from the analyzer's own record rather than from
    /// the shape: `ys[f()] = ys[g()] + 1` has the same shape and two genuinely
    /// different subscripts.
    ///
    /// Answers the ids it entered in `hoisted_values`: the temps belong to this
    /// one statement, and the caller takes them out again once it is written
    /// (B713).
    #[must_use]
    fn hoist_compound_target(
        &mut self,
        target_id: Id,
        value_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Vec<Id> {
        // The re-read is the synthesized left operand of the desugared binary. An
        // OVERLOADED operator keeps this shape — its dispatch is a side map
        // (`binary_op_dispatch`), not a different expression — and a VIEW target
        // wraps both halves alike in R5's synthetic `Dereference`, under which the
        // analyzer's mark sits.
        let mut hoisted = Vec::new();
        let Some(&Expr::Binary(_, left_id, _)) = self.program.entity_map.get(&value_id) else {
            return hoisted;
        };
        let reread_id = match self.program.entity_map.get(&left_id) {
            Some(&Expr::Dereference(operand)) => operand,
            _ => left_id,
        };
        if !self.program.compound_rereads.contains(&reread_id) {
            return hoisted;
        }
        self.hoist_compound_place(target_id, reread_id, &mut hoisted, block);
        hoisted
    }

    /// The two place spines in lockstep — they are the same source place walked
    /// twice, so they match node for node, and pairing them is what lets the
    /// re-read name the write's temp.
    ///
    /// Descends to the ROOT first, so the temps land in source order (`grid[f()][g()]`
    /// evaluates `f()` before `g()`), which is also the order the un-hoisted
    /// emission ran them in — a JS call evaluates its arguments left to right, and
    /// the subscript is `__at_put`'s second argument while the read is its third.
    /// Nothing but the duplication changes.
    ///
    /// A **pure** subscript is deliberately left alone: evaluating `i` twice is
    /// not an observable difference, and a temp for it would churn goldens with
    /// nothing to show for it.
    fn hoist_compound_place(
        &mut self,
        target_id: Id,
        reread_id: Id,
        hoisted: &mut Vec<Id>,
        block: &mut Vec<js::Node<'src>>,
    ) {
        let matched = match (
            self.program.entity_map.get(&target_id),
            self.program.entity_map.get(&reread_id),
        ) {
            (
                Some(&Expr::Index(target_subject, target_index)),
                Some(&Expr::Index(reread_subject, reread_index)),
            ) => Some((
                target_subject,
                reread_subject,
                Some((target_index, reread_index)),
            )),
            (
                Some(&Expr::Field(target_subject, _, _)),
                Some(&Expr::Field(reread_subject, _, _)),
            )
            | (
                Some(&Expr::TupleIndex(target_subject, _, _)),
                Some(&Expr::TupleIndex(reread_subject, _, _)),
            )
            | (
                Some(&Expr::Dereference(target_subject)),
                Some(&Expr::Dereference(reread_subject)),
            ) => Some((target_subject, reread_subject, None)),
            _ => None,
        };
        let Some((target_subject, reread_subject, index)) = matched else {
            return;
        };
        self.hoist_compound_place(target_subject, reread_subject, hoisted, block);
        if let Some((target_index, reread_index)) = index
            && self.expr_has_side_effects(target_index)
        {
            let value = self
                .walk_entity(target_index, block)
                .unwrap_or(js::Node::Void);
            let name = self.ng.next_name();
            block.push(js::Node::ConstVariable(js::Variable {
                name: name.clone(),
                value: Box::new(value),
            }));
            let temp = js::Node::Local(name);
            self.hoisted_values.insert(target_index, temp.clone());
            self.hoisted_values.insert(reread_index, temp);
            hoisted.extend([target_index, reread_index]);
        }
    }

    /// Whether an expression may have a side effect — a call, an `await`, or an
    /// assignment, or anything containing one. An unused `let` binding can be
    /// dropped only if its initializer is side-effect-free; a side-effecting one
    /// (e.g. a call that mutates through `&mut self`) must still run.
    ///
    /// **The match is EXHAUSTIVE, deliberately (B377).** It was written with a
    /// `_ => false` catch-all, and the arms it happened to list were the
    /// *value* shapes — so every COMPOUND shape that is really a statement
    /// form (a block, an `if`, a `match`, a loop, a `ret`) answered "pure" and
    /// an unused binding over one was dropped whole, statements and side
    /// effects with it: `(value in values => { note(1); value })` emitted
    /// nothing at all while `(value in values => note(1))` emitted the `.map`.
    /// The default on an unknown shape must be "may have effects", and the only
    /// way to keep that true as `Expr` grows is to force a new variant through
    /// this list — so add the variant's arm rather than a catch-all.
    fn expr_has_side_effects(&self, expr_id: Id) -> bool {
        let Some(entity) = self.program.entity_map.get(&expr_id) else {
            return false;
        };
        match entity {
            Expr::Call(_) | Expr::Await(_) | Expr::Assignment(_, _) => true,
            // An `async { .. }` block is an *invoked* async arrow — it starts
            // executing its body immediately, so it is effectful even when its
            // promise is discarded (`let _ = async { pump loop }`).
            Expr::Async(_) => true,
            Expr::Binary(_, lhs, rhs) => {
                self.expr_has_side_effects(*lhs) || self.expr_has_side_effects(*rhs)
            }
            Expr::Unary(_, operand)
            | Expr::Reference(operand, _)
            | Expr::Dereference(operand)
            | Expr::Ascribe(operand)
            | Expr::Is(operand, _)
            | Expr::Destructure(operand, _) => self.expr_has_side_effects(*operand),
            Expr::Field(subject, _, _)
            | Expr::TupleIndex(subject, _, _)
            | Expr::ArrayLen(subject, _) => self.expr_has_side_effects(*subject),
            // `[value; n]` evaluates its value expression once.
            Expr::Repeat(value, _) => self.expr_has_side_effects(*value),
            // A lift region runs its steps and (conditionally) its body.
            Expr::LiftRegion(steps, body_id) => {
                steps
                    .iter()
                    .any(|(step_id, _, _)| self.expr_has_side_effects(*step_id))
                    || self.expr_has_side_effects(*body_id)
            }
            // `a?.b.c` — the subject always runs, the continuation runs when the
            // subject carries a value.
            Expr::Lift(subject, _, continuation) => {
                self.expr_has_side_effects(*subject) || self.expr_has_side_effects(*continuation)
            }
            // B711 S3b: a key literal evaluates its value steps' operands.
            Expr::Key(steps) => crate::analyzer::key_operands(steps)
                .any(|operand| self.expr_has_side_effects(operand)),
            // A key subscript (B711) cannot fail: it is as pure as its operands.
            Expr::Index(subject, index) if self.program.key_subscripts.contains(&expr_id) => {
                self.expr_has_side_effects(*subject) || self.expr_has_side_effects(*index)
            }
            // A checked subscript can panic, so an indexing expression is
            // effectful in itself: dropping it would drop its bounds check.
            Expr::Index(_, _) => true,
            // Control leaving the expression is itself the effect: dropping a
            // `ret`, a `jump` or a `?` short-circuit changes where the program
            // goes, not just what it computes.
            Expr::FunctionReturn(_) | Expr::Jump(_) | Expr::TryAssert(_) => true,
            // A loop is a statement form: it may not terminate, and "pure body"
            // does not make an endless `for { .. }` droppable.
            Expr::For(..) | Expr::ForEach(..) => true,
            Expr::List(ids) | Expr::Tuple(ids) => {
                ids.iter().any(|id| self.expr_has_side_effects(*id))
            }
            Expr::StructInitializer(_, fields) => {
                fields.values().any(|id| self.expr_has_side_effects(*id))
            }
            // A comprehension runs its body per element (`combine` subscribes each
            // source this way), so it inherits the body's side effects — and its
            // SOURCE is evaluated once whatever the body does.
            Expr::TupleComprehension(bindings, body_id) => {
                bindings
                    .iter()
                    .any(|(_, source_id)| self.expr_has_side_effects(*source_id))
                    || self.expr_has_side_effects(*body_id)
            }
            // The compound shapes B377 was: a block runs its statements, an
            // `if`/`match` runs the subject plus whichever continuation fires.
            Expr::Block((statements, tail)) => {
                statements.iter().any(|id| self.expr_has_side_effects(*id))
                    || self.expr_has_side_effects(*tail)
            }
            Expr::If(branch) => self.if_branch_has_side_effects(branch),
            Expr::Match(subject, legs) => {
                self.expr_has_side_effects(*subject)
                    || legs.iter().any(|leg| {
                        leg.guard
                            .is_some_and(|guard| self.expr_has_side_effects(guard))
                            || self.expr_has_side_effects(leg.body)
                    })
            }
            // A `let` inside a block: the declaration itself does nothing, its
            // initializer may.
            Expr::Variable(id) => self
                .program
                .variables
                .get(id)
                .and_then(|variable| variable.initial)
                .is_some_and(|value_id| self.expr_has_side_effects(value_id)),
            // Pure: literals and names, a closure that is defined and not called,
            // and the declaration forms, which emit nothing here at all.
            Expr::Bool(_)
            | Expr::Closure(_)
            | Expr::Enum(_)
            | Expr::EnumVariant(_, _)
            | Expr::Error
            | Expr::ExternalFunction(_)
            | Expr::Function(_)
            | Expr::Generic(_)
            | Expr::Impl(_)
            | Expr::LiftBinder
            | Expr::Local(_)
            | Expr::Macro
            | Expr::Module(_)
            | Expr::MultilineString(_)
            | Expr::CallerLocation(_)
            | Expr::Null
            | Expr::Number(_, _, _)
            | Expr::LengthValue(_)
            | Expr::Parameter(_)
            | Expr::String(_)
            | Expr::Struct(_)
            | Expr::Trait(_)
            | Expr::Void => false,
        }
    }

    /// The `if`/`else if`/`else` half of [`Self::expr_has_side_effects`]: a
    /// condition always runs, and any branch's body may.
    fn if_branch_has_side_effects(&self, branch: &ExprIfBranch) -> bool {
        match branch {
            ExprIfBranch::If(condition, (statements, tail), otherwise) => {
                self.expr_has_side_effects(*condition)
                    || statements.iter().any(|id| self.expr_has_side_effects(*id))
                    || self.expr_has_side_effects(*tail)
                    || otherwise
                        .as_ref()
                        .is_some_and(|next| self.if_branch_has_side_effects(next))
            }
            ExprIfBranch::Else((statements, tail)) => {
                statements.iter().any(|id| self.expr_has_side_effects(*id))
                    || self.expr_has_side_effects(*tail)
            }
        }
    }

    /// Whether a deref operand is a scalar `(base, key)` view — so `*operand`
    /// reads or writes `operand[0][operand[1]]`. True for a scalar-view binding /
    /// parameter, or `&place` of a scalar place directly.
    fn derefs_scalar_view(&self, operand: Id) -> bool {
        match self.program.entity_map.get(&operand) {
            Some(Expr::Reference(place, _)) => self.emits_scalar_view_ref(operand, *place),
            _ => self.emits_scalar_view_pair(operand),
        }
    }

    /// Whether an expression's own emission IS a scalar `(base, key)` pair — a
    /// scalar view binding / parameter, or a call returning a scalar view.
    ///
    /// Deliberately not the `&place` case, which `derefs_scalar_view` adds for
    /// its own question: at B108's return seam a `&place` leaf emits the PLACE
    /// READ, not a pair (the `Expr::Reference` arm decides that with the seam in
    /// hand), so asking "is this already a pair" must say no about it.
    fn emits_scalar_view_pair(&self, id: Id) -> bool {
        match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) => self.binding_holds_a_scalar_view_pair(*binding),
            // `*obj.slot()` — a `borrows` call returning a scalar view. A
            // scalar `Shared::write()` is one too: it lowers to the `(base,
            // key)` pair, and the analyzer cannot classify it (the pointee is
            // generic until this monomorphization).
            Some(Expr::Call(call_id)) => {
                self.program.scalar_view_calls.contains(&id)
                    || self.call_is_scalar_shared_write(id)
                    || self.call_is_scalar_option_view(id)
                    || self.view_call_is_scalar(*call_id)
            }
            // B514: a value `if`/`match`/block evaluates to whatever its tail
            // leaves emit, so it IS a pair when they are — `*if c { &a } else {
            // &b }` over a scalar binds the chosen `[base, key]` and must read
            // through it like `*v` does. Each leaf is asked the full question
            // (a `&place` leaf included): under a value conditional a `&place`
            // emits its pair, since B108's return seam collects its leaves from
            // the RETURNED expression and never from beneath a `*`.
            Some(Expr::If(..) | Expr::Match(..) | Expr::Block(..)) => {
                let mut leaves = Vec::new();
                self.collect_value_tail_leaves(id, &mut leaves);
                leaves.iter().any(|leaf| self.derefs_scalar_view(*leaf))
            }
            _ => false,
        }
    }

    /// B577: `node`, the emission of `id`, with its payload READ OUT when `id`
    /// is a call handing back a scalar view inside an enum variant (`fun
    /// at(&self, i: usize): Option<&str> { .. Some(&self.items[i]) .. }`) and
    /// stands anywhere but as the subject of a `match` that captures it.
    ///
    /// The payload is the view's `(base, key)` pair, and the one consumer that
    /// knows it is the leg capture of a `match` over the call itself
    /// (`wrapped_view_captures`, whose `*v` reads through the pair and whose
    /// `v = ..` writes through it). Everywhere else the option is a value of
    /// the POINTEE's type — a generic over it (`unwrap_or`, `map`, `is_some`)
    /// is monomorphised at `Option<str>`, a parameter typed `Option<&str>`
    /// matches its own captures as copies, an `is` capture is a copy — so the
    /// pair was handed back as the `T` (`shelf.at(1).unwrap_or("none")`
    /// printed `[ [ 'first', 'second' ], 1 ]`). None of those positions can
    /// write through the view (the analyzer refuses a write to such a copy), so
    /// reading it where the option is consumed is rule 1's copy taken at the
    /// only moment the view is read — the native backend's F99 `.cloned()`.
    fn read_out_a_payload_view(&mut self, id: Id, node: js::Node<'src>) -> js::Node<'src> {
        if self.payload_view_subject == Some(id) {
            return node;
        }
        let variants = self.payload_view_variants(id);
        if variants.is_empty() || node.is_divergent() {
            return node;
        }
        self.payload_view_read(node, &variants)
    }

    /// `__payload_view_read(value, variant)` per variant carrying the pair.
    fn payload_view_read(&mut self, value: js::Node<'src>, variants: &[usize]) -> js::Node<'src> {
        self.used_helpers.insert("__payload_view_read");
        variants.iter().fold(value, |value, variant| {
            js::Node::Call(
                Box::new(js::Node::Local("__payload_view_read".to_string())),
                vec![value, js::Node::Number(variant.to_string(), None)],
            )
        })
    }

    /// Whether a `match` leg over a subject that KEPT its payload view (the
    /// `variants` carrying the pair) reads the payload as a VALUE: a literal or
    /// any other refutable sub-pattern of a carrying variant, or a binding of
    /// the whole option. A tag test (`None`, `Some(_)`) reads no payload, and
    /// the view-capturing leg wants the pair.
    fn pattern_reads_a_kept_payload(&self, pattern: &ExprPattern, variants: &[usize]) -> bool {
        if variants.is_empty() || self.captures_a_wrapped_scalar_view(pattern) {
            return false;
        }
        match pattern {
            ExprPattern::Wildcard => false,
            ExprPattern::Variant(_, variant, payload) => {
                variants.contains(variant)
                    && payload
                        .iter()
                        .any(|sub_pattern| !matches!(sub_pattern, ExprPattern::Wildcard))
            }
            _ => true,
        }
    }

    /// Whether a `match` leg's pattern is `V(let v)` binding a wrapped SCALAR
    /// view — the capture `wrapped_view_captures` makes a pair holder.
    fn captures_a_wrapped_scalar_view(&self, pattern: &ExprPattern) -> bool {
        matches!(
            pattern,
            ExprPattern::Variant(_, _, payload)
                if matches!(
                    payload.as_slice(),
                    [ExprPattern::Binding(capture)]
                        if self.program.primitive_views.contains(capture)
                )
        )
    }

    /// B577: the variants whose single payload the callee of the call `id`
    /// hands back as a scalar view's `(base, key)` pair — a `borrows`
    /// function (not itself returning a bare view) one of whose TAIL leaves is
    /// a variant built over `&place` of a scalar place — the analyzer's
    /// `function_returns_wrapped_view` (a `ret` of one is refused as an
    /// escape). Empty for every other expression.
    ///
    /// The payload's representation is the analyzer's verdict
    /// (`fixed_view_refs`: a wrapped view's payload is never re-decided per
    /// instance), so the answer is the callee's alone and memoized by it.
    fn payload_view_variants(&mut self, id: Id) -> Vec<usize> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&id) else {
            return Vec::new();
        };
        let Some(Expr::Local(target)) = self
            .program
            .function_calls
            .get(call_id)
            .and_then(|function_call| self.program.entity_map.get(&function_call.subject_id))
        else {
            return Vec::new();
        };
        let target = *target;
        let Some(function) = self.program.functions.get(&target) else {
            return Vec::new();
        };
        if !function.has_body
            || function.borrows.is_empty()
            || function.returns_view
            || function.returns_mut_view
        {
            return Vec::new();
        }
        if let Some(variants) = self.payload_view_variants_memo.get(&target) {
            return variants.clone();
        }
        let mut leaves = Vec::new();
        self.collect_value_tail_leaves(function.body.1, &mut leaves);
        let mut variants = Vec::new();
        for leaf in leaves {
            if let Some(variant) = self.scalar_view_variant(leaf)
                && !variants.contains(&variant)
            {
                variants.push(variant);
            }
        }
        self.payload_view_variants_memo
            .insert(target, variants.clone());
        variants
    }

    /// The variant index of `leaf` when it is a variant construction over a
    /// single `&place`/`&mut place` that emits a scalar `(base, key)` pair.
    fn scalar_view_variant(&self, leaf: Id) -> Option<usize> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&leaf) else {
            return None;
        };
        let function_call = self.program.function_calls.get(call_id)?;
        let Some(Expr::Local(constructor)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return None;
        };
        let Some(Expr::EnumVariant(_, variant)) = self.program.entity_map.get(constructor) else {
            return None;
        };
        let [argument] = function_call.argument_ids.as_slice() else {
            return None;
        };
        match self.program.entity_map.get(argument) {
            Some(Expr::Reference(operand, _))
                if self.emits_scalar_view_ref(*argument, *operand)
                    && !self.program.return_view_reads.contains(argument) =>
            {
                Some(*variant)
            }
            _ => None,
        }
    }

    /// The tail leaves a value expression evaluates to: an `if`, a `match` and
    /// a block contribute each branch's tail, anything else is itself — the
    /// analyzer's `collect_tail_leaves`, asked at emission.
    fn collect_value_tail_leaves(&self, id: Id, leaves: &mut Vec<Id>) {
        match self.program.entity_map.get(&id) {
            Some(Expr::If(branch)) => {
                let mut branch = branch;
                loop {
                    match branch {
                        ExprIfBranch::If(_, (_, tail), else_branch) => {
                            self.collect_value_tail_leaves(*tail, leaves);
                            match else_branch {
                                Some(else_branch) => branch = else_branch,
                                None => break,
                            }
                        }
                        ExprIfBranch::Else((_, tail)) => {
                            self.collect_value_tail_leaves(*tail, leaves);
                            break;
                        }
                    }
                }
            }
            Some(Expr::Match(_, legs)) => {
                for leg in legs {
                    self.collect_value_tail_leaves(leg.body, leaves);
                }
            }
            Some(Expr::Block((_, tail))) => self.collect_value_tail_leaves(*tail, leaves),
            _ => leaves.push(id),
        }
    }

    /// Whether a binding holds a scalar `(base, key)` view at THIS instance.
    /// `primitive_views` is the analyzer's answer on the generic body, so it
    /// lists the concrete ones; a view whose pointee is a generic `T` is a
    /// pair exactly where `T` is a scalar, and is decided here by what made
    /// it (B505/B506):
    ///
    /// - a `&`/`&mut` parameter, by its pointee type;
    /// - a `let v = &..` binding (or a copy of one), by its initializer;
    /// - an inline transient's capture, by its payload;
    /// - a `for e in &mut xs` element, by the element type — the loop builds
    ///   `[xs, i]` or `xs[i]` by this same question.
    fn binding_holds_a_scalar_view_pair(&self, binding: Id) -> bool {
        self.program.primitive_views.contains(&binding)
            || self.generic_ref_param_is_scalar(binding)
            || self.view_binding_holds_a_scalar_pair(binding)
            || self
                .program
                .transient_view_payloads
                .get(&binding)
                .is_some_and(|payloads| {
                    payloads
                        .iter()
                        .any(|payload| self.derefs_scalar_view(*payload))
                })
            || ((self.program.for_each_views.contains_key(&binding)
                || self.program.payload_view_captures.contains_key(&binding))
                && self
                    .binding_type_id(binding)
                    .is_some_and(|type_id| self.resolves_to_scalar_view_pointee(type_id)))
    }

    /// B509: what a payload capture under a view subject binds, given the
    /// slot read `subject` the pattern walk produced (`$a[1 + i]`): the slot
    /// itself for an aggregate payload — the payload's own reference, so a
    /// write through the capture lands in the enum — and, for a scalar one
    /// (at this instance), the `(enum, slot)` pair the view representation
    /// reads and writes through. Any other capture keeps `subject`.
    fn payload_view_capture_value(
        &self,
        capture_id: Id,
        subject: js::Node<'src>,
    ) -> js::Node<'src> {
        if !self.program.payload_view_captures.contains_key(&capture_id)
            || !self.binding_holds_a_scalar_view_pair(capture_id)
        {
            return subject;
        }
        match subject {
            js::Node::PropertyIndex(container, slot) => js::Node::Array(vec![*container, *slot]),
            other => other,
        }
    }

    /// B444: per argument position of the callee `subject_id` names, whether
    /// the parameter there takes a VALUE (bare or `own`) — known only for a
    /// callee that resolves to a declared function or external; empty (every
    /// position unknown, nothing read through) for any other callee.
    fn by_value_argument_positions(&self, subject_id: Id) -> Vec<bool> {
        let Some(Expr::Local(callee_id)) = self.program.entity_map.get(&subject_id) else {
            return Vec::new();
        };
        let parameter_ids = self
            .program
            .functions
            .get(callee_id)
            .map(|function| &function.parameters)
            .or_else(|| {
                self.program
                    .external_functions
                    .get(callee_id)
                    .map(|external| &external.parameters)
            });
        parameter_ids
            .map(|parameter_ids| {
                parameter_ids
                    .iter()
                    .map(|parameter_id| {
                        self.program
                            .parameters
                            .get(parameter_id)
                            .is_some_and(|parameter| {
                                matches!(parameter.convention, Convention::Bare | Convention::Own)
                            })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// B444: `node`, the emission of `id`, read THROUGH when it is a scalar
    /// view's `(base, key)` pair standing where a VALUE is read (an operand, a
    /// by-value argument); anything else passes through untouched.
    fn read_through_a_scalar_view(
        &mut self,
        id: Id,
        node: js::Node<'src>,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        if self.emits_scalar_view_pair(id) {
            self.emit_scalar_view_read(id, node, block)
        } else {
            node
        }
    }

    /// `id` walked where its VALUE is read, read through when it is a scalar
    /// view, exactly as `*id` would read it: a `&place` reads the place itself,
    /// anything else whose emission is a `(base, key)` pair reads
    /// `pair[0][pair[1]]`, and every other expression is its own emission.
    ///
    /// The positions (spec §6.3): a condition (`if`, `else if`, a `for`
    /// loop's, a `match` guard), a unary or a `&&`/`||` operand (B749), a
    /// `match`/`is` subject (B746, `walk_tested_subject`), and an argument at a
    /// by-value parameter (B444, B685). The checker refuses a view binding or a
    /// `&place` at the first three with "write `*`"; what reaches them is a
    /// view it does not see — a `borrows` call answering `&bool` — and a pair
    /// tested as a condition is an array, always true. At a by-value argument
    /// the one `&place` the checker admits is B649's: a generic `T` over an
    /// option holding a view (`shelf.count(5).unwrap_or(&0)`), whose payload
    /// B577 reads out, so the fallback is read out beside it.
    fn walk_value_read(
        &mut self,
        id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Option<js::Node<'src>> {
        if let Some(&Expr::Reference(place, _)) = self.program.entity_map.get(&id)
            && self.emits_scalar_view_ref(id, place)
        {
            return self.walk_entity(place, block);
        }
        let node = self.walk_entity(id, block)?;
        Some(self.read_through_a_scalar_view(id, node, block))
    }

    /// The subject of a `match` or an `is` test, as its patterns read it: the
    /// VALUE. An aggregate view is the value's own JS reference, so it is the
    /// subject unchanged (and a payload capture writes through it); a scalar
    /// view is a `(base, key)` pair, which no pattern can test — `x is
    /// Named::B` compared the pair against `"b"`, and a `match` over one fell
    /// to its trap arm (or, over `bool`/`i32`/`str`, silently to the wrong leg).
    /// So a scalar view subject is read through (`walk_value_read`), exactly
    /// as `*subject` would read it. A scalar has no payload, so no leg can want
    /// the pair (B577's wrapped views are an `Option` subject, kept by the
    /// caller). B746 made every backed enum a scalar view, and std's derived
    /// `store_diff` matches `self` and `other`, both `&Self`.
    fn walk_tested_subject(
        &mut self,
        subject_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        self.walk_value_read(subject_id, block)
            .unwrap_or(js::Node::Void)
    }

    /// Read the value out of a scalar `(base, key)` view: `view[0][view[1]]`.
    /// A view produced by a CALL is bound to a temp first, so the two reads do
    /// not evaluate it twice; a plain binding or reference is cheap to repeat.
    fn emit_scalar_view_read(
        &mut self,
        view_id: Id,
        view: js::Node<'src>,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let mut view = view;
        // The pair is read twice (`base[key]`), so an expression that computes
        // it — a call, or a value block / conditional whose tail emitted inline
        // (B514) — is evaluated once into a temporary first.
        let computed = match self.program.entity_map.get(&view_id) {
            Some(Expr::Call(..)) => true,
            Some(Expr::If(..) | Expr::Match(..) | Expr::Block(..)) => {
                !matches!(view, js::Node::Local(_))
            }
            _ => false,
        };
        if computed {
            let name = self.ng.next_name();
            block.push(js::Node::ConstVariable(js::Variable {
                name: name.clone(),
                value: Box::new(view),
            }));
            view = js::Node::Local(name);
        }
        let base = js::Node::PropertyIndex(
            Box::new(view.clone()),
            Box::new(js::Node::Number("0".to_string(), None)),
        );
        let key = js::Node::PropertyIndex(
            Box::new(view),
            Box::new(js::Node::Number("1".to_string(), None)),
        );
        js::Node::PropertyIndex(Box::new(base), Box::new(key))
    }

    /// Whether a call expression is a `Shared::write()` with a scalar pointee.
    fn call_is_scalar_shared_write(&self, call_expr_id: Id) -> bool {
        self.is_shared_write(call_expr_id) && self.shared_write_pointee_is_scalar(call_expr_id)
    }

    /// Whether `call_id` calls a `borrows` function whose BARE view return
    /// (`&T` / `&mut T`) has a pointee that is a scalar at THIS call — the
    /// callee's return type under the binding the call instantiates it with,
    /// resolved through the active substitution when the caller is itself
    /// generic. The callee is emitted per instance and decides its return
    /// leaves at the same instance (the analyzer's `compute_fixed_view_refs`
    /// leaves them out), so it hands back the `(base, key)` pair exactly here,
    /// and both sides agree for every `T` (B758).
    ///
    /// A concrete scalar pointee is the analyzer's `scalar_view_calls` too;
    /// this is the per-instance half a generic `T` needs. Read by the DECLARED
    /// pointee instead, `same(&mut n) = 2` over `fun same<T>(x: &mut T): &mut
    /// T borrows x { x }` treated the pair it got back as an aggregate (the
    /// write was lost, `*same(&mut n)` printed `1,0`). M191's
    /// `get_or_insert`, whose tail is a `some_view`, was the one shape this
    /// answered for before; it is now an instance of the rule.
    fn view_call_is_scalar(&self, call_id: Id) -> bool {
        let Some(function_call) = self.program.function_calls.get(&call_id) else {
            return false;
        };
        let Some(Expr::Local(target)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return false;
        };
        let Some(function) = self.program.functions.get(target) else {
            return false;
        };
        !function.borrows.is_empty()
            && (function.returns_view || function.returns_mut_view)
            && self.call_result_resolves_to_scalar(call_id)
    }

    /// Whether a call expression is `Option::some_view()` (M191) over a scalar
    /// payload — a view the intrinsic lowers to the `(slot, 1)` pair.
    fn call_is_scalar_option_view(&self, call_expr_id: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return false;
        };
        let Some(function_call) = self.program.function_calls.get(call_id) else {
            return false;
        };
        let Some(Expr::Local(function_id)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return false;
        };
        matches!(
            self.program.intrinsics.get(function_id),
            Some(Intrinsic::OptionSomeView)
        ) && self.option_payload_is_scalar(call_expr_id)
    }

    /// Whether the RECEIVER of the call `call_expr_id` is an `Option` whose
    /// payload resolves, at this monomorphization, to a scalar view pointee.
    fn option_payload_is_scalar(&self, call_expr_id: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return false;
        };
        let Some(receiver_type_id) = self
            .program
            .function_calls
            .get(call_id)
            .and_then(|function_call| function_call.argument_ids.first())
            .and_then(|receiver_id| self.expr_type_id(*receiver_id))
        else {
            return false;
        };
        let Some(Type::Enum(_, arguments)) = self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(receiver_type_id))
        else {
            return false;
        };
        arguments
            .first()
            .is_some_and(|payload| self.resolves_to_scalar_view_pointee(*payload))
    }

    /// A `&`/`&mut` parameter whose declared pointee is a generic that resolves,
    /// at this monomorphization, to a scalar primitive. `compute_primitive_views`
    /// classifies a view by its pointee type, but a generic `&mut T` parameter's
    /// pointee is abstract there, so it cannot be added to `primitive_views`; the
    /// classification is re-made here against the concrete type, so a scalar
    /// pointee uses the `(base, key)` representation its (concrete) caller passed
    /// rather than the aggregate `__replace` path.
    fn generic_ref_param_is_scalar(&self, binding: Id) -> bool {
        self.program
            .parameters
            .get(&binding)
            .is_some_and(|parameter| {
                matches!(parameter.convention, Convention::Ref | Convention::RefMut)
                    && matches!(
                        self.program.type_id_to_type_map.get(&parameter.type_id),
                        Some(Type::Generic(_))
                    )
                    && self.resolves_to_scalar_view_pointee(parameter.type_id)
            })
    }

    /// B505/B506: a view BINDING made in a generic body — `let v = &x` with
    /// `x: T`, `let v = &pair.left`, or a copy `let w = v` of one — holds the
    /// pair its initializer made at THIS instance. `compute_primitive_views`
    /// decided it on the generic body, where the pointee is abstract, so it
    /// could not list it; `*v` then read the pair itself as the value.
    fn view_binding_holds_a_scalar_pair(&self, binding: Id) -> bool {
        let Some(initial) = self
            .program
            .variables
            .get(&binding)
            .and_then(|variable| variable.initial)
        else {
            return false;
        };
        match self.program.entity_map.get(&initial) {
            Some(Expr::Reference(operand, _)) => {
                self.emits_scalar_view_ref(initial, *operand)
                    && !self.program.return_view_reads.contains(&initial)
            }
            Some(Expr::Local(_)) => self.emits_scalar_view_pair(initial),
            // B758: `let v = same(&mut n)` binds the view a generic call hands
            // back, a pair exactly where its pointee is a scalar at this call
            // (`view_call_is_scalar`); a concrete one is `primitive_views`.
            Some(Expr::Call(call_id)) => self.view_call_is_scalar(*call_id),
            _ => false,
        }
    }

    /// Whether `type_id`, resolved under the active monomorphization substitution,
    /// is a scalar the **view** machinery lowers to a `(base, key)` pair — a type
    /// that lowers to an immutable JS primitive: a scalar primitive
    /// (`SCALAR_PRIMITIVE_NAMES`), `bool` or a backed enum
    /// (`enum_lowers_to_js_primitive`). The analyzer's `is_scalar_view_pointee`
    /// is the matching predicate over the same rule; missing `bool` here routed
    /// a generic `&mut T` resolving to `bool` down the aggregate `Object.assign`
    /// path — a silent no-op write — and missing a backed enum did the same to
    /// a generic `&mut self` monomorphized at one (B746).
    fn resolves_to_scalar_view_pointee(&self, type_id: TypeId) -> bool {
        match self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(type_id))
        {
            Some(Type::Struct(id, _)) => self
                .program
                .structs
                .get(id)
                .is_some_and(|struct_| SCALAR_PRIMITIVE_NAMES.contains(&struct_.name)),
            Some(Type::Enum(id, _)) => {
                enum_lowers_to_js_primitive(*id, self.program.bool_enum_id, &self.program.enums)
            }
            _ => false,
        }
    }

    /// Whether a bitwise/shift binary's operands are `u32` — the emission
    /// switch between JS's signed operators and the `>>>`-based unsigned forms.
    /// A concrete-`u32` verdict was recorded by the analyzer; a generic operand
    /// recorded its constraint, resolved here under the active
    /// monomorphization's substitution.
    fn binary_operands_are_u32(&self, binary_id: Id) -> bool {
        if self.program.bitwise_u32.contains(&binary_id) {
            return true;
        }
        let Some(constraint_id) = self.program.bitwise_generic_lhs.get(&binary_id) else {
            return false;
        };
        matches!(
            self.program
                .type_id_to_type_map
                .get(&self.resolve_constraint(*constraint_id)),
            Some(Type::Struct(id, _))
                if self.program.structs.get(id).is_some_and(|struct_| struct_.name == "u32")
        )
    }

    /// Resolve a generic's *constraint id* — as stored in `bitwise_generic_lhs` /
    /// `division_generic_lhs` — to its concrete type under the active
    /// monomorphization. The recorded id is the bound itself (`Trait(Div)`), NOT a
    /// `Generic(constraint)` wrapper, so `resolve_type_id` (which only unwraps a
    /// `Generic`) would leave it untouched; the substitution is keyed by exactly
    /// this id, so look it up directly, then resolve the binding in case it is
    /// itself generic (a composed instantiation). Missing `bool` was one drift
    /// bug; this untouched-constraint was another — a generic `i32`/`u32` division
    /// or bitwise op silently dropped its truncation / unsigned verdict.
    fn resolve_constraint(&self, constraint_id: TypeId) -> TypeId {
        self.current_substitution
            .get(&constraint_id)
            .map(|type_id| self.resolve_type_id(*type_id))
            .unwrap_or(constraint_id)
    }

    /// Whether a division's operands are an INTEGER primitive — the switch to
    /// the truncating `Math.trunc` emission (proposal/numeric-types.md §2).
    /// Concrete verdicts were recorded by the analyzer; a generic operand
    /// resolves under the active monomorphization's substitution.
    fn binary_operands_are_integer(&self, binary_id: Id) -> bool {
        const INTEGER_PRIMITIVES: &[&str] = &[
            "i8", "u8", "i16", "u16", "i32", "u32", "i53", "u53", "usize",
        ];
        if self.program.integer_division.contains(&binary_id) {
            return true;
        }
        let Some(constraint_id) = self.program.division_generic_lhs.get(&binary_id) else {
            return false;
        };
        matches!(
            self.program
                .type_id_to_type_map
                .get(&self.resolve_constraint(*constraint_id)),
            Some(Type::Struct(id, _))
                if self
                    .program
                    .structs
                    .get(id)
                    .is_some_and(|struct_| INTEGER_PRIMITIVES.contains(&struct_.name))
        )
    }

    /// Whether a local is boxed into a `[value]` cell at this monomorphization: a
    /// concrete scalar root (`boxed_locals`), or a generic-typed `&`-referenced
    /// root that resolves here to a scalar primitive (decided now, not in the
    /// analyzer, since its type was abstract there).
    fn local_is_boxed(&self, id: Id) -> bool {
        self.program.boxed_locals.contains(&id)
            || (self.program.generic_referenced_roots.contains(&id)
                && self
                    .binding_type_id(id)
                    .is_some_and(|type_id| self.resolves_to_scalar_view_pointee(type_id)))
    }

    /// A local's or a parameter's declared type — a `mut` parameter typed by a
    /// generic is a `generic_referenced_roots` entry as a local is (B505).
    fn binding_type_id(&self, id: Id) -> Option<TypeId> {
        self.program
            .variables
            .get(&id)
            .map(|variable| variable.type_id)
            .or_else(|| {
                self.program
                    .parameters
                    .get(&id)
                    .map(|parameter| parameter.type_id)
            })
    }

    /// A binder's declared value: the one-slot cell `[value]` when the binder
    /// is boxed at this instance, the value otherwise. EVERY declaration of a
    /// local goes through here — a `let`, a `match`/`let` pattern's capture,
    /// an `is` capture, a `for` element — because `compute_boxed_locals`
    /// boxes a root by what is done to it (a view taken), not by how it was
    /// declared, and every read and write of a boxed local goes through
    /// `[0]`. B504: a pattern capture was declared bare, so `&payload` made a
    /// pair over the VALUE and a read of `payload` answered its first
    /// character.
    fn declare_cell_if_boxed(&self, binder: Id, value: js::Node<'src>) -> js::Node<'src> {
        if self.local_is_boxed(binder) {
            js::Node::Array(vec![value])
        } else {
            value
        }
    }

    /// Whether `&[mut] operand` (the reference expr `ref_id`) lowers to a scalar
    /// `(base, key)` pair: a concrete scalar place (`scalar_view_refs`), or a
    /// place whose type is generic and resolves, at this instance, to a scalar.
    ///
    /// B506: the place's OWN type decides, not its root's. `&pair.left` with
    /// `left: T` and `pair: &Pair<T>` roots in a parameter typed `Pair<T>`,
    /// which no instance makes a scalar, while the field it names is `i32` at
    /// `lend(&Pair { left = 1 }, ..)` — the value was passed where the callee
    /// read a pair. B505: the same for a parameter typed `T` itself (`f(&x)`),
    /// which no root rule reached, since only locals were recorded.
    ///
    /// A view handed back through a by-value or a wrapped-view return (a
    /// by-value seam's leaf, a wrapped view's payload — `fixed_view_refs`)
    /// keeps the analyzer's verdict: the caller reading it decides by the
    /// callee's declared pointee, never by an instance. A BARE view return's
    /// leaf is decided here, at the instance, as its caller reads it (B758,
    /// `view_call_is_scalar`).
    fn emits_scalar_view_ref(&self, ref_id: Id, operand: Id) -> bool {
        self.program.scalar_view_refs.contains(&ref_id)
            || (!self.program.fixed_view_refs.contains(&ref_id)
                && self.value_resolves_to_scalar(operand))
    }

    /// Whether a viewed expression's type, resolved under the active
    /// monomorphization, is a scalar the view machinery pairs — the
    /// per-instance half of `scalar_view_refs`, whose analyzer verdict an
    /// abstract `T` cannot reach. An expression with no recorded type answers
    /// by its shape, as the analyzer's `place_is_scalar` does (B505).
    ///
    /// B578: three shapes store no type of their own and are rvalues a view
    /// is taken of as freely as a literal — a CALL (`&xs.len()`, `&seven()`),
    /// answered by its callee's return type under the call's own binding, and
    /// a value `if`/`match`/block, answered by its tail leaves. Read as "not
    /// a scalar", the view of one passed the bare value where a `&usize` or a
    /// generic `&T` at a scalar instance reads `value[0][value[1]]`, and the
    /// callee threw a TypeError.
    fn value_resolves_to_scalar(&self, expr_id: Id) -> bool {
        if let Some(type_id) = self.expr_type_id(expr_id) {
            return self.resolves_to_scalar_view_pointee(type_id);
        }
        match self.program.entity_map.get(&expr_id) {
            Some(Expr::Call(call_id)) => self.call_result_resolves_to_scalar(*call_id),
            Some(Expr::If(..) | Expr::Match(..) | Expr::Block(..)) => {
                let mut leaves = Vec::new();
                self.collect_value_tail_leaves(expr_id, &mut leaves);
                leaves
                    .into_iter()
                    .any(|leaf| leaf != expr_id && self.value_resolves_to_scalar(leaf))
            }
            Some(Expr::Ascribe(inner)) => self.value_resolves_to_scalar(*inner),
            Some(Expr::Number(..) | Expr::String(_) | Expr::MultilineString(_)) => true,
            Some(Expr::Binary(
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::Gt
                | BinaryOp::LtEq
                | BinaryOp::GtEq
                | BinaryOp::And
                | BinaryOp::Or,
                _,
                _,
            )) => true,
            Some(Expr::Binary(_, lhs, rhs)) => {
                self.value_resolves_to_scalar(*lhs) && self.value_resolves_to_scalar(*rhs)
            }
            Some(Expr::Unary(_, operand)) => self.value_resolves_to_scalar(*operand),
            // B753: `*v` is the place `v` views (the analyzer's
            // `place_is_scalar` answers it the same way).
            Some(Expr::Dereference(operand)) => self.value_resolves_to_scalar(*operand),
            _ => false,
        }
    }

    /// B578: whether a call's RESULT is a scalar the view machinery pairs —
    /// its callee's return type (declared, or inferred for an unannotated
    /// function; an external's; a closure type's), with a generic return
    /// resolved through the binding the call instantiates its callee with.
    fn call_result_resolves_to_scalar(&self, call_id: Id) -> bool {
        let Some(function_call) = self.program.function_calls.get(&call_id) else {
            return false;
        };
        let target = match self.program.entity_map.get(&function_call.subject_id) {
            Some(Expr::Local(target)) => Some(*target),
            _ => None,
        };
        let return_type_id = match target {
            Some(target) if self.program.functions.contains_key(&target) => {
                let function = &self.program.functions[&target];
                function
                    .return_type_id
                    .or_else(|| self.program.inferred_return_types.get(&target).copied())
            }
            Some(target) if self.program.external_functions.contains_key(&target) => {
                Some(self.program.external_functions[&target].return_type_id)
            }
            _ => self
                .expr_type_id(function_call.subject_id)
                .and_then(|subject_type| {
                    match self
                        .program
                        .type_id_to_type_map
                        .get(&self.resolve_type_id(subject_type))
                    {
                        Some(Type::Closure(_, return_type_id, _, _)) => Some(*return_type_id),
                        _ => None,
                    }
                }),
        };
        let Some(mut return_type_id) = return_type_id else {
            return false;
        };
        if let Some(target) = target
            && let Some(Type::Generic(constraint_id)) =
                self.program.type_id_to_type_map.get(&return_type_id)
            && let Some(bound) = self
                .call_substitution(call_id, target, &function_call.generic_argument_ids)
                .and_then(|substitution| substitution.get(constraint_id).copied())
        {
            return_type_id = bound;
        }
        self.resolves_to_scalar_view_pointee(return_type_id)
    }

    /// Whether a call hands back a VIEW — a `&`/`&mut`-returning function's
    /// (a scalar one's `(base, key)` pair, an aggregate's reference at every
    /// instance), or a scalar `Shared::write()`. `&` of one is the view itself.
    fn call_returns_a_view(&self, call_expr_id: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return false;
        };
        let returns_a_view = self
            .program
            .function_calls
            .get(call_id)
            .and_then(|function_call| self.program.entity_map.get(&function_call.subject_id))
            .and_then(|subject| match subject {
                Expr::Local(target) => self.program.functions.get(target),
                _ => None,
            })
            .is_some_and(|function| function.returns_view || function.returns_mut_view);
        returns_a_view || self.emits_scalar_view_pair(call_expr_id)
    }

    /// The `(base, key)` pair a view of the scalar place `operand` lowers to —
    /// the written `&[mut] operand`, or a receiver a `&self`/`&mut self`
    /// borrows implicitly (B505). WHO HOLDS THE CELL decides the base:
    ///
    /// - a field, a tuple position or a list element is a slot of its
    ///   container, which is the base;
    /// - a BOXED local (a `let`, a pattern binder, a `mut` parameter — every
    ///   root `compute_boxed_locals` chose, declared as a one-slot cell
    ///   wherever it is declared) is its own cell at slot 0;
    /// - a binding that already IS a scalar view is that view (a re-borrow);
    /// - anything else — an immutable parameter, an rvalue (`&1`, `&(a + 8)`,
    ///   `7.peek()`) — has no cell, so the view gets a fresh one holding the
    ///   value. Nothing can write the binding while the view lives (a `&mut`
    ///   of one needs a `mut` binder, which is boxed), so the two never
    ///   disagree. This arm made a pair of the VALUE and `0` before (B504,
    ///   B505): a read through it answered the value's first character, or
    ///   `undefined` for a number, and a write threw.
    fn scalar_view_of_place(
        &mut self,
        operand: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let zero = || js::Node::Number("0".to_string(), None);
        // F135 (spec §6.7): a scalar read OUT OF A CELL (`&x.read().count`)
        // is a value, copied where it is evaluated — a fresh holder, as an
        // rvalue's, rather than a pair over the cell's live storage that a
        // later write of the cell would show through.
        if self.is_a_shared_read_spine(operand) {
            let value = self.walk_entity(operand, block).unwrap_or(js::Node::Void);
            return js::Node::Array(vec![js::Node::Array(vec![value]), zero()]);
        }
        let (base, key) = match self.program.entity_map.get(&operand) {
            Some(Expr::Field(subject, _, field_index)) => (
                self.walk_entity(*subject, block).unwrap_or(js::Node::Void),
                js::Node::Number(field_index.to_string(), None),
            ),
            // B453: `&mut pair.1` — a tuple POSITION is a slot of the tuple's
            // flat array, exactly as a struct field is a slot of its, so the
            // view is the tuple plus the position's flat offset. A scalar view
            // is width 1 by construction.
            Some(Expr::TupleIndex(subject, offset, width)) => {
                let (offset, _) = self.tuple_index_slot(operand, (*offset, *width));
                (
                    self.walk_entity(*subject, block).unwrap_or(js::Node::Void),
                    js::Node::Number(offset.to_string(), None),
                )
            }
            // `&mut list[i]` — the checked mint (`__at_view`): the scalar
            // `(base, key)` pair exists only for an in-bounds element, so a
            // view of an absent element panics at the `&mut`, not at first use
            // through it.
            Some(&Expr::Index(subject, index))
                if self.program.key_subscripts.contains(&operand) =>
            {
                return self.key_subscript_view(subject, index, block);
            }
            Some(Expr::Index(subject, index)) => {
                let base = self.walk_entity(*subject, block).unwrap_or(js::Node::Void);
                let key = self.walk_entity(*index, block).unwrap_or(js::Node::Void);
                let location = self.subscript_location(operand, block);
                self.used_helpers.insert("__at_view");
                return js::Node::Call(
                    Box::new(js::Node::Local("__at_view".to_string())),
                    vec![base, key, location],
                );
            }
            // A boxed scalar local: the cell itself (slot 0 holds the value),
            // not the `[0]` read `walk_entity` would produce.
            //
            // An aliased capture (an `is` test's, a guarded leg's) is a cell
            // once `materialize_captures` declares it, which it does before
            // the guard is walked; naming the cell is a READ of the capture
            // for the guard's placement of that declaration (`is_binding_reads`).
            Some(Expr::Local(root)) if self.local_is_boxed(*root) => {
                if self.is_bindings.contains_key(root)
                    && let Some(reads) = self.is_binding_reads.as_mut()
                {
                    reads.insert(*root);
                }
                // B626: naming the cell is a REFERENCE of the binding, as the
                // `Expr::Local` arm's read is — the module-binding tree-shake
                // (F6) keeps only the bindings `referenced_globals` holds, so a
                // module scalar read ONLY through a view (`read(&LIMIT)`) was
                // shaken out and its pair named an undeclared `LIMIT`.
                self.referenced_globals.insert(*root);
                (js::Node::Local(self.ng.name_for(*root)), zero())
            }
            // A view of a view is the view: `&v` of a `v: &i32`, `&*v`.
            Some(Expr::Local(_)) if self.emits_scalar_view_pair(operand) => {
                return self.walk_entity(operand, block).unwrap_or(js::Node::Void);
            }
            Some(Expr::Dereference(inner)) if self.emits_scalar_view_pair(*inner) => {
                return self.walk_entity(*inner, block).unwrap_or(js::Node::Void);
            }
            // ...and of a call handing one back (B578: a call's result is a
            // scalar by its return type now, which a view-returning callee's
            // collapsed `&i32` reads as too).
            Some(Expr::Call(..)) if self.call_returns_a_view(operand) => {
                return self.walk_entity(operand, block).unwrap_or(js::Node::Void);
            }
            _ => (
                js::Node::Array(vec![
                    self.walk_entity(operand, block).unwrap_or(js::Node::Void),
                ]),
                zero(),
            ),
        };
        js::Node::Array(vec![base, key])
    }

    /// F135: whether `place` reads out of a `Shared::read()` — the read itself
    /// or a field, tuple slot or subscript over one.
    fn is_a_shared_read_spine(&self, place: Id) -> bool {
        let mut current = place;
        loop {
            current = match self.program.entity_map.get(&current) {
                Some(
                    &Expr::Field(subject, _, _)
                    | &Expr::TupleIndex(subject, _, _)
                    | &Expr::Index(subject, _)
                    | &Expr::Ascribe(subject),
                ) => subject,
                Some(Expr::Call(call_id)) => {
                    return self
                        .program
                        .function_calls
                        .get(call_id)
                        .and_then(|call| match self.program.entity_map.get(&call.subject_id) {
                            Some(Expr::Local(function_id)) => {
                                self.program.intrinsics.get(function_id)
                            }
                            _ => None,
                        })
                        .is_some_and(|intrinsic| matches!(intrinsic, Intrinsic::SharedValue));
                }
                _ => return false,
            };
        }
    }

    /// Whether this intrinsic call is a `Shared::write()` whose pointee resolves
    /// (under the active monomorphization) to a scalar — the case that lowers to
    /// a `(base, key)` pair rather than to the bare `cell.v` slot access.
    /// A172: the `N` a `list.to_array()` call converts to under the active
    /// instance — the external's own `const N` binder, bound by the written
    /// argument (`to_array<2>()`) or by the analyzer's record for the call
    /// (the expected type's length), then resolved through the current
    /// substitution (a `const N` of the enclosing generic body).
    fn list_to_array_length(&self, call_expr_id: Id) -> Option<usize> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return None;
        };
        let function_call = self.program.function_calls.get(call_id)?;
        let Some(Expr::Local(callee_id)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return None;
        };
        let binder = *self
            .program
            .external_functions
            .get(callee_id)?
            .generic_parameter_constraint_ids
            .first()?;
        let bound = function_call
            .generic_argument_ids
            .first()
            .copied()
            .or_else(|| {
                self.program
                    .own_generic_call_bindings
                    .get(call_id)
                    .and_then(|values| values.first().copied())
            })
            .or_else(|| {
                [call_expr_id, *call_id].iter().find_map(|key| {
                    self.program
                        .method_call_substitution
                        .get(key)
                        .and_then(|substitution| substitution.get(&binder).copied())
                })
            })?;
        self.program
            .type_id_to_type_map
            .array_length(self.resolve_type_id(bound))
    }

    fn emits_scalar_shared_write(&self, intrinsic: Intrinsic, call_expr_id: Id) -> bool {
        matches!(intrinsic, Intrinsic::SharedWrite)
            && self.shared_write_pointee_is_scalar(call_expr_id)
    }

    /// Whether a `Shared::write()` call's pointee resolves to a scalar under the
    /// active monomorphization. A call expression carries no recorded type of its
    /// own, so this reads the extern's declared return type (`&mut T`, erased to
    /// the generic `T`) and resolves it through the current substitution — the
    /// same channel `generic_ref_param_is_scalar` uses for a `&mut T` parameter.
    fn shared_write_pointee_is_scalar(&self, call_expr_id: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return false;
        };
        let Some(function_call) = self.program.function_calls.get(call_id) else {
            return false;
        };
        let Some(Expr::Local(callee_id)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return false;
        };
        if !self.program.external_functions.contains_key(callee_id) {
            return false;
        }
        // The pointee is the RECEIVER's `Shared<T>` type argument. The extern's
        // own declared `&mut T` names the impl binder, which the caller's
        // monomorphization substitution does not bind — the receiver's resolved
        // type does carry the concrete argument.
        let Some(receiver_type_id) = function_call
            .argument_ids
            .first()
            .and_then(|receiver_id| self.expr_type_id(*receiver_id))
        else {
            return false;
        };
        let Some(Type::Struct(_, arguments)) = self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(receiver_type_id))
        else {
            return false;
        };
        arguments
            .first()
            .is_some_and(|pointee| self.resolves_to_scalar_view_pointee(*pointee))
    }

    /// The cell's `v` slot for a `Shared::write()` call — the form the pair
    /// lowering above is built from, and the one the assign-through path wants
    /// back (`cell.write() = x` is `cell.v = x` for every pointee).
    fn shared_write_slot(
        &mut self,
        call_expr_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Option<js::Node<'src>> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return None;
        };
        let receiver_id = *self
            .program
            .function_calls
            .get(call_id)?
            .argument_ids
            .first()?;
        let receiver = self.walk_entity(receiver_id, block)?;
        Some(js::Node::Property(Box::new(receiver), "v".to_string()))
    }

    /// Whether an expression is a `Shared::write()` call — a single-slot view of
    /// the cell's `v` slot. Writing through it rebinds the slot (`cell.v = x`),
    /// distinct from both the `(base, key)` and aggregate-`__replace` views.
    fn is_shared_write(&self, operand: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&operand) else {
            return false;
        };
        let Some(function_call) = self.program.function_calls.get(call_id) else {
            return false;
        };
        let Some(Expr::Local(function_id)) = self.program.entity_map.get(&function_call.subject_id)
        else {
            return false;
        };
        matches!(
            self.program.intrinsics.get(function_id),
            Some(Intrinsic::SharedWrite)
        )
    }

    /// A const RESULT as emitted code (const-eval.md §1, §11). Plain data
    /// serializes; G24's closure snapshot is the closure's own body, walked
    /// here by the REAL emitter with its captured compile-time values
    /// substituted for the bindings it closed over — so the arrow the program
    /// gets is the one the program wrote, monomorphized and named like every
    /// other, with `0.25` where `rem` stood.
    ///
    /// The substitution is a SCOPE, not a replacement: a snapshot nested
    /// inside another (a closure returned from a closure) keeps the outer
    /// captures in force while the inner is emitted.
    fn const_value_node(
        &mut self,
        value: &ConstValue,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let ConstValue::Callable { body, captures } = value else {
            return const_value_to_js(value);
        };
        let saved = self.const_capture_values.clone();
        for (name, captured) in captures {
            // The capture is keyed by the CONST WORLD's name for the binding.
            // The real emission resolves it through the table that world
            // handed the program; the const world itself — which is where a
            // `const let` snapshot is written into a LATER site's prelude, and
            // which runs before that table exists — resolves it through its
            // own generator, where the name came from.
            let binding = if self.program.const_snapshot_bindings.is_empty() {
                self.ng.binding_named(name)
            } else {
                self.program.const_snapshot_bindings.get(name).copied()
            };
            let Some(binding) = binding else {
                continue;
            };
            let node = self.const_value_node(captured, block);
            self.const_capture_values.insert(binding, node);
        }
        // The closure's own initializer IS this result's site, so the
        // const-results short-circuit in `walk_entity_inner` would hand back
        // the snapshot again. Suspend it for exactly this id while its body
        // is written out.
        let reentered = self.emitting_snapshots.insert(*body);
        let node = self.walk_entity(*body, block).unwrap_or(js::Node::Void);
        if reentered {
            self.emitting_snapshots.remove(body);
        }
        self.const_capture_values = saved;
        node
    }

    /// B452: walk sibling expressions — a call's arguments (the receiver
    /// first), a list's or a tuple's elements, a struct literal's fields as
    /// written, a binary operator's operands — so that JS evaluates them in
    /// the order vilan does. A sibling that lowers to STATEMENTS (a block, an
    /// `if` or `match` in value position, a `?` lift) pushes them into the
    /// enclosing block, which runs them before the whole expression — ahead
    /// of the siblings written before it, which is how `f(a(), { b(); c() })`
    /// ran `b` before `a`, and `add(x, { x = 10; x })` read the new `x` twice.
    /// So when one does, every EARLIER sibling whose value is not already
    /// settled is first bound to a `const`, in order, and the statements
    /// follow. A walk where no sibling needs statements emits exactly as the
    /// plain one did.
    fn walk_siblings_in_order<F>(
        &mut self,
        ids: &[Id],
        block: &mut Vec<js::Node<'src>>,
        walk_one: F,
    ) -> Vec<(Id, js::Node<'src>)>
    where
        F: FnMut(&mut Self, Id, &mut Vec<js::Node<'src>>) -> Option<js::Node<'src>>,
    {
        self.walk_siblings_reading_late(ids, &[], block, walk_one)
    }

    /// [`Self::walk_siblings_in_order`] with some siblings read LATE (F138: a
    /// call's argument rooted at a captured `mut` binding, named in `late` —
    /// see `transformer/argument_order.rs`): a late sibling is never spilled
    /// ahead of a later sibling's statements, and once every sibling is
    /// walked, each other one whose value is not settled is bound to a
    /// `const` in order, so the late ones are read after all of them. With
    /// no late sibling this is the plain walk.
    fn walk_siblings_reading_late<F>(
        &mut self,
        ids: &[Id],
        late: &[Id],
        block: &mut Vec<js::Node<'src>>,
        mut walk_one: F,
    ) -> Vec<(Id, js::Node<'src>)>
    where
        F: FnMut(&mut Self, Id, &mut Vec<js::Node<'src>>) -> Option<js::Node<'src>>,
    {
        // Each entry carries whether it is already a `const` of our own, so a
        // third sibling's statements never re-spill what a second's did.
        let mut walked: Vec<(Id, js::Node<'src>, bool)> = Vec::with_capacity(ids.len());
        for &id in ids {
            let mut statements = Vec::new();
            let mark = self.pending_temporaries.len();
            let node = walk_one(self, id, &mut statements);
            if !statements.is_empty() {
                for (earlier_id, earlier, spilled) in walked.iter_mut() {
                    if *spilled
                        || late.contains(earlier_id)
                        || self.sibling_value_is_settled(*earlier_id, earlier)
                    {
                        continue;
                    }
                    let temp = self.ng.next_name();
                    let value = std::mem::replace(earlier, js::Node::Local(temp.clone()));
                    block.push(js::Node::ConstVariable(js::Variable {
                        name: temp,
                        value: Box::new(value),
                    }));
                    *spilled = true;
                }
                // A resource temporary this sibling lifted (C11) recorded
                // where its `const` landed in `statements`; it lands in
                // `block` at this offset, which is where its statement's
                // `finally` must find it.
                let offset = block.len();
                for pending in &mut self.pending_temporaries[mark..] {
                    pending.at += offset;
                }
                block.extend(statements);
            }
            if let Some(node) = node {
                walked.push((id, node, false));
            }
        }
        if !late.is_empty() {
            for (id, node, spilled) in walked.iter_mut() {
                if *spilled || late.contains(id) || self.sibling_value_is_settled(*id, node) {
                    continue;
                }
                let temp = self.ng.next_name();
                let value = std::mem::replace(node, js::Node::Local(temp.clone()));
                block.push(js::Node::ConstVariable(js::Variable {
                    name: temp,
                    value: Box::new(value),
                }));
                *spilled = true;
            }
        }
        walked.into_iter().map(|(id, node, _)| (id, node)).collect()
    }

    /// Whether an already-lowered sibling reads the same whenever it is
    /// evaluated (B452), so a later sibling's statements need not spill it:
    /// a literal, a closure (creating one runs nothing), a name no statement
    /// can reassign — an immutable `let`, a by-value parameter that is not
    /// `mut`, a function — or the temporary a sibling's OWN lowering bound
    /// its value to (an `if`/`match` in value position lands in its result
    /// temp, a `?` in its subject temp's payload slot; a block answers for
    /// its tail). Anything else — a call, a read of a `mut` binding or a
    /// place inside one — might differ, so it is spilled.
    fn sibling_value_is_settled(&self, id: Id, node: &js::Node<'src>) -> bool {
        if matches!(
            node,
            js::Node::Number(..)
                | js::Node::String(_)
                | js::Node::Bool(_)
                | js::Node::Null
                | js::Node::Void
                | js::Node::Closure(_)
        ) {
            return true;
        }
        match self.program.entity_map.get(&id) {
            Some(Expr::Local(binding)) if matches!(node, js::Node::Local(_)) => {
                if let Some(variable) = self.program.variables.get(binding) {
                    !variable.mutable
                } else if let Some(parameter) = self.program.parameters.get(binding) {
                    !parameter.mutable && parameter.convention != Convention::RefMut
                } else {
                    true
                }
            }
            Some(Expr::If(_) | Expr::Match(..)) => matches!(node, js::Node::Local(_)),
            Some(Expr::TryAssert(_)) => match node {
                js::Node::Local(_) => true,
                js::Node::PropertyIndex(subject, index) => {
                    matches!(**subject, js::Node::Local(_))
                        && matches!(**index, js::Node::Number(..))
                }
                _ => false,
            },
            Some(Expr::Block((_, tail))) => self.sibling_value_is_settled(*tail, node),
            _ => false,
        }
    }

    /// N136 (R-g door (a)): `print` of a NUMBER formats it by the language's
    /// own conversion, `String(x)` — the one an i-string and the native
    /// backend use — so negative zero prints `0`, where `console.log`'s
    /// inspect wrote `-0`. Every other `print` is untouched.
    ///
    /// N149: the analyzer's recording is STATIC, so it cannot see a generic
    /// body's `print(value)` with `value: T` at a number. The argument's
    /// type is therefore also read under the ACTIVE substitution: the
    /// instance where `T` is a number is wrapped and the one where it is a
    /// string is not — two bodies, which instance emission already keeps
    /// apart. (The recording stays: the emitter's own type table does not
    /// cover every argument expression the analyzer typed.)
    fn number_print_arguments(
        &self,
        target_id: Id,
        argument_ids: &[Id],
        args: Vec<js::Node<'src>>,
    ) -> Vec<js::Node<'src>> {
        if target_id != self.print_fn_id
            || !argument_ids.first().is_some_and(|argument| {
                self.program.number_print_arguments.contains(argument)
                    || self.prints_a_number(*argument)
            })
        {
            return args;
        }
        args.into_iter()
            .map(|argument| {
                js::Node::Call(
                    Box::new(js::Node::Local("String".to_string())),
                    vec![argument],
                )
            })
            .collect()
    }

    /// The location a checked subscript's bounds panic reports (debugging.md
    /// S0): its own site, or — inside a `[track_caller]` function's own body —
    /// the caller's, through the hidden parameter.
    fn subscript_location(
        &mut self,
        index_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        if let Some(argument) = self
            .program
            .index_location_arguments
            .get(&index_id)
            .copied()
            && let Some(read) = self.walk_entity(argument, block)
        {
            return read;
        }
        js::Node::String(std::borrow::Cow::Owned(
            self.program.site_location(index_id),
        ))
    }

    /// B711: a key literal (`Task.meta.owner`) as `std::key`'s layout —
    /// `Key { erased = KeyPath { parts = [KeyStep { owner, index, name }, ..] } }`,
    /// so `[[[[owner, index, name], ..]]]` — hoisted to one module constant per
    /// distinct literal and named where it is written. A key's parts are std's
    /// internal fields and nothing writes them, so the one value is shared.
    fn emit_key_literal(&mut self, steps: &[KeyLiteralStep]) -> String {
        if let Some(name) = self.key_literals.get(steps) {
            let name = name.clone();
            self.record_hit(|recorder| recorder.key_literals.get(&name).copied());
            return name;
        }
        let name = self.ng.next_name();
        self.key_literals.insert(steps.to_vec(), name.clone());
        let emission = self.record_keyed(|recorder, id| {
            recorder.key_literals.insert(name.clone(), id);
        });
        let frame = self.record_enter();
        let parts = steps
            .iter()
            .map(|step| self.key_part(*step, None))
            .collect();
        self.monomorphized
            .push(js::Node::ConstVariable(js::Variable {
                name: name.clone(),
                value: Box::new(js::Node::Array(vec![js::Node::Array(vec![
                    js::Node::Array(parts),
                ])])),
            }));
        self.record_leave(frame, emission);
        self.record_landed(emission);
        name
    }

    /// One `KeyStep { owner, index, name, kind }` of a key literal, `kind`
    /// std's `StepKind`: `[0]` a field, `[1, position, width]` a variant's
    /// payload slot (S3a), `[2]` a position and `[3, hash]` an entry (S3b),
    /// whose run-time value — the position, the hash — is `operand`.
    fn key_part(&self, step: KeyLiteralStep, operand: Option<js::Node<'src>>) -> js::Node<'src> {
        let number = |value: usize| js::Node::Number(value.to_string(), None);
        let (index, step_name, kind) = match step {
            KeyLiteralStep::Field(owner, index) => (
                number(index),
                self.program
                    .structs
                    .get(&owner)
                    .and_then(|struct_| struct_.fields.get(index))
                    .map_or("", |field| field.name),
                vec![number(0)],
            ),
            KeyLiteralStep::Variant(owner, variant, slot) => {
                let declared = self
                    .program
                    .enums
                    .get(&owner)
                    .and_then(|enum_| enum_.variants.get(variant));
                (
                    number(variant),
                    declared.map_or("", |declared| declared.name),
                    vec![
                        number(1),
                        number(slot),
                        number(declared.map_or(1, |declared| declared.data_type_ids.len())),
                    ],
                )
            }
            KeyLiteralStep::Position(_) => (operand.unwrap_or(js::Node::Void), "", vec![number(2)]),
            KeyLiteralStep::Entry(_) => (
                number(0),
                "",
                vec![number(3), operand.unwrap_or(js::Node::Void)],
            ),
        };
        let owner = step
            .owner()
            .map(|owner| self.program.key_step_owner(owner))
            .unwrap_or_default();
        js::Node::Array(vec![
            js::Node::String(Cow::Owned(owner)),
            index,
            js::Node::String(Cow::Owned(step_name.to_string())),
            js::Node::Array(kind),
        ])
    }

    /// B711 S4: the written type arguments of a `std::key::erased` intrinsic
    /// call (`shape_of<S>()`, `node_of<S, F>()`), the first `count` of them,
    /// as shape handles under this instance's substitution.
    fn key_shape_root(&self, call_expr_id: Option<Id>, count: usize) -> Option<Vec<JsShapeType>> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id?) else {
            return None;
        };
        let call = self.program.function_calls.get(call_id)?;
        let handles: Vec<JsShapeType> = call
            .generic_argument_ids
            .iter()
            .take(count)
            .map(|type_id| JsShapeType {
                type_id: *type_id,
                context: std::rc::Rc::new(JsShapeContext::Instance),
            })
            .collect();
        (handles.len() == count).then_some(handles)
    }

    /// B711 S4: `shape_of<S>()` — every place a key rooted at `S` can name
    /// (`crate::key_shape`), as std's `Shape { nodes }` layout, `[nodes]`, each
    /// node `[form, owner, names, children, widths, extent]`: hoisted to one
    /// module constant per root type, which nothing writes.
    fn emit_key_shape(&mut self, root: &JsShapeType) -> String {
        let mut types = JsShapeTypes { transformer: self };
        let memo = crate::key_shape::ShapeTypes::key(&mut types, root);
        if let Some(name) = self.key_shapes.get(&memo) {
            let name = name.clone();
            self.record_hit(|recorder| recorder.key_literals.get(&name).copied());
            return name;
        }
        let shape = crate::key_shape::build(self.program, &mut types, root.clone());
        let name = self.ng.next_name();
        self.key_shapes.insert(memo, name.clone());
        let emission = self.record_keyed(|recorder, id| {
            recorder.key_literals.insert(name.clone(), id);
        });
        let frame = self.record_enter();
        let number = |value: usize| js::Node::Number(value.to_string(), None);
        let numbers =
            |values: &[usize]| js::Node::Array(values.iter().map(|value| number(*value)).collect());
        let nodes = shape
            .nodes
            .iter()
            .map(|node| {
                let owner = node
                    .owner
                    .map(|owner| self.program.key_step_owner(owner))
                    .unwrap_or_default();
                js::Node::Array(vec![
                    number(node.form),
                    js::Node::String(Cow::Owned(owner)),
                    js::Node::Array(
                        node.names
                            .iter()
                            .map(|name| js::Node::String(Cow::Owned(name.clone())))
                            .collect(),
                    ),
                    numbers(&node.children),
                    numbers(&node.widths),
                    number(node.extent),
                ])
            })
            .collect();
        self.monomorphized
            .push(js::Node::ConstVariable(js::Variable {
                name: name.clone(),
                value: Box::new(js::Node::Array(vec![js::Node::Array(nodes)])),
            }));
        self.record_leave(frame, emission);
        self.record_landed(emission);
        name
    }

    /// B711 S3b: a key literal holding a value step (`Doc.tags[i]`) as a
    /// value, built where it is written — its operands evaluated in step
    /// order — as `[[[part, ..]]]`. Its constant parts are one hoisted
    /// constant each, shared as a whole literal's are.
    fn emit_key_value(
        &mut self,
        steps: &[KeyLiteralStep],
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let mut parts = Vec::with_capacity(steps.len());
        for step in steps {
            let part = match step.operand() {
                Some(operand) => {
                    // A scalar VIEW as the bracket (`Doc.tags[i]`, `i: &usize`)
                    // is read through: the key holds the value.
                    let value = self
                        .walk_value_read(operand, block)
                        .unwrap_or(js::Node::Void);
                    self.key_part(*step, Some(value))
                }
                None => {
                    let constant = self.emit_key_literal(std::slice::from_ref(step));
                    js::Node::PropertyIndex(
                        Box::new(js::Node::PropertyIndex(
                            Box::new(js::Node::PropertyIndex(
                                Box::new(js::Node::Local(constant)),
                                Box::new(js::Node::Number("0".to_string(), None)),
                            )),
                            Box::new(js::Node::Number("0".to_string(), None)),
                        )),
                        Box::new(js::Node::Number("0".to_string(), None)),
                    )
                }
            };
            parts.push(part);
        }
        js::Node::Array(vec![js::Node::Array(vec![js::Node::Array(parts)])])
    }

    /// B711 S3a: `k.get(&s)`, `k.view(&s, body)`, `k.change(&mut s, body)`,
    /// `k.put(&mut s, v)` — `args` the key, the subject and the third
    /// argument. The walk tests each variant step's tag before it descends
    /// (`__mkey_reach`); whether the place is a SCALAR (lent as its
    /// `(base, key)` pair) or an aggregate (lent as itself, and cloned by
    /// `get`) is the field type's at this instance.
    fn emit_maybe_key_intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        args: Vec<js::Node<'src>>,
        call_expr_id: Option<Id>,
    ) -> js::Node<'src> {
        let scalar = call_expr_id.is_some_and(|id| self.maybe_key_place_is_scalar(id));
        let mut args = args.into_iter();
        let key = args.next().unwrap_or(js::Node::Void);
        let subject = args.next().unwrap_or(js::Node::Void);
        let third = args.next().unwrap_or(js::Node::Void);
        // A key LITERAL is walked by a function of its own, the code a
        // hand-written `match` would be: no step is read at run time.
        // S3b: a literal's value steps are the accessor's arguments, taken
        // from the key the call's receiver built (`[[[part, ..]]]`), so each
        // operand runs once, where the literal is written.
        let literal = call_expr_id
            .and_then(|id| self.maybe_key_literal_receiver(id))
            .and_then(|steps| {
                let operands = key_value_operands(&steps, &key)?;
                Some((steps, operands))
            });
        if let Some((steps, operands)) = literal {
            // The operands first: the key is written before the subject.
            let access = match intrinsic {
                Intrinsic::MaybeKeyGet => MaybeKeyAccess::Get { copy: !scalar },
                Intrinsic::MaybeKeyPut => MaybeKeyAccess::Put,
                _ => MaybeKeyAccess::Lend { scalar },
            };
            let mut arguments = operands;
            arguments.push(subject);
            if !matches!(intrinsic, Intrinsic::MaybeKeyGet) {
                arguments.push(third);
            }
            let name = self.emit_maybe_key_accessor(&steps, access);
            return js::Node::Call(Box::new(js::Node::Local(name)), arguments);
        }
        self.used_helpers.insert("__mkey_reach");
        let flag = |on: bool| js::Node::Number(if on { "1" } else { "0" }.to_string(), None);
        let (helper, arguments) = match intrinsic {
            Intrinsic::MaybeKeyGet => {
                if !scalar {
                    self.used_helpers.insert("__clone");
                }
                ("__mkey_get", vec![subject, key, flag(!scalar)])
            }
            Intrinsic::MaybeKeyPut => ("__mkey_put", vec![subject, key, third]),
            _ => ("__mkey_lend", vec![subject, key, third, flag(scalar)]),
        };
        self.used_helpers.insert(helper);
        js::Node::Call(Box::new(js::Node::Local(helper.to_string())), arguments)
    }

    /// B711 S3a: the steps of a `MaybeKey` call's receiver when it is written
    /// as a key LITERAL (`Doc.title::Some.get(&d)`); `None` for a key held in
    /// a value.
    fn maybe_key_literal_receiver(&self, call_expr_id: Id) -> Option<Vec<KeyLiteralStep>> {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return None;
        };
        let receiver = *self
            .program
            .function_calls
            .get(call_id)?
            .argument_ids
            .first()?;
        self.key_literal_steps(receiver)
            .filter(|steps| crate::analyzer::key_steps_are_partial(steps))
    }

    /// B711: a key subscript's or call's key when it is written as a key
    /// LITERAL (an ascription is transparent), and not one a `const` folded.
    fn key_literal_steps(&self, index_id: Id) -> Option<Vec<KeyLiteralStep>> {
        let mut current = index_id;
        while let Some(Expr::Ascribe(inner)) = self.program.entity_map.get(&current) {
            current = *inner;
        }
        match self.program.entity_map.get(&current) {
            Some(Expr::Key(steps)) => Some(steps.clone()),
            _ => None,
        }
    }

    /// B711 S3a: the accessor function of a partial key LITERAL for one
    /// continuation — one per distinct literal and access, emitted once and
    /// named where it is called. Its body is the walk the literal spells, as
    /// a hand-written `match` would be: each field step an index, each
    /// variant step a test of the enum's tag (`[tag, ..payload]`) and a
    /// return of the miss, then the place's access.
    fn emit_maybe_key_accessor(
        &mut self,
        steps: &[KeyLiteralStep],
        access: MaybeKeyAccess,
    ) -> String {
        // One accessor per SHAPE: `Doc.tags[i]` and `Doc.tags[j]` share one.
        let memo = (steps.iter().map(|step| step.shape()).collect(), access);
        if let Some(name) = self.maybe_key_accessors.get(&memo) {
            let name = name.clone();
            self.record_hit(|recorder| recorder.key_literals.get(&name).copied());
            return name;
        }
        let name = self.ng.next_name();
        self.maybe_key_accessors.insert(memo, name.clone());
        let emission = self.record_keyed(|recorder, id| {
            recorder.key_literals.insert(name.clone(), id);
        });
        let frame = self.record_enter();
        let local = |name: &str| js::Node::Local(name.to_string());
        let number = |value: usize| js::Node::Number(value.to_string(), None);
        let miss = match access {
            MaybeKeyAccess::Get { .. } => js::Node::Array(vec![number(1)]),
            _ => js::Node::Bool(false),
        };
        let mut body = Vec::new();
        let mut current = local("value");
        let mut place = (local("value"), number(0));
        // S3b: each value step's operand is a parameter, `a0`, `a1`, .. in
        // step order.
        let mut operands: Vec<String> = Vec::new();
        for (at, step) in steps.iter().enumerate() {
            let slot = match *step {
                KeyLiteralStep::Field(_, index) => number(index),
                // A position: there while the list (or array) is longer.
                KeyLiteralStep::Position(_) => {
                    let position = format!("a{}", operands.len());
                    operands.push(position.clone());
                    let tested = format!("v{at}");
                    body.push(js::Node::ConstVariable(js::Variable {
                        name: tested.clone(),
                        value: Box::new(current),
                    }));
                    body.push(js::Node::If(js::IfBranch::If(
                        Box::new(js::Node::Binary(
                            BinaryOp::GtEq,
                            Box::new(local(&position)),
                            Box::new(js::Node::Property(
                                Box::new(local(&tested)),
                                "length".to_string(),
                            )),
                        )),
                        vec![js::Node::Return(Box::new(miss.clone()))],
                        None,
                    )));
                    current = local(&tested);
                    local(&position)
                }
                // An entry: the map's table (`HashMap { table }`, a
                // `NativeMap` pair `[ map, pending ]`) holds `[ key, slot ]`
                // under the hash, the slot an `Option` — there while `Some`.
                KeyLiteralStep::Entry(_) => {
                    let hash = format!("a{}", operands.len());
                    operands.push(hash.clone());
                    let entry = format!("v{at}");
                    let table = js::Node::PropertyIndex(
                        Box::new(js::Node::PropertyIndex(
                            Box::new(current),
                            Box::new(number(0)),
                        )),
                        Box::new(number(0)),
                    );
                    body.push(js::Node::ConstVariable(js::Variable {
                        name: entry.clone(),
                        value: Box::new(js::Node::Call(
                            Box::new(js::Node::Property(Box::new(table), "get".to_string())),
                            vec![local(&hash)],
                        )),
                    }));
                    let slot_tag = js::Node::PropertyIndex(
                        Box::new(js::Node::PropertyIndex(
                            Box::new(local(&entry)),
                            Box::new(number(1)),
                        )),
                        Box::new(number(0)),
                    );
                    body.push(js::Node::If(js::IfBranch::If(
                        Box::new(js::Node::Binary(
                            BinaryOp::Or,
                            Box::new(js::Node::Binary(
                                BinaryOp::Eq,
                                Box::new(local(&entry)),
                                Box::new(js::Node::Void),
                            )),
                            Box::new(js::Node::Binary(
                                BinaryOp::NotEq,
                                Box::new(slot_tag),
                                Box::new(number(0)),
                            )),
                        )),
                        vec![js::Node::Return(Box::new(miss.clone()))],
                        None,
                    )));
                    current = js::Node::PropertyIndex(Box::new(local(&entry)), Box::new(number(1)));
                    number(1)
                }
                KeyLiteralStep::Variant(_, tag, position) => {
                    let tested = format!("v{at}");
                    body.push(js::Node::ConstVariable(js::Variable {
                        name: tested.clone(),
                        value: Box::new(current),
                    }));
                    body.push(js::Node::If(js::IfBranch::If(
                        Box::new(js::Node::Binary(
                            BinaryOp::NotEq,
                            Box::new(js::Node::PropertyIndex(
                                Box::new(local(&tested)),
                                Box::new(number(0)),
                            )),
                            Box::new(number(tag)),
                        )),
                        vec![js::Node::Return(Box::new(miss.clone()))],
                        None,
                    )));
                    current = local(&tested);
                    number(1 + position)
                }
            };
            if at + 1 == steps.len() {
                place = (current.clone(), slot);
            } else {
                current = js::Node::PropertyIndex(Box::new(current), Box::new(slot));
            }
        }
        let (holder, slot) = place;
        let field = js::Node::PropertyIndex(Box::new(holder.clone()), Box::new(slot.clone()));
        let (parameters, tail) = match access {
            MaybeKeyAccess::Get { copy } => {
                let value = if copy {
                    self.used_helpers.insert("__clone");
                    js::Node::Call(Box::new(local("__clone")), vec![field])
                } else {
                    field
                };
                (
                    vec!["value"],
                    vec![js::Node::Return(Box::new(js::Node::Array(vec![
                        number(0),
                        value,
                    ])))],
                )
            }
            MaybeKeyAccess::Lend { scalar } => {
                let lent = if scalar {
                    js::Node::Array(vec![holder, slot])
                } else {
                    field
                };
                (
                    vec!["value", "body"],
                    vec![
                        js::Node::Call(Box::new(local("body")), vec![lent]),
                        js::Node::Return(Box::new(js::Node::Bool(true))),
                    ],
                )
            }
            MaybeKeyAccess::Put => (
                vec!["value", "field"],
                vec![
                    js::Node::Assignment(Box::new(field), Box::new(local("field"))),
                    js::Node::Return(Box::new(js::Node::Bool(true))),
                ],
            ),
        };
        body.extend(tail);
        // The operands, then `value` and the continuation's own argument.
        let parameters: Vec<String> = operands
            .into_iter()
            .chain(parameters.into_iter().map(str::to_string))
            .collect();
        self.monomorphized.push(js::Node::Function(js::Function {
            name: name.clone(),
            parameters: parameters
                .into_iter()
                .map(|parameter| js::Parameter { name: parameter })
                .collect(),
            body,
            is_async: false,
            origin: None,
        }));
        self.record_leave(frame, emission);
        self.record_landed(emission);
        name
    }

    /// B711 S3a: whether the place a `MaybeKey` call's receiver reaches is a
    /// scalar view pointee at this instance — the `F` of its `MaybeKey<S, F>`.
    fn maybe_key_place_is_scalar(&self, call_expr_id: Id) -> bool {
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return false;
        };
        let Some(function_call) = self.program.function_calls.get(call_id) else {
            return false;
        };
        let field_of = |type_id: TypeId| match self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(type_id))
        {
            Some(Type::Struct(_, arguments)) => arguments.get(1).copied(),
            _ => None,
        };
        // The receiver's recorded type. A call result records none (B711
        // S3b: `key.at(i).change(..)`, `key.some().change(..)` in generic
        // code), and neither does a field type left at a parameter: the
        // continuation's OWN `F` is then read through the call's
        // substitution, which binds it at this instance.
        let recorded = function_call
            .argument_ids
            .first()
            .and_then(|receiver_id| self.expr_type_id(*receiver_id))
            .and_then(field_of)
            .map(|field| self.resolve_type_id(field))
            .filter(|field| {
                !matches!(
                    self.program.type_id_to_type_map.get(field),
                    Some(Type::Generic(_))
                )
            });
        let field = recorded.or_else(|| {
            let Some(Expr::Local(callee)) = self.program.entity_map.get(&function_call.subject_id)
            else {
                return None;
            };

            let receiver_parameter = self
                .program
                .external_functions
                .get(callee)?
                .parameters
                .first()?;
            let own = field_of(self.program.parameters.get(receiver_parameter)?.type_id)?;
            let Some(Type::Generic(own)) = self.program.type_id_to_type_map.get(&own) else {
                return Some(own);
            };
            let substitution = self
                .program
                .method_call_substitution
                .get(&call_expr_id)
                .or_else(|| self.program.method_call_substitution.get(call_id))?;
            Some(self.resolve_type_id(*substitution.get(own)?))
        });
        field.is_some_and(|field| self.resolves_to_scalar_view_pointee(field))
    }

    /// B711: the field positions of a key subscript's index when it is written
    /// as a key LITERAL (`s[Task.meta.owner]`): the place is then a plain field
    /// chain, emitted as `s.x` would be. `None` for a key held in a value.
    fn key_literal_positions(&self, index_id: Id) -> Option<Vec<usize>> {
        self.key_literal_steps(index_id)?
            .iter()
            .map(|step| step.field().map(|(_, index)| index))
            .collect()
    }

    /// B711 S1c: where a `TupleKey` subscript's element sits in its subject's
    /// FLAT array at this instance (tuples store flat, so a position's slot is
    /// a property of the whole tuple type, as `get` reads it): the offset, as
    /// an expression over the key's position `key[0]` — the position itself
    /// where every element is one slot, else a lookup in the layout's offsets
    /// — and, for an element that is itself a tuple, its width. `None` when
    /// the subscript is through no tuple key.
    fn tuple_key_slot(
        &mut self,
        subject_id: Id,
        index_id: Id,
        key: js::Node<'src>,
    ) -> Option<(js::Node<'src>, Option<usize>)> {
        let subscript_id = *self.program.tuple_key_subscripts.get(&index_id)?;
        let at = js::Node::PropertyIndex(
            Box::new(key),
            Box::new(js::Node::Number("0".to_string(), None)),
        );
        let positions = self
            .expr_type_id(subject_id)
            .and_then(|type_id| self.tuple_positions(type_id));
        let offset = match positions {
            Some(positions)
                if positions
                    .iter()
                    .enumerate()
                    .any(|(at, (offset, width, _))| *width != 1 || *offset != at) =>
            {
                js::Node::PropertyIndex(
                    Box::new(js::Node::Array(
                        positions
                            .iter()
                            .map(|(offset, _, _)| js::Node::Number(offset.to_string(), None))
                            .collect(),
                    )),
                    Box::new(at),
                )
            }
            _ => at,
        };
        let element_width = self
            .expr_type_id(subscript_id)
            .map(|type_id| self.resolve_type_id(type_id))
            .filter(|type_id| {
                matches!(
                    self.program.type_id_to_type_map.get(type_id),
                    Some(Type::Tuple(..))
                )
            })
            .map(|type_id| self.flat_width(type_id));
        Some((offset, element_width))
    }

    /// `(($tuple, $offset[, $value]) => body)(tuple, offset[, value])`: a body
    /// that reads its tuple and offset more than once, evaluating each once.
    fn over_tuple_and_offset(
        tuple: js::Node<'src>,
        offset: js::Node<'src>,
        value: Option<js::Node<'src>>,
        body: impl FnOnce(js::Node<'src>, js::Node<'src>, Option<js::Node<'src>>) -> Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let names = ["$tuple", "$offset", "$value"];
        let count = if value.is_some() { 3 } else { 2 };
        let local = |name: &str| js::Node::Local(name.to_string());
        let body = body(
            local(names[0]),
            local(names[1]),
            value.is_some().then(|| local(names[2])),
        );
        let mut arguments = vec![tuple, offset];
        arguments.extend(value);
        js::Node::Call(
            Box::new(js::Node::Closure(js::Closure {
                parameters: names[..count]
                    .iter()
                    .map(|name| js::Parameter {
                        name: name.to_string(),
                    })
                    .collect(),
                body,
                is_async: false,
                origin: None,
            })),
            arguments,
        )
    }

    /// `subject[i0][i1]..` over the given positions.
    fn field_chain(subject: js::Node<'src>, positions: &[usize]) -> js::Node<'src> {
        positions.iter().fold(subject, |place, index| {
            js::Node::PropertyIndex(
                Box::new(place),
                Box::new(js::Node::Number(index.to_string(), None)),
            )
        })
    }

    /// B711: `s[k]` read — the field the key's steps reach. Never fails: a key
    /// always names a real field.
    fn key_subscript_read(
        &mut self,
        subject_id: Id,
        index_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let subject = self
            .walk_entity(subject_id, block)
            .unwrap_or(js::Node::Void);
        if let Some(positions) = self.key_literal_positions(index_id) {
            return Self::field_chain(subject, &positions);
        }
        let key = self.walk_entity(index_id, block).unwrap_or(js::Node::Void);
        if let Some(slot) = self.tuple_key_slot(subject_id, index_id, key.clone()) {
            return match slot {
                (offset, None) => js::Node::PropertyIndex(Box::new(subject), Box::new(offset)),
                // An element that is itself a tuple is its slots, copied out.
                (offset, Some(width)) => {
                    Self::over_tuple_and_offset(subject, offset, None, |tuple, offset, _| {
                        vec![js::Node::Return(Box::new(js::Node::Call(
                            Box::new(js::Node::Property(Box::new(tuple), "slice".to_string())),
                            vec![
                                offset.clone(),
                                js::Node::Binary(
                                    BinaryOp::Add,
                                    Box::new(offset),
                                    Box::new(js::Node::Number(width.to_string(), None)),
                                ),
                            ],
                        )))]
                    })
                }
            };
        }
        if let Some(step) = self.door_key_step(index_id) {
            self.used_helpers.insert("__key_at");
            self.used_helpers.insert("__key_at_step");
            return js::Node::Call(
                Box::new(js::Node::Local("__key_at_step".to_string())),
                vec![subject, key, step],
            );
        }
        self.used_helpers.insert("__key_at");
        js::Node::Call(
            Box::new(js::Node::Local("__key_at".to_string())),
            vec![subject, key],
        )
    }

    /// B711: `s[k] = v`.
    fn key_subscript_write(
        &mut self,
        subject_id: Id,
        index_id: Id,
        value: js::Node<'src>,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let subject = self
            .walk_entity(subject_id, block)
            .unwrap_or(js::Node::Void);
        if let Some(positions) = self.key_literal_positions(index_id) {
            return js::Node::Assignment(
                Box::new(Self::field_chain(subject, &positions)),
                Box::new(value),
            );
        }
        let key = self.walk_entity(index_id, block).unwrap_or(js::Node::Void);
        if let Some(slot) = self.tuple_key_slot(subject_id, index_id, key.clone()) {
            return match slot {
                (offset, None) => js::Node::Assignment(
                    Box::new(js::Node::PropertyIndex(Box::new(subject), Box::new(offset))),
                    Box::new(value),
                ),
                // An element that is itself a tuple writes each of its slots.
                (offset, Some(width)) => Self::over_tuple_and_offset(
                    subject,
                    offset,
                    Some(value),
                    |tuple, offset, value| {
                        let value = value.unwrap_or(js::Node::Void);
                        let mut body: Vec<js::Node<'src>> = (0..width)
                            .map(|slot| {
                                js::Node::Assignment(
                                    Box::new(js::Node::PropertyIndex(
                                        Box::new(tuple.clone()),
                                        Box::new(js::Node::Binary(
                                            BinaryOp::Add,
                                            Box::new(offset.clone()),
                                            Box::new(js::Node::Number(slot.to_string(), None)),
                                        )),
                                    )),
                                    Box::new(js::Node::PropertyIndex(
                                        Box::new(value.clone()),
                                        Box::new(js::Node::Number(slot.to_string(), None)),
                                    )),
                                )
                            })
                            .collect();
                        body.push(js::Node::Return(Box::new(value)));
                        body
                    },
                ),
            };
        }
        self.used_helpers.insert("__key_put");
        js::Node::Call(
            Box::new(js::Node::Local("__key_put".to_string())),
            vec![subject, key, value],
        )
    }

    /// B711: `&mut s[k]` at a SCALAR field — the existing `(base, key)` view
    /// pair: the struct holding the field, and the field's position in it.
    fn key_subscript_view(
        &mut self,
        subject_id: Id,
        index_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let subject = self
            .walk_entity(subject_id, block)
            .unwrap_or(js::Node::Void);
        if let Some(positions) = self.key_literal_positions(index_id)
            && let Some((last, parents)) = positions.split_last()
        {
            return js::Node::Array(vec![
                Self::field_chain(subject, parents),
                js::Node::Number(last.to_string(), None),
            ]);
        }
        let key = self.walk_entity(index_id, block).unwrap_or(js::Node::Void);
        // A scalar element of a tuple is a slot of its flat array, as `&mut
        // t.1` is (B453).
        if let Some((offset, _)) = self.tuple_key_slot(subject_id, index_id, key.clone()) {
            return js::Node::Array(vec![subject, offset]);
        }
        if let Some(step) = self.door_key_step(index_id) {
            self.used_helpers.insert("__key_view");
            self.used_helpers.insert("__key_view_at");
            return js::Node::Call(
                Box::new(js::Node::Local("__key_view_at".to_string())),
                vec![subject, key, step],
            );
        }
        self.used_helpers.insert("__key_view");
        js::Node::Call(
            Box::new(js::Node::Local("__key_view".to_string())),
            vec![subject, key],
        )
    }

    /// B711 S2b: whether `parameter_id` is the key of a `[field_syntax]`
    /// method — the door every field-syntax read calls, std's store handles'
    /// among them. Its body reads the key through subscripts inside the
    /// closures it hands back, at every read of the handle, so the key's one
    /// step is resolved once at entry ([`Self::parameter_entry_preludes`]).
    fn is_door_key(&self, parameter_id: Id) -> bool {
        if self.program.field_syntax_methods.is_empty() {
            return false;
        }
        let surface = self.program.field_syntax();
        let Some(parameter) = self.program.parameters.get(&parameter_id) else {
            return false;
        };
        self.program.field_syntax_methods.iter().any(|(_, member)| {
            surface.function_of(*member) == Some(parameter.function_id)
                && self
                    .program
                    .functions
                    .get(&parameter.function_id)
                    .and_then(|function| function.parameters.get(1))
                    == Some(&parameter_id)
        })
    }

    /// B711 S2b: whether some key subscript's index is `binding` read as
    /// itself — a door that only stores or composes its key (a cursor's
    /// `then`) resolves no step.
    fn subscripts_through(&self, binding: Id) -> bool {
        self.program.key_subscripts.iter().any(|subscript| {
            matches!(
                self.program.entity_map.get(subscript),
                Some(Expr::Index(_, index))
                    if matches!(self.program.entity_map.get(index), Some(Expr::Local(read)) if *read == binding)
            )
        })
    }

    /// B711 S2b: the entry-resolved step of a door's key, when a subscript's
    /// index is that key read as itself: `{key}$step`, the field's position
    /// for a one-step key and `-1` for a path, which the helpers walk.
    fn door_key_step(&mut self, index_id: Id) -> Option<js::Node<'src>> {
        let Some(&Expr::Local(binding)) = self.program.entity_map.get(&index_id) else {
            return None;
        };
        if !self.is_door_key(binding) {
            return None;
        }
        Some(js::Node::Local(format!(
            "{}$step",
            self.ng.name_for(binding)
        )))
    }

    fn walk_entity(&mut self, id: Id, block: &mut Vec<js::Node<'src>>) -> Option<js::Node<'src>> {
        // B462: a tuple variant standing for a closure is its eta-expansion,
        // `(a, b) => variant(a, b)`, built at the site.
        if let Some(&(enum_id, variant_index, arity, _)) = self.program.variant_coercions.get(&id) {
            let names: Vec<String> = (0..arity).map(|_| self.ng.next_name()).collect();
            let data = names
                .iter()
                .map(|name| js::Node::Local(name.clone()))
                .collect();
            let value = self.variant_value(enum_id, variant_index, data);
            return Some(js::Node::Closure(js::Closure {
                parameters: names
                    .into_iter()
                    .map(|name| js::Parameter { name })
                    .collect(),
                body: vec![js::Node::Return(Box::new(value))],
                is_async: false,
                origin: None,
            }));
        }
        let node = self.walk_entity_seams(id, block)?;
        // M165: an `Option` landing at an `any` position is its payload or
        // `null` there, as `Any::from` makes it natively — the value a
        // `List<any>` bind list hands SQLite.
        if let Some(&depth) = self.program.any_option_coercions.get(&id) {
            self.used_helpers.insert("__any_option");
            return Some(js::Node::Call(
                Box::new(js::Node::Local("__any_option".to_string())),
                vec![node, js::Node::Number(depth.to_string(), None)],
            ));
        }
        // B340 Q1: a `Callable` value in a closure-typed position. A struct is
        // a plain JS array — it cannot be applied — so the coercion IS the
        // wrapping closure, built here around the finished value so the copy
        // seams below have already run on the receiver. Outermost on purpose:
        // what the position receives is the function, and what the function
        // closes over is whatever the seams decided the value is.
        if let Some(&(arity, type_id)) = self.program.callable_coercions.get(&id) {
            if let Some(wrapped) = self.wrap_callable_coercion(type_id, arity, node.clone()) {
                return Some(wrapped);
            }
            return Some(node);
        }
        // A124 R3: a concrete value landing in a `dyn`-typed position. Built
        // here for the reason the `Callable` wrap above is: this is where the
        // finished value is, after the copy seams have run on it, and what the
        // position receives is the pair.
        if let Some((subject_type_id, trait_id, trait_arguments)) =
            self.program.dyn_coercions.get(&id).cloned()
        {
            // B412: a site erasing the enclosing declaration's own parameter
            // may be instantiated at an OBJECT (a `dyn Source<T>` handed to a
            // generic), and an object landing in a `dyn` position is already
            // the pair — wrapping it again would nest one inside the other.
            if matches!(
                self.program
                    .type_id_to_type_map
                    .get(&self.resolve_type_id(subject_type_id)),
                Some(Type::Dyn(..))
            ) {
                return Some(node);
            }
            let vtable = self.emit_vtable(subject_type_id, trait_id, &trait_arguments);
            return Some(js::Node::Array(vec![node, js::Node::Local(vtable)]));
        }
        // B430: a built tuple at a tuple-of-objects position is re-built by
        // projection, each object element paired with its table —
        // `((t) => [[t[0], vtable], t[1]])(value)`. An arrow applied in place
        // rather than a hoisted `const`, so the value is evaluated exactly once
        // and exactly where it was written, among its sibling arguments.
        if let Some(elements) = self.program.dyn_tuple_coercions.get(&id).cloned() {
            let tuple = self.ng.next_name();
            let projected: Vec<js::Node<'src>> = elements
                .iter()
                .enumerate()
                .map(|(index, element)| {
                    let read = js::Node::PropertyIndex(
                        Box::new(js::Node::Local(tuple.clone())),
                        Box::new(js::Node::Number(index.to_string(), None)),
                    );
                    match element {
                        Some((subject_type_id, trait_id, trait_arguments))
                            if !matches!(
                                self.program
                                    .type_id_to_type_map
                                    .get(&self.resolve_type_id(*subject_type_id)),
                                Some(Type::Dyn(..))
                            ) =>
                        {
                            let vtable =
                                self.emit_vtable(*subject_type_id, *trait_id, trait_arguments);
                            js::Node::Array(vec![read, js::Node::Local(vtable)])
                        }
                        _ => read,
                    }
                })
                .collect();
            return Some(js::Node::Call(
                Box::new(js::Node::Closure(js::Closure {
                    parameters: vec![js::Parameter { name: tuple }],
                    body: vec![js::Node::Return(Box::new(js::Node::Array(projected)))],
                    is_async: false,
                    origin: None,
                })),
                vec![node],
            ));
        }
        Some(node)
    }

    /// The wrapping closure a recorded `Callable` coercion lowers to (B340 Q1):
    /// `(a, b) => <call>(<value>, a, b)`, with `call` resolved against the
    /// value's own type through the same dispatch every method call uses — so a
    /// coerced `Callable` and a written `x.call(a, b)` reach the same emitted
    /// member, including a generic impl's instance.
    ///
    /// `None` when `call` does not resolve: the analyzer admitted the coercion,
    /// so that cannot happen for a program that compiled, and falling back to
    /// the bare value keeps a compiler bug a wrong answer rather than a panic.
    fn wrap_callable_coercion(
        &mut self,
        type_id: TypeId,
        arity: usize,
        value: js::Node<'src>,
    ) -> Option<js::Node<'src>> {
        let parameters: Vec<js::Parameter> = (0..arity)
            .map(|_| js::Parameter {
                name: self.ng.next_name(),
            })
            .collect();
        let mut arguments = Vec::with_capacity(arity + 1);
        arguments.push(value);
        arguments.extend(
            parameters
                .iter()
                .map(|parameter| js::Node::Local(parameter.name.clone())),
        );
        let dispatch = self.resolve_dispatch_with(type_id, "call", &[], None)?;
        let call = self.emit_dispatch(dispatch, arguments, None);
        Some(js::Node::Closure(js::Closure {
            parameters,
            body: vec![js::Node::Return(Box::new(call))],
            is_async: false,
            origin: None,
        }))
    }

    /// [`Self::walk_entity`] without B340's coercion wrap: the value itself,
    /// through the ownership seams (a lifted resource temporary, a scalar view
    /// read, a return-position copy).
    fn walk_entity_seams(
        &mut self,
        id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Option<js::Node<'src>> {
        let node = self.walk_entity_inner(id, block)?;
        // E257 S5's mark first, so it wraps the user's call and not the copy
        // seams around it (B577's payload read below is such a seam).
        let node = self.mark_call(id, node);
        let node = self.read_out_a_payload_view(id, node);
        // C11 (`temporary-drop.md`): a resource value that is neither bound nor
        // moved is owned by its STATEMENT. It has no name of its own, so it is
        // given one here — a minted `const` at the statement's position — and
        // the emitter closes a `finally` around the rest of the statement. This
        // runs before the copy seams below on purpose: a resource never copies
        // (R1), so it can take neither, and a lifted temporary must not be
        // wrapped by them either.
        if let Some(&type_id) = self.program.resource_temporaries.get(&id) {
            return Some(self.lift_resource_temporary(type_id, node, block));
        }
        // B108: the same seam for a leaf whose runtime representation is a
        // scalar `(base, key)` view — a `&mut i32` parameter forwarded straight
        // out, a scalar `borrows` call, a generic `&T` at a scalar
        // instantiation. `__clone` cannot collapse a pair (and the type filter
        // rightly kept scalars out of `return_clone_sites`); a scalar's copy IS
        // its read (B81), so the crossing emits the read.
        if self.program.return_view_reads.contains(&id) && self.emits_scalar_view_pair(id) {
            return Some(self.emit_scalar_view_read(id, node, block));
        }
        // Rule 1's return clause: a tail/`ret` leaf that hands back a place the
        // body does not own copies HERE, where the place itself is emitted, so
        // that a tail `if`/`match` copies only in the arms that owe it. Keyed by
        // a map of its own, so a leaf that is also a `clone_sites` entry (it
        // never is — one expression, one syntactic position) could not be
        // wrapped twice.
        if self.copy_applies(self.program.return_clone_sites.get(&id)) {
            self.used_helpers.insert("__clone");
            return Some(js::Node::Call(
                Box::new(js::Node::Local("__clone".to_string())),
                vec![node],
            ));
        }
        Some(node)
    }

    fn walk_entity_inner(
        &mut self,
        id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Option<js::Node<'src>> {
        // A `const` expression's computed value replaces the whole subtree —
        // in-place serialization (const-eval.md §1). The const world itself is
        // lowered with the results map still empty for the expression being
        // evaluated, so this arm never short-circuits an evaluation.
        if !self.emitting_snapshots.contains(&id)
            && let Some(value) = self.program.const_results.get(&id).cloned()
        {
            return Some(self.const_value_node(&value, block));
        }
        // An expression already evaluated into a temp (B105) names the temp: the
        // whole point is that the second occurrence does not run it again.
        if let Some(hoisted) = self.hoisted_values.get(&id) {
            return Some(hoisted.clone());
        }
        let entity = self.program.entity_map.get(&id).unwrap();
        // B740: a read of an `Option`-flavoured hidden context parameter that
        // stands where the bare value is wanted takes the `Some`'s payload —
        // `[0, value]`, slot 1. The context pass records one only where every
        // entry handed `Some`.
        if self.program.context_unwrapped_reads.contains(&id)
            && let Expr::Local(parameter) = entity
        {
            let parameter = *parameter;
            self.referenced_globals.insert(parameter);
            return Some(js::Node::PropertyIndex(
                Box::new(js::Node::Local(self.ng.name_for(parameter))),
                Box::new(js::Node::Number("1".to_string(), None)),
            ));
        }

        Some(match entity {
            Expr::Error => unreachable!(),
            // A macro-name marker: never a value (the analyzer rejects value
            // uses); reached only as an inert statement — emit nothing.
            Expr::Macro => js::Node::Void,
            // An ascription (B571) evaluates exactly its value: the type it
            // names was checked, and any coercion it asked for is recorded at
            // the value's own id, which `walk_entity` applies.
            Expr::Ascribe(inner) => return self.walk_entity(*inner, block),
            Expr::TupleComprehension(bindings, body_id) => {
                // A flat tuple is a JS array, so the comprehension lowers to a
                // runtime `source.map((x) => body)` — arity-independent, no
                // monomorphization needed. The binder is the closure parameter.
                //
                // B397: ...unless an element is itself a TUPLE, which storage
                // FLATTENS (types.md §5.9): a source element then spans several
                // slots of the array `.map` walks one slot at a time, and a
                // tuple-valued body result must SPLICE into the result rather
                // than nest in it. That instance is emitted unrolled — see
                // `unrolled_comprehension`.
                if bindings.len() > 1 {
                    let (bindings, body_id) = (bindings.clone(), *body_id);
                    return Some(self.zipped_comprehension(id, &bindings, body_id, block));
                }
                let ((binder_id, source_id), body_id) = (bindings[0], *body_id);
                if let Some(unrolled) =
                    self.unrolled_comprehension(id, binder_id, source_id, body_id, block)
                {
                    return Some(unrolled);
                }
                let source = self.walk_entity(source_id, block).unwrap_or(js::Node::Void);
                let parameter_name = self.ng.name_for(binder_id);
                let mut body = Vec::new();
                if let Some(value) = self.walk_entity(body_id, &mut body) {
                    body.push(js::Node::Return(Box::new(value)));
                }
                let closure = js::Node::Closure(js::Closure {
                    parameters: vec![js::Parameter {
                        name: parameter_name,
                    }],
                    body,
                    is_async: false,
                    origin: None,
                });
                js::Node::Call(
                    Box::new(js::Node::Property(Box::new(source), "map".to_string())),
                    vec![closure],
                )
            }
            Expr::Void => js::Node::Void,
            // B711 S3b: a literal with a value step is built where it is
            // written; one without is its hoisted constant.
            Expr::Key(steps) if crate::analyzer::key_operands(steps).next().is_some() => {
                let steps = steps.clone();
                self.emit_key_value(&steps, block)
            }
            Expr::Key(steps) => js::Node::Local(self.emit_key_literal(steps)),
            Expr::Null => js::Node::Null,
            Expr::Bool(x) => js::Node::Bool(*x),
            // array-lengths.md §5.3: a length parameter read as a value is the
            // number this instance binds it to.
            Expr::LengthValue(length) => {
                let length = self.array_length_or_report(*length, id);
                js::Node::Number(length.to_string(), None)
            }
            Expr::Number(whole, fraction, suffix) => {
                // `n`-suffixed literals are JS BigInts (`5n`); other suffixes
                // only affect typing and are dropped in the output. B404: an
                // UNSUFFIXED integer literal its context typed `BigInt` (`tb(3)`
                // for `fun tb(v: BigInt)`, `let b: BigInt = 7`) is a BigInt too —
                // written as a JS number it met `v + 1n` and threw "Cannot mix
                // BigInt and other types".
                let typed_bigint = suffix.is_none()
                    && fraction.is_none()
                    && self
                        .program
                        .expr_type_ids
                        .get(&id)
                        .and_then(|type_id| self.program.type_id_to_type_map.get(type_id))
                        .is_some_and(|type_| {
                            matches!(type_, Type::Struct(struct_id, _)
                                if self.program.structs.get(struct_id)
                                    .is_some_and(|struct_| struct_.name == "BigInt"))
                        });
                let whole = if matches!(*suffix, Some("n")) || typed_bigint {
                    format!("{whole}n")
                } else {
                    whole.to_string()
                };
                js::Node::Number(whole, fraction.map(|x| x.to_string()))
            }
            Expr::String(x) => js::Node::String(crate::lexing::unescape_string(x)),
            // debugging.md S0: a `[track_caller]` call's location argument —
            // `std::debug::Location` is its text on this backend.
            Expr::CallerLocation(anchor) => {
                js::Node::String(std::borrow::Cow::Owned(self.program.site_location(*anchor)))
            }
            // A triple-quoted string: RAW (no escape interpretation), trimmed
            // to its content; the analyzer already validated, so an error here
            // is unreachable and degrades to "".
            Expr::MultilineString(x) => js::Node::String(std::borrow::Cow::Owned(
                crate::util::trim_multiline_string(x).unwrap_or_default(),
            )),
            Expr::Struct(_) => {
                return None;
            }
            Expr::Enum(_) => {
                return None;
            }
            Expr::Trait(_) => {
                return None;
            }
            Expr::Impl(_) => {
                return None;
            }
            Expr::ExternalFunction(_) => {
                return None;
            }
            Expr::Generic(_) => {
                return None;
            }
            // A `fun` DECLARATION, like the `struct`/`enum`/`trait`/`impl`
            // declarations above it — including one nested in another function's
            // body, which is the only way a `fun` reaches this walk. Emission is
            // demand-driven from the roots: a call to it (or a reference to it
            // as a value, through `Expr::Local` below) emits it once, at module
            // level, keyed on its id. Emitting the body here too produced the
            // same function TWICE (B71) — nested and hoisted, identical bodies,
            // the inner shadowing the outer. A `fun` captures nothing, so where
            // it is written is a scoping question the name generator already
            // answers and not an emission one.
            Expr::Function(_) => {
                return None;
            }
            // An enum value is an array whose first element identifies the
            // variant; a bare (data-less) variant is just `[index]`. `bool` is
            // the exception — it lowers to a native boolean.
            Expr::EnumVariant(enum_id, variant_index) => {
                self.variant_value(*enum_id, *variant_index, Vec::new())
            }
            Expr::Local(id) => {
                // G24: inside a snapshot's body, a binding the closure closed
                // over IS its compile-time value — baked, not read.
                if let Some(captured) = self.const_capture_values.get(id) {
                    return Some(captured.clone());
                }
                self.referenced_globals.insert(*id);
                // A capture from an `is` test aliases the subject's payload slot.
                if let Some(accessor) = self.is_bindings.get(id) {
                    let accessor = accessor.clone();
                    if let Some(reads) = self.is_binding_reads.as_mut() {
                        reads.insert(*id);
                    }
                    return Some(accessor);
                }
                // A reference to a data-less variant (e.g. `None`) is the
                // variant value itself, not a named binding.
                if let Some(Expr::EnumVariant(enum_id, variant_index)) =
                    self.program.entity_map.get(id)
                {
                    return Some(self.variant_value(*enum_id, *variant_index, Vec::new()));
                }
                // A reference to a named function as a VALUE (backlog B20,
                // proposal/fn-coercion.md): the function object itself is the
                // value — ensure it's emitted and name it, exactly as a call
                // subject would.
                if let Some(Expr::Function(function_id)) = self.program.entity_map.get(id) {
                    let function_id = *function_id;
                    self.ensure_function_emitted(function_id);
                    return Some(js::Node::Local(self.ng.name_for(function_id)));
                }
                // lazy.md §1/§2: the binding holds a memo cell, so a READ of it
                // is a force. This is the whole of "the parameter reads as a
                // plain `T` — fully transparent": every use in the body goes
                // through here, and the first one to run evaluates the thunk.
                // The two positions that must NOT force — a forward into
                // another lazy position, and the cell's own declaration — never
                // reach this arm (`lazy_argument` intercepts the first,
                // `Expr::Parameter` / the binding emission the second).
                // M81: a lazy PARAMETER every call site filled inertly holds
                // the plain value, not a cell, so its reads must not force.
                if self.program.lazy_cells.contains(id)
                    && !self.program.lazy_eager_parameters.contains(id)
                {
                    self.used_helpers.insert("__force");
                    return Some(js::Node::Call(
                        Box::new(js::Node::Local("__force".to_string())),
                        vec![js::Node::Local(self.ng.name_for(*id))],
                    ));
                }
                // A boxed scalar local reads through its cell's slot 0.
                if self.local_is_boxed(*id) {
                    return Some(js::Node::PropertyIndex(
                        Box::new(js::Node::Local(self.ng.name_for(*id))),
                        Box::new(js::Node::Number("0".to_string(), None)),
                    ));
                }
                js::Node::Local(self.ng.name_for(*id))
            }
            Expr::Field(subject_id, _struct_id, field_index) => {
                let subject = self
                    .walk_entity(*subject_id, block)
                    .unwrap_or(js::Node::Void);
                js::Node::PropertyIndex(
                    Box::new(subject),
                    Box::new(js::Node::Number(field_index.to_string(), None)),
                )
            }
            // `pair.0` — tuples store flat: a width-1 element reads its slot,
            // a tuple-typed element reslices its region (like destructuring).
            // Offset and width come from the recorded path under this
            // instance's substitution (B310), not from the analyzer's
            // generic-body answer.
            Expr::TupleIndex(subject_id, offset, width) => {
                let (offset, width) = self.tuple_index_slot(id, (*offset, *width));
                let subject = self
                    .walk_entity(*subject_id, block)
                    .unwrap_or(js::Node::Void);
                if width == 1 {
                    js::Node::PropertyIndex(
                        Box::new(subject),
                        Box::new(js::Node::Number(offset.to_string(), None)),
                    )
                } else {
                    js::Node::Call(
                        Box::new(js::Node::Property(Box::new(subject), "slice".to_string())),
                        vec![
                            js::Node::Number(offset.to_string(), None),
                            js::Node::Number((offset + width).to_string(), None),
                        ],
                    )
                }
            }
            // `list[i]` — the checked read (`__at`): an out-of-bounds subscript
            // panics; `get` is the total, Option-returning form.
            Expr::Index(subject_id, index_id) if self.program.key_subscripts.contains(&id) => {
                let (subject_id, index_id) = (*subject_id, *index_id);
                self.key_subscript_read(subject_id, index_id, block)
            }
            Expr::Index(subject_id, index_id) => {
                let subject = self
                    .walk_entity(*subject_id, block)
                    .unwrap_or(js::Node::Void);
                let index = self.walk_entity(*index_id, block).unwrap_or(js::Node::Void);
                let location = self.subscript_location(id, block);
                self.used_helpers.insert("__at");
                js::Node::Call(
                    Box::new(js::Node::Local("__at".to_string())),
                    vec![subject, index, location],
                )
            }
            Expr::Call(id) => {
                let function_call = self.program.function_calls.get(id).unwrap().clone();
                let value_positions = self.by_value_argument_positions(function_call.subject_id);
                // F138: an argument rooted at a captured `mut` binding is read
                // after the later arguments, as natively (spec §6.9).
                let late = self.arguments_read_late(*id, &function_call);
                // B452: in source order, an argument that needs statements
                // spilling the ones before it.
                let args = self
                    .walk_siblings_reading_late(
                        &function_call.argument_ids,
                        &late,
                        block,
                        |this, arg, block| {
                            // B444/B685: whether the parameter here takes a VALUE.
                            let by_value = function_call
                                .argument_ids
                                .iter()
                                .position(|argument| *argument == arg)
                                .and_then(|position| value_positions.get(position))
                                .is_some_and(|by_value| *by_value);
                            // lazy.md §1: an argument standing in a `lazy` position
                            // is not evaluated here at all — it is packaged, or it
                            // forwards a cell it already holds. Both answers are
                            // built whole, so neither passes through `maybe_clone`:
                            // a memo cell is an identity, and copying one would give
                            // the callee a second memo of the same thunk.
                            if let Some(cell) = this.lazy_argument(arg, by_value) {
                                return Some(cell);
                            }
                            // B505: a receiver a `&self`/`&mut self` borrows
                            // implicitly is the view the written `&receiver`
                            // would be — a pair, when it is a scalar here.
                            if this.program.receiver_views.contains(&arg)
                                && this.value_resolves_to_scalar(arg)
                            {
                                return Some(this.scalar_view_of_place(arg, block));
                            }
                            // F135 (spec §6.7: `read()` copies where it is
                            // evaluated): a `&` of a cell's read that a later
                            // argument writes in place lends a COPY — the
                            // analyzer marks the read place, under the `&`.
                            if let Some(&Expr::Reference(operand, false)) =
                                this.program.entity_map.get(&arg)
                                && this.program.clone_sites.contains_key(&operand)
                                && !this.emits_scalar_view_ref(arg, operand)
                            {
                                let node = this.walk_entity(operand, block)?;
                                return Some(this.maybe_clone(operand, node));
                            }
                            // An argument to an `own` parameter is copied (marked in
                            // `clone_sites`), like a binding copy.
                            //
                            // B444: a scalar view handed to a BY-VALUE parameter
                            // is read through — the callee wants the value. B685:
                            // a written `&place` there too (`walk_value_read`).
                            let node = if by_value {
                                this.walk_value_read(arg, block)?
                            } else {
                                this.walk_entity(arg, block)?
                            };
                            Some(this.maybe_clone(arg, node))
                        },
                    )
                    .into_iter()
                    .map(|(_, node)| node)
                    .collect::<Vec<_>>();

                // `T::member()` inside a monomorphized body: dispatch directly
                // to the concrete type's member that `T` is bound to here.
                if let Some(GenericDispatch::OnConstraint(constraint_id, member_name)) = self
                    .program
                    .generic_dispatch
                    .get(&function_call.subject_id)
                    .copied()
                    && let Some(&concrete_type_id) = self.current_substitution.get(&constraint_id)
                {
                    let own_values = self
                        .program
                        .own_generic_call_bindings
                        .get(id)
                        .cloned()
                        .unwrap_or_default();
                    // A static's trait was recorded against the ACCESSOR
                    // (the call id wasn't known at resolution).
                    let preferred = self
                        .program
                        .bound_dispatch_traits
                        .get(id)
                        .or_else(|| {
                            self.program
                                .bound_dispatch_traits
                                .get(&function_call.subject_id)
                        })
                        .cloned();
                    if let Some(dispatch) = self.resolve_dispatch_with(
                        concrete_type_id,
                        member_name,
                        &own_values,
                        preferred,
                    ) {
                        return Some(self.emit_dispatch(dispatch, args, Some(*id)));
                    }
                }

                // A124 R3: `a.member()` where `a` is a TRAIT OBJECT. Nothing
                // is resolved here — that is the point of erasure — so the
                // call reads the member out of the pair's own table. The
                // receiver is argument 0 and is read TWICE (once for the
                // table, once for the value), so a receiver that is not a
                // pure read is bound first; see `emit_object_call`.
                if let Some(member_name) = self.program.dyn_method_calls.get(id).copied() {
                    let call = self.emit_object_call(member_name, args);
                    // The DECLARATION's asyncness is the call's (§5 (i)): the
                    // call is emitted once for every value the object holds.
                    let declared_async = matches!(
                        self.program.entity_map.get(&function_call.subject_id),
                        Some(Expr::Local(member_id))
                            if self.program.async_functions.contains(member_id)
                    );
                    return Some(if declared_async {
                        js::Node::Await(Box::new(call))
                    } else {
                        call
                    });
                }

                // `a.member()` where `a`'s type is a trait-bounded generic `T`:
                // dispatch to the member of the concrete type `T` is bound to at this
                // monomorphization (the instance analogue of the `T::member()` path
                // above). The trait member may be abstract (bodyless), so this can't
                // fall through to a normal emit.
                if let Some(GenericDispatch::OnConstraint(constraint_id, member_name)) =
                    self.program.generic_dispatch.get(id).copied()
                    && let Some(&concrete_type_id) = self.current_substitution.get(&constraint_id)
                {
                    let own_values = self
                        .program
                        .own_generic_call_bindings
                        .get(id)
                        .cloned()
                        .unwrap_or_default();
                    let preferred = self.program.bound_dispatch_traits.get(id).cloned();
                    if let Some(dispatch) = self.resolve_dispatch_with(
                        concrete_type_id,
                        member_name,
                        &own_values,
                        preferred,
                    ) {
                        return Some(self.emit_dispatch(dispatch, args, Some(*id)));
                    }
                }

                // A trait method re-dispatched to the receiver's concrete type: an
                // inherited default called on a concrete value (Gap E, with the
                // type recorded), or a `self`-call inside a default body (no type,
                // dispatched on the type the default is being specialized for).
                if let Some(GenericDispatch::OnType(concrete_type, member_name)) =
                    self.program.generic_dispatch.get(id).copied()
                    && let Some(type_id) = concrete_type.or(self.current_self_type)
                {
                    // A `Trait::member(receiver, ..)` call names the trait to
                    // dispatch on (B57 §3.1) — without it, two traits whose
                    // DEFAULTS share a name both resolve to whichever the
                    // by-name lookup reaches first.
                    let preferred = self.program.bound_dispatch_traits.get(id).cloned();
                    // B566: the call's own-generic values cross to the
                    // default it lands on, as on the bounded route above.
                    let own_values = self
                        .program
                        .own_generic_call_bindings
                        .get(id)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(dispatch) =
                        self.resolve_dispatch_with(type_id, member_name, &own_values, preferred)
                    {
                        return Some(self.emit_dispatch(dispatch, args, Some(*id)));
                    }
                }

                let subject = self
                    .program
                    .entity_map
                    .get(&function_call.subject_id)
                    .unwrap();
                match subject {
                    // B167: an `is`-test capture is a VALUE aliased to the
                    // subject's payload slot — it has no declaration of its
                    // own — so it is not a named callee and must fall to the
                    // value-call arm below, which walks the subject and picks
                    // the alias up from `is_bindings` exactly as READING the
                    // capture does. Without the guard this arm emitted the
                    // binding's source name for a callee nothing ever
                    // declared: `if stored is Some(let f) { f() }` compiled to
                    // `f()` against no `f`, a `ReferenceError` from accepted
                    // vilan. It bit precisely the payloads whose uses ARE
                    // calls — closure-typed ones — which is why an `i32`
                    // payload (read as a value) had always worked, and why
                    // `match`, whose legs DECLARE their captures, worked too.
                    // One alias table, and now every place a local becomes JS
                    // consults it.
                    Expr::Local(target_id) if !self.is_bindings.contains_key(target_id) => {
                        let target_id = *target_id;
                        // Calling a named binding REFERENCES it, exactly as
                        // reading it does (the `Expr::Local` value arm above):
                        // the tree-shake keeps a module-level binding only when
                        // `referenced_globals` holds it, and a call site emitted
                        // as `name(..)` needs the `name` to survive. This arm
                        // reads the subject directly instead of walking it, so
                        // it must record the reference itself — without this, a
                        // module closure reached ONLY by call (`f()`) is dropped
                        // while its call site remains (B31). Non-binding targets
                        // (intrinsics, externs, functions, variants) are filtered
                        // out at the consumption sites, so this is harmless for
                        // them, matching the value arm's unconditional insert.
                        self.referenced_globals.insert(target_id);
                        // A split build's route match: `swap` becomes
                        // `swap_split`, which waits for the arm's chunk before
                        // letting the view advance (`bundle-splitting.md` §2).
                        // Same shape, so the call's own type binding carries
                        // over by position; every argument is emitted unchanged.
                        if let Some((gate_target, preload, source_at)) =
                            self.split_gate_target(*id, target_id)
                        {
                            let call_substitution = self.call_substitution(
                                *id,
                                target_id,
                                &function_call.generic_argument_ids,
                            );
                            let substitution = call_substitution
                                .as_ref()
                                .map(|substitution| {
                                    self.rebind_by_position(target_id, gate_target, substitution)
                                })
                                .unwrap_or_default();
                            // The boot preload takes the same route type, and
                            // `plant_boot_preloads` needs its emitted name — so
                            // it is instantiated here, beside the gate call it
                            // will be planted in front of.
                            let preload_substitution = call_substitution
                                .as_ref()
                                .map(|substitution| {
                                    self.rebind_by_position(target_id, preload, substitution)
                                })
                                .unwrap_or_default();
                            let preload_name = self.emit_instance(preload, &preload_substitution);
                            let name = self.emit_instance(gate_target, &substitution);
                            self.gate_call_names
                                .insert(name.clone(), (preload_name, source_at));
                            return Some(js::Node::Call(Box::new(js::Node::Local(name)), args));
                        }
                        // An external std intrinsic lowers to native JS or a
                        // runtime helper.
                        if let Some(intrinsic) = self.program.intrinsics.get(&target_id).copied() {
                            return Some(self.emit_intrinsic(intrinsic, args, Some(*id)));
                        }
                        // An `[extern]`-bound external lowers to its host (JS)
                        // import/call, method, or property access.
                        if let Some(binding) = self
                            .program
                            .external_functions
                            .get(&target_id)
                            .and_then(|external| external.extern_binding.clone())
                        {
                            // debugging.md S3: a `print` of an aggregate writes the
                            // printer's text, from the value as vilan holds it;
                            // anything else reaches the host as before.
                            let (args, printed) = self.printed_aggregates(
                                target_id,
                                &function_call.argument_ids,
                                args,
                            );
                            let args = if printed {
                                args
                            } else {
                                let args = self.host_arguments(
                                    target_id,
                                    &function_call.argument_ids,
                                    args,
                                );
                                self.number_print_arguments(
                                    target_id,
                                    &function_call.argument_ids,
                                    args,
                                )
                            };
                            let call = self.emit_extern(target_id, binding, args);
                            return Some(self.maybe_await(target_id, call));
                        }
                        // A variant constructor call builds the enum value
                        // directly: `[variant_index, ...data]` (or a native
                        // boolean for `bool`).
                        if let Some(Expr::EnumVariant(enum_id, variant_index)) =
                            self.program.entity_map.get(&target_id)
                        {
                            return Some(self.variant_value(*enum_id, *variant_index, args));
                        }
                        if Some(target_id) == self.program.dbg_fn_id {
                            return Some(self.dbg_call(*id, &function_call.argument_ids, args));
                        }
                        if Some(target_id) == self.program.dbg_stack_fn_id {
                            return Some(self.dbg_stack_call(
                                *id,
                                &function_call.argument_ids,
                                args,
                            ));
                        }
                        if target_id == self.print_fn_id {
                            return Some(js::Node::Call(
                                Box::new(js::Node::Property(
                                    Box::new(js::Node::Local("console".to_string())),
                                    "log".to_string(),
                                )),
                                args,
                            ));
                        }
                        // `panic(msg)` lowers to a thrown error. It's wrapped in
                        // an immediately-invoked arrow so it stays valid in
                        // expression position (e.g. a match leg).
                        if Some(target_id) == self.panic_fn_id {
                            let mut args = args.into_iter();
                            let message = args.next().unwrap_or(js::Node::Void);
                            // debugging.md S0: `track_caller` appended the
                            // site (or the forwarded caller) as the second.
                            let location = args.next().unwrap_or_else(|| {
                                js::Node::String(std::borrow::Cow::Owned(
                                    self.program.site_location(*id),
                                ))
                            });
                            self.used_helpers.insert("__panic");
                            let error = js::Node::Call(
                                Box::new(js::Node::Local("__panic".to_string())),
                                vec![message, location],
                            );
                            return Some(js::Node::Call(
                                Box::new(js::Node::Closure(js::Closure {
                                    parameters: Vec::new(),
                                    body: vec![js::Node::Throw(Box::new(error))],
                                    is_async: false,
                                    origin: None,
                                })),
                                Vec::new(),
                            ));
                        }
                        // `std::debug::caller()` IS its location argument.
                        if Some(target_id) == self.program.caller_fn_id {
                            return Some(args.into_iter().next().unwrap_or_else(|| {
                                js::Node::String(std::borrow::Cow::Owned(
                                    self.program.site_location(*id),
                                ))
                            }));
                        }
                        // `drop(x)` — the std early-teardown sink (destruction.md
                        // §6), rewritten by the concrete argument type at THIS
                        // (possibly monomorphized) site: a resource lowers to its
                        // `__drop` helper (destructor, then fields, reverse order);
                        // data is a no-op that still evaluates the argument for its
                        // effects. Erasure forces the rewrite here — the generic
                        // sink body cannot drop instantiation-conditionally.
                        // `x.value()` on a backed enum IS `x` (backed-enums.md
                        // §3.8): the receiver already holds the backing value
                        // at runtime, so the conversion is the identity and
                        // emits nothing. The generated body — a `match` over
                        // the variants — stays the definition this fold has to
                        // agree with; folded away, it has no callers left and
                        // the tree-shake drops it.
                        if self.program.backed_value_members.contains(&target_id) {
                            return Some(args.into_iter().next().unwrap_or(js::Node::Void));
                        }
                        if Some(target_id) == self.drop_fn_id {
                            let arg_node = args.into_iter().next().unwrap_or(js::Node::Void);
                            let argument_id = function_call.argument_ids.first().copied();
                            let argument_type = argument_id.map(|argument_id| {
                                self.drop_argument_type_id(argument_id)
                                    .map(|type_id| self.resolve_type_id(type_id))
                            });
                            match argument_type {
                                // A resource: its `__drop` helper. Data (no glue
                                // for the type): the no-op consume, which still
                                // evaluates the argument for its effects.
                                Some(Some(type_id)) => match self.ensure_drop_helper(type_id) {
                                    Some(helper) => {
                                        let drop = js::Node::Call(
                                            Box::new(js::Node::Local(helper)),
                                            vec![arg_node.clone()],
                                        );
                                        // B150: the sink no longer takes the
                                        // binding's teardown away with it — the
                                        // scope's `finally` stays, so a panic
                                        // before this line still releases the
                                        // resource. What keeps the fall-through
                                        // path destroying exactly once is the
                                        // other half of the pair: the slot is
                                        // left EMPTY, which is the moved-out
                                        // state `Option.take` writes for the
                                        // same reason, and the `finally` tests
                                        // it. `arg_node` is the very node the
                                        // teardown reads (a local, or a leg's
                                        // payload accessor), so the two cannot
                                        // name different storage.
                                        let empties_slot = argument_id
                                            .and_then(|argument_id| {
                                                self.place_binding_of(argument_id)
                                            })
                                            .is_some_and(|binding| {
                                                self.slot_is_emptied_early(binding)
                                            });
                                        if empties_slot {
                                            block.push(drop);
                                            return Some(js::Node::Assignment(
                                                Box::new(arg_node),
                                                Box::new(js::Node::Null),
                                            ));
                                        }
                                        return Some(drop);
                                    }
                                    None => return Some(arg_node),
                                },
                                // Never-silent (B55's pattern, applied to the sink
                                // by B68): an argument whose type did not resolve
                                // cannot be told apart from data here, so emitting
                                // the bare argument is a leak from a clean compile
                                // — exactly how `drop(f(x))` destroyed nothing for
                                // as long as it did. Report it instead.
                                Some(None) => {
                                    self.unresolved_drop_sinks.push(*id);
                                    return Some(arg_node);
                                }
                                // `drop()` with no argument: an arity error the
                                // analyzer already reported.
                                None => return Some(arg_node),
                            }
                        }
                        // A call to a generic function/method is compiled to a
                        // specialized instance chosen by its concrete type arguments
                        // — no runtime dispatch. The binding comes from whichever
                        // channel carries it (see `call_substitution`); all feed the
                        // one `emit_instance` path. A non-generic call (no binding)
                        // is emitted as a plain function.
                        // Adaptation (async-polymorphism.md A.1): the
                        // analysis routed this call to an adapted instance
                        // (async closure arguments) — emit that instance,
                        // and await it when the instance is async.
                        let adapted_bits = self
                            .current_instance
                            .as_ref()
                            .and_then(|instance| instance.callee_bits.get(id))
                            .cloned()
                            .unwrap_or_default();
                        let name = match self.call_substitution(
                            *id,
                            target_id,
                            &function_call.generic_argument_ids,
                        ) {
                            Some(substitution) => self.emit_instance_with_bits(
                                target_id,
                                &substitution,
                                &adapted_bits,
                            ),
                            None if adapted_bits.is_empty() => {
                                self.ensure_function_emitted(target_id);
                                self.ng.name_for(target_id)
                            }
                            None => {
                                let inherited = self.inherited_substitution(target_id);
                                self.emit_instance_with_bits(target_id, &inherited, &adapted_bits)
                            }
                        };
                        let call = js::Node::Call(Box::new(js::Node::Local(name)), args);
                        if self
                            .current_instance
                            .as_ref()
                            .is_some_and(|instance| instance.awaited_calls.contains(id))
                        {
                            js::Node::Await(Box::new(call))
                        } else {
                            self.maybe_await(target_id, call)
                        }
                    }
                    _ => {
                        let t_subject = self.walk_entity(function_call.subject_id, block).unwrap();
                        let call = js::Node::Call(Box::new(t_subject), args);
                        // A call through an async field or an async-returning
                        // call awaits (J2), as does a call through an ADAPTED
                        // parameter or an instance-async held closure
                        // (async-polymorphism.md A.1).
                        if self.program.awaited_calls.contains(id)
                            || self
                                .current_instance
                                .as_ref()
                                .is_some_and(|instance| instance.awaited_calls.contains(id))
                        {
                            js::Node::Await(Box::new(call))
                        } else {
                            call
                        }
                    }
                }
            }
            Expr::Closure(closure_id) => {
                let closure = self.program.closures.get(closure_id).unwrap();
                let parameters = closure
                    .parameters
                    .iter()
                    .map(|parameter_id| js::Parameter {
                        name: self.ng.name_for(*parameter_id),
                    })
                    .collect::<Vec<_>>();
                let mark = self.pending_temporaries.len();
                let mut body = self.parameter_entry_preludes(&closure.parameters);
                // Tuple-parameter destructures run before the body proper.
                let parameter_destructures = closure.parameter_destructures.clone();
                for destructure_id in parameter_destructures {
                    self.walk_entity(destructure_id, &mut body);
                }
                let value = self.walk_entity(closure.return_, &mut body);
                if let Some(value) = value {
                    self.mark_tail(self.tail_anchor(closure.return_), &mut body);
                    // Same seam as a function body's tail (B152): a divergent
                    // tail is the statement, never a value to `return`.
                    if value.is_divergent() {
                        body.push(value);
                    } else {
                        body.push(js::Node::Return(Box::new(value)));
                    }
                }
                self.seal_pending_temporaries(mark, &mut body);
                self.record_closure_frame(*closure_id);
                js::Node::Closure(js::Closure {
                    parameters,
                    body,
                    is_async: self.program.async_functions.contains(closure_id)
                        || self
                            .current_instance
                            .as_ref()
                            .is_some_and(|instance| instance.async_closures.contains(closure_id)),
                    // G24: the one arrow a `const` result can BE.
                    origin: Some(*closure_id),
                })
            }
            // `async <body>` — the spawn: `__task(async () => { <body> },
            // "<origin>")` constructs the `Task` handle
            // (async-polymorphism.md Part B). `__task` invokes the body
            // closure immediately (eager — it runs to its first suspension at
            // the spawn expression, as before), attaches the absorption
            // handler so the rejection can never surface as a host unhandled
            // rejection, and records the spawn origin for the
            // unobserved-failure report. A spawn the context pass connected
            // to an ambient nursery passes it as the third argument (read
            // from the threaded parameter — unwrapped when the holder is
            // safe-flavored and carries `Option<Nursery>`), registering the
            // task for the nursery's join.
            Expr::Async(closure_id) => {
                self.used_helpers.insert("__task");
                let closure = self
                    .walk_entity(*closure_id, block)
                    .unwrap_or(js::Node::Void);
                let mut arguments = vec![
                    closure,
                    js::Node::String(Cow::Borrowed(self.current_origin.unwrap_or("top level"))),
                ];
                if let Some(&(source_entity, is_option)) =
                    self.program.spawn_nursery_sources.get(&id)
                {
                    let source = self
                        .walk_entity(source_entity, block)
                        .unwrap_or(js::Node::Void);
                    arguments.push(if is_option {
                        self.used_helpers.insert("__nursery_of");
                        js::Node::Call(
                            Box::new(js::Node::Local("__nursery_of".to_string())),
                            vec![source],
                        )
                    } else {
                        source
                    });
                }
                js::Node::Call(Box::new(js::Node::Local("__task".to_string())), arguments)
            }
            // `await <inner>`.
            Expr::Await(inner) => {
                let inner = self.walk_entity(*inner, block).unwrap_or(js::Node::Void);
                js::Node::Await(Box::new(inner))
            }
            // A bare `ret` returns void — emitted as `return;` (the emitter
            // special-cases a `Void` child).
            Expr::FunctionReturn(value) => js::Node::Return(Box::new(
                value
                    .and_then(|value| self.walk_entity(value, block))
                    .unwrap_or(js::Node::Void),
            )),
            // `a?.b.c` (proposal/try-and-lift.md §3–4): evaluate the subject
            // once; a bad tag short-circuits AS-IS; otherwise the continuation
            // runs with the binder aliased to the element, and the result is
            // wrapped back (map) or passed through (flatten).
            Expr::Lift(subject_id, binder_id, continuation_id) => {
                let subject = self
                    .walk_entity(*subject_id, block)
                    .unwrap_or(js::Node::Void);
                // A user `Lift` container: `map_instance(subject, (x) => cont)`
                // — the continuation becomes a closure whose parameter aliases
                // the binder (proposal/try-and-lift.md §4's trait path).
                if let Some(LiftDispatch::Trait {
                    member_id,
                    impl_subject,
                    subject_type_id,
                    own_generic_value,
                }) = self.program.lift_dispatch.get(&id).cloned()
                {
                    let dispatch = self.dispatch_to_member(
                        member_id,
                        impl_subject,
                        subject_type_id,
                        &[own_generic_value],
                    );
                    let Dispatch::Call(member_name, _) = dispatch else {
                        // A Lift impl's members are ordinary vilan methods.
                        return Some(js::Node::Void);
                    };
                    let parameter = self.ng.next_name();
                    self.is_bindings
                        .insert(*binder_id, js::Node::Local(parameter.clone()));
                    let mut closure_body = Vec::new();
                    let value = self
                        .walk_entity(*continuation_id, &mut closure_body)
                        .unwrap_or(js::Node::Void);
                    self.is_bindings.remove(binder_id);
                    closure_body.push(js::Node::Return(Box::new(value)));
                    return Some(js::Node::Call(
                        Box::new(js::Node::Local(member_name)),
                        vec![
                            subject,
                            js::Node::Closure(js::Closure {
                                parameters: vec![js::Parameter { name: parameter }],
                                body: closure_body,
                                is_async: false,
                                origin: None,
                            }),
                        ],
                    ));
                }
                let subject_name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: subject_name.clone(),
                    value: Box::new(subject),
                }));
                let result_name = self.ng.next_name();
                block.push(js::Node::LetVariable(js::Variable {
                    name: result_name.clone(),
                    value: Box::new(js::Node::Null),
                }));
                let bad_body = vec![js::Node::Assignment(
                    Box::new(js::Node::Local(result_name.clone())),
                    Box::new(js::Node::Local(subject_name.clone())),
                )];
                self.is_bindings.insert(
                    *binder_id,
                    js::Node::PropertyIndex(
                        Box::new(js::Node::Local(subject_name.clone())),
                        Box::new(js::Node::Number("1".to_string(), None)),
                    ),
                );
                let mut good_body = Vec::new();
                let value = self
                    .walk_entity(*continuation_id, &mut good_body)
                    .unwrap_or(js::Node::Void);
                self.is_bindings.remove(binder_id);
                let wrapped = match self.program.lift_dispatch.get(&id) {
                    Some(LiftDispatch::Std { flatten: true, .. }) | None => value,
                    Some(LiftDispatch::Std {
                        flatten: false,
                        enum_id,
                    }) => self.variant_value(*enum_id, 0, vec![value]),
                    // Handled by the early trait-path branch above; a region
                    // marker never lands on a chain node.
                    Some(LiftDispatch::Trait { .. } | LiftDispatch::TraitRegion) => unreachable!(),
                };
                good_body.push(js::Node::Assignment(
                    Box::new(js::Node::Local(result_name.clone())),
                    Box::new(wrapped),
                ));
                block.push(js::Node::If(js::IfBranch::If(
                    Box::new(js::Node::Binary(
                        BinaryOp::Eq,
                        Box::new(js::Node::PropertyIndex(
                            Box::new(js::Node::Local(subject_name)),
                            Box::new(js::Node::Number("0".to_string(), None)),
                        )),
                        Box::new(js::Node::Number("1".to_string(), None)),
                    )),
                    bad_body,
                    Some(Box::new(js::IfBranch::Else(good_body))),
                )));
                js::Node::Local(result_name)
            }
            // Only reachable through the `Local` alias inside a continuation;
            // standalone it has no value.
            Expr::LiftBinder => js::Node::Void,
            // An expression-lifting region (expression-lifting.md §4): the
            // steps emit as progressively nested guards — an eval step is a
            // temp binding (hoisted pre-`?` material, source order), a split
            // step branches on the bad tag and short-circuits the region with
            // the bad container as-is; the body computes in the innermost
            // good branch and wraps back into the container (map) or stands
            // as-is (flatten). No closures — cheaper than the `and_then`/
            // `map` nest it replaces.
            Expr::LiftRegion(steps, body_id) => {
                // A user `Lift` container takes §4's TRAIT path instead: the
                // nested `and_then`/`map` calls ARE the value — no result
                // temp, no tag branching, since short-circuiting is the
                // container's own `and_then`.
                if matches!(
                    self.program.lift_dispatch.get(&id),
                    Some(LiftDispatch::TraitRegion)
                ) {
                    let value = self.emit_lift_region_trait_steps(steps, *body_id, block);
                    for (_, binder_id, _) in steps {
                        self.is_bindings.remove(binder_id);
                    }
                    return Some(value);
                }
                let result_name = self.ng.next_name();
                block.push(js::Node::LetVariable(js::Variable {
                    name: result_name.clone(),
                    value: Box::new(js::Node::Null),
                }));
                self.emit_lift_region_steps(id, steps, *body_id, &result_name, block);
                for (_, binder_id, _) in steps {
                    self.is_bindings.remove(binder_id);
                }
                js::Node::Local(result_name)
            }
            // `expr!` (proposal/try-and-lift.md §4): evaluate the receiver once,
            // branch on the bad tag, return the bad half, yield the good half.
            Expr::TryAssert(receiver_id) => {
                let receiver = self
                    .walk_entity(*receiver_id, block)
                    .unwrap_or(js::Node::Void);
                let name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: name.clone(),
                    value: Box::new(receiver),
                }));
                let tag_is_bad = |subject: js::Node<'src>| {
                    js::Node::Binary(
                        BinaryOp::Eq,
                        Box::new(js::Node::PropertyIndex(
                            Box::new(subject),
                            Box::new(js::Node::Number("0".to_string(), None)),
                        )),
                        Box::new(js::Node::Number("1".to_string(), None)),
                    )
                };
                match self.program.try_dispatch.get(&id).cloned() {
                    // Option/Result: the bad VALUE (`None`, `Err(e)`) is the
                    // receiver itself — return it as-is (byte-identical at any
                    // success type).
                    Some(TryDispatch::Std) | None => {
                        block.push(js::Node::If(js::IfBranch::If(
                            Box::new(tag_is_bad(js::Node::Local(name.clone()))),
                            vec![js::Node::Return(Box::new(js::Node::Local(name.clone())))],
                            None,
                        )));
                        js::Node::PropertyIndex(
                            Box::new(js::Node::Local(name)),
                            Box::new(js::Node::Number("1".to_string(), None)),
                        )
                    }
                    // A user `Try` impl: `verdict(receiver)`, branch on the
                    // Verdict tag (Good = 0, Bad = 1), return `from_bad(bad)`.
                    Some(TryDispatch::Trait {
                        verdict_id,
                        from_bad_id,
                        impl_subject,
                        receiver_type_id,
                    }) => {
                        let verdict = self.dispatch_to_member(
                            verdict_id,
                            impl_subject,
                            receiver_type_id,
                            &[],
                        );
                        let from_bad = self.dispatch_to_member(
                            from_bad_id,
                            impl_subject,
                            receiver_type_id,
                            &[],
                        );
                        let (Dispatch::Call(verdict_name, _), Dispatch::Call(from_bad_name, _)) =
                            (verdict, from_bad)
                        else {
                            // A Try impl's members are ordinary vilan methods —
                            // an intrinsic/extern here is unreachable.
                            return Some(js::Node::Void);
                        };
                        let verdict_value = self.ng.next_name();
                        block.push(js::Node::ConstVariable(js::Variable {
                            name: verdict_value.clone(),
                            value: Box::new(js::Node::Call(
                                Box::new(js::Node::Local(verdict_name)),
                                vec![js::Node::Local(name)],
                            )),
                        }));
                        block.push(js::Node::If(js::IfBranch::If(
                            Box::new(tag_is_bad(js::Node::Local(verdict_value.clone()))),
                            vec![js::Node::Return(Box::new(js::Node::Call(
                                Box::new(js::Node::Local(from_bad_name)),
                                vec![js::Node::PropertyIndex(
                                    Box::new(js::Node::Local(verdict_value.clone())),
                                    Box::new(js::Node::Number("1".to_string(), None)),
                                )],
                            )))],
                            None,
                        )));
                        js::Node::PropertyIndex(
                            Box::new(js::Node::Local(verdict_value)),
                            Box::new(js::Node::Number("1".to_string(), None)),
                        )
                    }
                }
            }
            Expr::Binary(op, lhs_id, rhs_id) => {
                // B224: `&&` and `||` are the only operators whose right
                // operand may not run at all, and the emitter had no statement
                // slot for a condition — so a right operand that lowers to
                // STATEMENTS (an `is` subject temp and its materialized
                // captures, an if-expression, a `?` lift) was walked into the
                // ENCLOSING block and ran unconditionally, before the test that
                // was supposed to gate it. `a is Some(let x) && x.f is Some(let
                // y)` read a `None`'s payload and threw; `flag && probe() is
                // Some(let n)` called `probe` with `flag` false. So the right
                // operand is walked into a SCRATCH list instead and whatever it
                // needed is put back where the operand itself runs
                // (`emit_short_circuit`).
                //
                // Returning here skips none of the operator rewrites below:
                // `&&`/`||` are not overloadable (`operator_trait_method` has
                // no arm for them, so `binary_op_dispatch`, `generic_dispatch`
                // and `concat_render_dispatch` never hold one), and they are
                // neither bitwise nor division.
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    // B444/B749: each operand is a VALUE read, as below.
                    let lhs = self
                        .walk_value_read(*lhs_id, block)
                        .unwrap_or(js::Node::Void);
                    let mark = self.pending_temporaries.len();
                    let mut scratch = Vec::new();
                    let t_rhs = self
                        .walk_value_read(*rhs_id, &mut scratch)
                        .unwrap_or(js::Node::Void);
                    // The overwhelmingly common case — a right operand that
                    // needed no statement — emits exactly as it always did,
                    // byte for byte.
                    if scratch.is_empty() && self.pending_temporaries.len() == mark {
                        return Some(binary(*op, lhs, t_rhs));
                    }
                    return Some(self.emit_short_circuit(*op, lhs, t_rhs, scratch, mark, block));
                }
                // B452: the left operand runs first, so a right operand that
                // needs statements spills it ahead of them.
                //
                // B444: an operand is a VALUE, so a scalar view reaching one —
                // a `borrows` call answering `&i32`, or a binding it
                // initialized, which the checker's `*` rule (C5.1) does not
                // see — reads through its `(base, key)` pair, as the native
                // backend reads it (B109). The i-string hole is this operand
                // (`("" + part + ..)`), which printed `7,8,0` for `{first(&xs)}`.
                let mut operands = self
                    .walk_siblings_in_order(&[*lhs_id, *rhs_id], block, |this, id, block| {
                        let node = this.walk_entity(id, block).unwrap_or(js::Node::Void);
                        Some(this.read_through_a_scalar_view(id, node, block))
                    })
                    .into_iter()
                    .map(|(_, node)| node);
                let lhs = operands.next().unwrap_or(js::Node::Void);
                let mut rhs = operands.next().unwrap_or(js::Node::Void);
                // B176: `"v=" + value` where `value: T` is bounded to a trait
                // that provides `to_string`. The analyzer ADMITS this — the
                // bound is exactly the string form the concatenation asks for
                // — so the emission has to keep the promise: route the operand
                // through the impl `T` is bound to at this monomorphization,
                // the same channel `value.to_string()` uses. Without it the
                // admitted concatenation was a raw host `+` over the value's
                // runtime shape, and `show(Point { x = 1, y = 2 })` printed
                // `v=1,2` with the `Display` impl never called. The `+` itself
                // is untouched; only the operand changes, which is why the
                // i-string hole (`("" + "v=" + value)`) and every non-tail
                // position are covered by the one rewrite.
                if let Some(&(constraint_id, trait_id)) =
                    self.program.concat_render_dispatch.get(&id)
                {
                    match self
                        .current_substitution
                        .get(&constraint_id)
                        .copied()
                        .and_then(|concrete| {
                            self.resolve_dispatch_with(
                                concrete,
                                RENDER_MEMBER,
                                &[],
                                Some((trait_id, Vec::new())),
                            )
                        }) {
                        Some(dispatch) => rhs = self.emit_dispatch(dispatch, vec![rhs], None),
                        // Never-silent (B55's pattern): falling through here
                        // emits the very `+` this fix exists to remove, so the
                        // program would compile and print the wrong string
                        // again. Collect it and refuse at assembly instead.
                        None => self.unrendered_concatenations.push(id),
                    }
                }
                // `x op y` where `x: T` is a trait-bounded generic: dispatch to T's
                // concrete operator impl at this monomorphization, re-resolved like
                // the instance-method generic dispatch. (`!=` negates `eq`, as below.)
                // A CONCRETE receiver whose operator method is an inherited trait
                // default (`instant < instant` over `PartialOrd`'s `lt`) records
                // `OnType` instead — same re-dispatch, the type known up front.
                //
                // B193: and `OnType(None, ..)` — a `self` operand inside a trait
                // DEFAULT body — dispatches on the type the default is being
                // SPECIALIZED for, exactly as a `self`-CALL in a default body
                // does (`Expr::Call`'s own `OnType` arm, which has read
                // `current_self_type` since B55). This arm demanded a type up
                // front, so a default body's `self + self` matched nothing here
                // and fell through to the native emission below: over two
                // lowered structs the host's `+` is a string concatenation, so
                // `Money { cents = 21 }.twice()` was `[21] + [21]` — `"2121"` —
                // and slot 0 of that is `"2"`. `-` and `*` over the same pair
                // were `undefined`, and `==` was a reference compare that
                // ignored the impl.
                if let Some(GenericDispatch::OnType(receiver_type_id, member_name)) =
                    self.program.generic_dispatch.get(&id).copied()
                    && let Some(receiver_type_id) = receiver_type_id.or(self.current_self_type)
                {
                    let concrete = self.resolve_type_id(receiver_type_id);
                    // B359 (R1): an operator inside a trait DEFAULT body names
                    // the trait's member; dispatch strictly within the trait
                    // the analyzer resolved it through, exactly as the method
                    // path does, so an implementor's same-named inherent
                    // `add`/`eq` cannot win the by-name lookup.
                    let preferred = self.program.bound_dispatch_traits.get(&id).cloned();
                    if !self.compares_natively(concrete)
                        && let Some(dispatch) =
                            self.resolve_dispatch_with(concrete, member_name, &[], preferred)
                    {
                        let substitution = self
                            .program
                            .method_call_substitution
                            .get(&id)
                            .cloned()
                            .unwrap_or_default();
                        let saved = self.current_substitution.clone();
                        self.current_substitution.extend(substitution);
                        let call =
                            self.emit_dispatch(dispatch, vec![lhs.clone(), rhs.clone()], None);
                        self.current_substitution = saved;
                        return Some(if matches!(*op, BinaryOp::NotEq) {
                            js::Node::Unary('!', Box::new(call))
                        } else {
                            call
                        });
                    }
                }
                if let Some(GenericDispatch::OnConstraint(constraint_id, member_name)) =
                    self.program.generic_dispatch.get(&id).copied()
                {
                    let concrete = self
                        .current_substitution
                        .get(&constraint_id)
                        .map(|type_id| self.resolve_type_id(*type_id));
                    // A native-equality concrete type (`Option<i32>`'s element) keeps
                    // native `===`/`!==`; only an aggregate (`Option<Point>`)
                    // dispatches to its `eq` impl.
                    if let Some(concrete_type_id) = concrete.filter(|t| !self.compares_natively(*t))
                        && let Some(dispatch) = self.resolve_dispatch(concrete_type_id, member_name)
                    {
                        let call = self.emit_dispatch(dispatch, vec![lhs, rhs], None);
                        return Some(if matches!(*op, BinaryOp::NotEq) {
                            js::Node::Unary('!', Box::new(call))
                        } else {
                            call
                        });
                    }
                }
                // An overloaded operator (`a + b` where `a`'s type implements
                // `Add`) compiles to the trait method call `add(a, b)`. On a generic
                // receiver (`Option<Point> ==`) the method is monomorphized against
                // the recorded type-arg substitution so its body specializes — when
                // the site requires it (`operator_instance_required`, B135): an
                // all-native binding whose body needs no substitution keeps the
                // shared generic emission.
                if let Some(&method_id) = self.program.binary_op_dispatch.get(&id) {
                    let substitution = self.program.method_call_substitution.get(&id).cloned();
                    let name = match substitution {
                        Some(substitution)
                            if self.operator_instance_required(method_id, &substitution) =>
                        {
                            self.emit_instance(method_id, &substitution)
                        }
                        _ => {
                            self.ensure_function_emitted(method_id);
                            self.ng.name_for(method_id)
                        }
                    };
                    let call = js::Node::Call(Box::new(js::Node::Local(name)), vec![lhs, rhs]);
                    // `a != b` dispatches to `eq` and negates — the impl provides
                    // `eq`, and `ne` is just its `!eq` default.
                    return Some(if matches!(*op, BinaryOp::NotEq) {
                        js::Node::Unary('!', Box::new(call))
                    } else {
                        call
                    });
                }
                // JS bitwise is signed: on `u32` operands `>>` must be the
                // logical `>>>`, and the value-producing ops re-wrap with
                // `>>> 0` so a set high bit stays a large unsigned value
                // instead of going negative. `i32` keeps the native ops (JS
                // ToInt32 IS i32 semantics), and `BigInt` must NOT wrap
                // (arbitrary precision). Proposal/bits-and-bytes.md §2.
                if matches!(
                    op,
                    BinaryOp::Shl
                        | BinaryOp::Shr
                        | BinaryOp::BitAnd
                        | BinaryOp::BitXor
                        | BinaryOp::BitOr
                ) && self.binary_operands_are_u32(id)
                {
                    if matches!(op, BinaryOp::Shr) {
                        return Some(binary(BinaryOp::UShr, lhs, rhs));
                    }
                    return Some(binary(
                        BinaryOp::UShr,
                        binary(*op, lhs, rhs),
                        js::Node::Number("0".to_string(), None),
                    ));
                }
                // Integer division truncates toward zero
                // (proposal/numeric-types.md §2): `Math.trunc(a / b)`.
                // Float and BigInt division stay native.
                if matches!(op, BinaryOp::Div) && self.binary_operands_are_integer(id) {
                    return Some(js::Node::Call(
                        Box::new(js::Node::Local("Math.trunc".to_string())),
                        vec![binary(*op, lhs, rhs)],
                    ));
                }
                binary(*op, lhs, rhs)
            }
            Expr::Unary(operator, operand) => {
                let operand = self
                    .walk_value_read(*operand, block)
                    .unwrap_or(js::Node::Void);
                js::Node::Unary(*operator, Box::new(operand))
            }
            // A view of a scalar place lowers to a `[base, key]` pair — a boxed
            // local's cell at slot 0, or a struct's field slot. A view of an
            // aggregate is the value's own JS reference (an aggregate is its own
            // view), so it passes through unchanged.
            Expr::Reference(operand, _) => {
                // B108/B109: at a by-value return seam the reference CROSSES to a
                // value, so what leaves is the place the reference names — its
                // read, never the pair. (An aggregate view is the value's own JS
                // reference, so it takes this path anyway; only a scalar's
                // representation differs, which is the whole of B108.)
                if self.emits_scalar_view_ref(id, *operand)
                    && !self.program.return_view_reads.contains(&id)
                {
                    return Some(self.scalar_view_of_place(*operand, block));
                }
                return self.walk_entity(*operand, block);
            }
            // Deref of an aggregate view is the operand itself; deref of a scalar
            // `(base, key)` view reads/writes through `operand[0][operand[1]]`.
            Expr::Dereference(operand) => {
                let operand = *operand;
                let value = self.walk_entity(operand, block);
                if self.derefs_scalar_view(operand) {
                    let view = value.unwrap_or(js::Node::Void);
                    return Some(self.emit_scalar_view_read(operand, view, block));
                }
                return value;
            }
            Expr::Variable(id) => {
                // A dropped resource local must keep its binding even if otherwise
                // unused — the scope's `finally` reads it (destruction.md §7).
                if !self.program.dropped_bindings.contains(id)
                    && self
                        .program
                        .reference_count
                        .get(id)
                        .map(|x| *x < 1)
                        .unwrap_or(true)
                {
                    // An unused binding is dropped — but a side-effecting
                    // initializer (a call mutating through `&mut`, say) must still
                    // run; emit it as a bare statement, discarding the value.
                    //
                    // A `lazy` binding is the one exception, and it is the whole
                    // feature (lazy.md §2): its initializer runs at the
                    // binding's FIRST USE, so a binding nothing uses runs
                    // nothing. Emitting the initializer here for its effects
                    // would run at load exactly what `lazy` was written to
                    // defer.
                    let initial = self.program.variables.get(id).and_then(|v| v.initial);
                    if let Some(value_id) = initial
                        && !self.program.lazy_cells.contains(id)
                        && self.expr_has_side_effects(value_id)
                    {
                        return self.walk_entity(value_id, block);
                    }
                    return None;
                }
                let name = self.ng.name_for(*id);
                let variable = self.program.variables.get(id).unwrap();
                let initial = variable.initial;
                let mutable = variable.mutable;
                // HMR (`hmr.md` §5): a transferable module-level binding's
                // initializer is wrapped in an `__hmr_adopt` thunk so it runs
                // lazily — only on a cache miss. Any prelude the initializer needs
                // is walked INTO the thunk body, so a cache hit runs none of it.
                let hmr_binding = if self.hmr {
                    self.program
                        .hmr_bindings
                        .get(id)
                        .filter(|binding| binding.form != TransferForm::Excluded)
                } else {
                    None
                };
                // lazy.md §2: the declaration builds the memo cell, and nothing
                // else. The initializer is walked into the THUNK's own block —
                // every statement its lowering needs goes inside, exactly as a
                // lazy argument's does — so module load evaluates one object
                // literal and the initializer waits for the first read, which
                // `Expr::Local`'s `__force` arm performs.
                //
                // A102 (R13): under HMR the fresh cell is handed to
                // `__hmr_adopt_lazy`, which writes the OLD bundle's value into
                // it and marks it `done` when the seed carries one at a matching
                // fingerprint. The cell is always minted here — the new bundle's
                // thunk is the new bundle's, and adopting the old one would run
                // the old bundle's functions — so this is the one adopt shape
                // that takes the built value rather than a thunk to skip.
                let value = if self.program.lazy_cells.contains(id) {
                    let name = self
                        .program
                        .variables
                        .get(id)
                        .map(|variable| variable.name)
                        .unwrap_or("");
                    let mark = self.pending_temporaries.len();
                    let mut thunk_block: Vec<js::Node<'src>> = Vec::new();
                    let inner = initial
                        .and_then(|value_id| {
                            self.walk_entity(value_id, &mut thunk_block)
                                .map(|node| self.maybe_clone(value_id, node))
                        })
                        .unwrap_or(js::Node::Void);
                    if inner.is_divergent() {
                        thunk_block.push(inner);
                    } else {
                        thunk_block.push(js::Node::Return(Box::new(inner)));
                    }
                    self.seal_pending_temporaries(mark, &mut thunk_block);
                    self.used_helpers.insert("__lazy");
                    let cell = js::Node::Call(
                        Box::new(js::Node::Local("__lazy".to_string())),
                        vec![
                            js::Node::String(Cow::Owned(name.to_string())),
                            js::Node::Closure(js::Closure {
                                parameters: Vec::new(),
                                body: thunk_block,
                                is_async: false,
                                origin: None,
                            }),
                        ],
                    );
                    match hmr_binding {
                        Some(hmr_binding) => js::Node::Call(
                            Box::new(js::Node::Local("__hmr_adopt_lazy".to_string())),
                            vec![
                                js::Node::String(Cow::Owned(hmr_binding.key.clone())),
                                js::Node::Number(hmr_binding.fingerprint.to_string(), None),
                                cell,
                            ],
                        ),
                        None => cell,
                    }
                } else if let Some(hmr_binding) = hmr_binding {
                    let mut thunk_block = Vec::new();
                    let inner = initial
                        .and_then(|value_id| {
                            self.walk_entity(value_id, &mut thunk_block)
                                .map(|node| self.maybe_clone(value_id, node))
                        })
                        .unwrap_or(js::Node::Void);
                    let inner = if self.local_is_boxed(*id) {
                        js::Node::Array(vec![inner])
                    } else {
                        inner
                    };
                    thunk_block.push(js::Node::Return(Box::new(inner)));
                    // SYNCHRONOUS, and it depends on an invariant held
                    // elsewhere: a module-level initializer cannot suspend
                    // (`execution.md` §7.1, enforced await-shaped in
                    // `async_infer`), so nothing walked into `thunk_block`
                    // above can be an `await`. When the check was merely
                    // call-shaped this was reachable, and the result was
                    // `return await (pending);` inside a non-async arrow — a
                    // dev bundle that did not parse at all
                    // (`top-level-await.md` §1.5).
                    //
                    // Do not "fix" that by flipping this to `is_async: true`.
                    // The thunk's value is written into a `const` that every
                    // later binding reads as a value, and
                    // `__hmr_adopt_signal`/`__hmr_adopt_shared` do
                    // `var cell = thunk(); cell[0].v = …` — a promise-shaped
                    // thunk poisons all three, and the call sites would each
                    // need an `await`, which is top-level await again on every
                    // transferable binding in the bundle. If the await rule is
                    // ever relaxed, this contract is a redesign, not a patch
                    // (`top-level-await.md` §4.2).
                    let thunk = js::Node::Closure(js::Closure {
                        parameters: Vec::new(),
                        body: thunk_block,
                        is_async: false,
                        origin: None,
                    });
                    let callee = match hmr_binding.form {
                        TransferForm::Value => "__hmr_adopt",
                        TransferForm::SignalPayload => "__hmr_adopt_signal",
                        TransferForm::SharedPayload => "__hmr_adopt_shared",
                        // A lazy binding never reaches this arm: its cell is
                        // built by the branch above, which wraps it itself.
                        TransferForm::LazyValue => unreachable!("the lazy branch owns this"),
                        TransferForm::Excluded => unreachable!("filtered above"),
                    };
                    js::Node::Call(
                        Box::new(js::Node::Local(callee.to_string())),
                        vec![
                            js::Node::String(Cow::Owned(hmr_binding.key.clone())),
                            js::Node::Number(hmr_binding.fingerprint.to_string(), None),
                            thunk,
                        ],
                    )
                } else {
                    let value = initial
                        .and_then(|value_id| {
                            self.walk_entity(value_id, block)
                                .map(|node| self.maybe_clone(value_id, node))
                        })
                        .unwrap_or(js::Node::Void);
                    // A boxed scalar local is declared as a one-slot cell.
                    self.declare_cell_if_boxed(*id, value)
                };
                let js_variable = js::Variable {
                    name,
                    value: Box::new(value),
                };
                // B150: a slot an explicit `drop(x)` empties is rebound once,
                // so it is declared `let` even for an immutable vilan binding.
                // The affine rules make that invisible to the program — the
                // binding is dead after the move, so nothing may read it again.
                if mutable || self.slot_is_emptied_early(*id) {
                    js::Node::LetVariable(js_variable)
                } else {
                    js::Node::ConstVariable(js_variable)
                }
            }
            Expr::Assignment(target_id, value_id) => {
                // B105: a compound assignment desugars to `x = x op v`, which walks
                // the target place TWICE — so an effectful subscript in it ran
                // twice. Evaluate each one here, first, into a temp both walks
                // name; source order puts the subscript ahead of everything the
                // write does, the drop below included.
                // B713: the temps are this STATEMENT's, keyed by expression id —
                // and one id is walked again every time its body is emitted (each
                // instantiation of a generic, each copy of a default method), so
                // an entry left standing makes the next emission's hoist name the
                // previous emission's temp instead of evaluating its own. Scoped
                // to the statement: in before the write, out after it.
                let hoisted = self.hoist_compound_target(*target_id, *value_id, block);
                let lowered = self.walk_assignment(id, *target_id, *value_id, block);
                for hoisted_id in hoisted {
                    self.hoisted_values.remove(&hoisted_id);
                }
                return lowered;
            }
            Expr::Parameter(_) => {
                return None;
            }
            Expr::Block(body) => {
                // A block owning resource locals is restructured into `try`/
                // `finally` (destruction.md §7). A value-position block captures
                // its tail into a temp declared before the tries, so the value
                // survives the finallys; a void-tail block just discards.
                if self.scope_needs_drops(&body.0) {
                    let tail_is_void = matches!(
                        self.program.entity_map.get(&body.1),
                        Some(Expr::Void) | None
                    );
                    if tail_is_void {
                        let wrapped = self.walk_scope_body(
                            &body.0,
                            0,
                            body.0.len(),
                            Some((body.1, TailDisposition::Discard)),
                        );
                        block.extend(wrapped);
                        return Some(js::Node::Void);
                    }
                    let temp = self.ng.next_name();
                    block.push(js::Node::LetVariable(js::Variable {
                        name: temp.clone(),
                        value: Box::new(js::Node::Void),
                    }));
                    let wrapped = self.walk_scope_body(
                        &body.0,
                        0,
                        body.0.len(),
                        Some((body.1, TailDisposition::AssignTo(temp.clone()))),
                    );
                    block.extend(wrapped);
                    return Some(js::Node::Local(temp));
                }
                for statement in &body.0 {
                    // E257 S7: a block's statements are where a breakpoint in
                    // a block-bodied closure (or a value block) binds — marked
                    // as a statement list's are, so the map reaches them.
                    let statement_mark = self.mark_statement(*statement, block);
                    if let Some(node) = self.walk_entity(*statement, block) {
                        // A statement that lowered to nothing (a void tail, a
                        // self-emitting loop/`if`) leaves no stray `undefined`.
                        if !matches!(node, js::Node::Void) {
                            block.push(node);
                        }
                    }
                    Self::drop_bare_mark(statement_mark, block);
                }
                // B152: a block whose tail LEAVES (`{ ret 1 }`, `{ jump break }`)
                // has no value — emit the statement here, where it is legal, and
                // report no value. Handing the `return` back would put it in
                // whatever value position the block sits in (`const y = return
                // 1;`, `return return 1;`), which does not parse. Everything
                // after it in that position is unreachable anyway.
                let tail = self.walk_entity(body.1, block)?;
                if tail.is_divergent() {
                    block.push(tail);
                    return None;
                }
                return Some(tail);
            }
            Expr::For(condition, body) => {
                // Every loop compiles to a `while`; an absent condition is an
                // infinite loop, i.e. `while (true)`.
                //
                // The condition is walked into its own prelude, NOT into the
                // enclosing block: a condition that needs statements — an `is`
                // subject temp and its materialized captures above all — must
                // run them on EVERY evaluation, and the enclosing block runs
                // them once, before the loop. That was B136's stale-subject
                // miscompile (`proposal/markdown.md` §10.7): a body
                // reassignment never reached the condition's `is` test, so the
                // loop read the wrong branch — or never ended.
                let mut prelude = Vec::new();
                let t_condition = condition
                    .and_then(|condition| self.walk_value_read(condition, &mut prelude))
                    .unwrap_or(js::Node::Bool(true));
                // A loop body owning resource locals drops them each iteration
                // (destruction.md §7); `jump break`/`continue` leave through the
                // finally natively. A resource-free body emits as before.
                let t_body = self.walk_loop_body_nodes(&body.0, body.1);
                // A loop is a statement with no value: emit it into the block
                // and yield void, so a loop as a block's tail isn't treated as
                // the block's result.
                if prelude.is_empty() {
                    // A statement-free condition sits in the `while` head as
                    // before — the common case, byte-identical emission.
                    block.push(js::Node::While(Box::new(t_condition), t_body));
                } else {
                    // `while (true) { <prelude> if (!cond) break; <body> }`.
                    // The prelude re-runs per iteration (each evaluation still
                    // reads its subject exactly once, into a fresh per-
                    // iteration temp the captures alias), and a `continue` in
                    // the body re-enters at the prelude — `jump` has no labeled
                    // form, so no jump can skip past the test.
                    let mut loop_body = prelude;
                    loop_body.push(js::Node::If(js::IfBranch::If(
                        Box::new(js::Node::Unary('!', Box::new(t_condition))),
                        vec![js::Node::Break],
                        None,
                    )));
                    loop_body.extend(t_body);
                    block.push(js::Node::While(Box::new(js::Node::Bool(true)), loop_body));
                }
                js::Node::Void
            }
            Expr::ForEach(iterable_id, item_id, body) => {
                let t_iterable = self
                    .walk_entity(*iterable_id, block)
                    .unwrap_or(js::Node::Void);
                // B400: a `Shared::read()` iterable whose loop can write the
                // cell iterates a copy (the analyzer's decision).
                let t_iterable = self.maybe_clone(*iterable_id, t_iterable);
                if let Some(view_id) = self.program.tuple_walk_views.get(iterable_id).copied() {
                    self.tuple_for_each(view_id, t_iterable, *item_id, body, block);
                    return Some(js::Node::Void);
                }
                // `HashSet` is a vilan struct over a `NativeMap`; iterate the backing
                // map's stored originals (`set[0].values()`), in insertion order.
                //
                // The type comes from the analyzer's own record for this loop
                // (`for_each_iterable_types`) rather than from a lookup on the
                // iterable expression: only the analyzer knows it for the forms
                // that store no type on their own id — a parameter, and `self`
                // above all, but equally a call, an `if`, a block, an `await` or
                // a `*view`. Asking the expression left all of those looking
                // untyped, and the lowering below silently didn't fire (B85).
                let t_iterable = if self.for_each_iterates_a_set(id) {
                    self.used_helpers.insert("__set_iter");
                    js::Node::Call(
                        Box::new(js::Node::Local("__set_iter".to_string())),
                        vec![t_iterable],
                    )
                } else {
                    t_iterable
                };
                // Snapshot semantics (async-polymorphism.md A.5): inside an
                // ASYNC adapted instance, the loop's awaits admit arbitrary
                // interleaved code, so the traversal iterates a shallow copy
                // taken at entry — the receiver as of the call. Element
                // aliasing doesn't exist under value semantics, so a shallow
                // copy is a sound snapshot. Sync instances are untouched.
                let t_iterable = if !self.current_adapted.is_empty()
                    && self
                        .current_instance
                        .as_ref()
                        .is_some_and(|instance| instance.is_async)
                {
                    js::Node::Array(vec![js::Node::Spread(Box::new(t_iterable))])
                } else {
                    t_iterable
                };

                if let Some(&next_id) = self.program.for_each_next.get(&id) {
                    // Iterator protocol: evaluate the iterator once, then loop
                    // calling `next()` until it yields `None` (variant 1); the
                    // `Some` payload (slot 1) is the element.
                    let next_dispatch = self.for_each_next_dispatch(id, next_id);
                    let iterator_name = self.ng.next_name();
                    let next_value_name = self.ng.next_name();
                    // papers-54's B?2: the context arguments the context
                    // pass threaded to the loop's `next`, after the iterator.
                    let mut next_arguments = vec![js::Node::Local(iterator_name.clone())];
                    for argument_id in self
                        .program
                        .for_each_context_arguments
                        .get(&id)
                        .cloned()
                        .unwrap_or_default()
                    {
                        next_arguments.push(
                            self.walk_entity(argument_id, block)
                                .unwrap_or(js::Node::Void),
                        );
                    }
                    let next_call = self.emit_dispatch(next_dispatch, next_arguments, None);
                    block.push(js::Node::ConstVariable(js::Variable {
                        name: iterator_name.clone(),
                        value: Box::new(t_iterable),
                    }));
                    let mut loop_body = vec![
                        js::Node::ConstVariable(js::Variable {
                            name: next_value_name.clone(),
                            value: Box::new(next_call),
                        }),
                        js::Node::If(js::IfBranch::If(
                            Box::new(js::Node::Binary(
                                BinaryOp::NotEq,
                                Box::new(js::Node::PropertyIndex(
                                    Box::new(js::Node::Local(next_value_name.clone())),
                                    Box::new(js::Node::Number("0".to_string(), None)),
                                )),
                                Box::new(js::Node::Number("0".to_string(), None)),
                            )),
                            vec![js::Node::Break],
                            None,
                        )),
                    ];
                    if let Some(item_id) = item_id {
                        let element = js::Node::PropertyIndex(
                            Box::new(js::Node::Local(next_value_name)),
                            Box::new(js::Node::Number("1".to_string(), None)),
                        );
                        loop_body.push(js::Node::ConstVariable(js::Variable {
                            name: self.ng.name_for(*item_id),
                            value: Box::new(self.declare_cell_if_boxed(*item_id, element)),
                        }));
                    }
                    loop_body.extend(self.walk_loop_body_nodes(&body.0, body.1));
                    block.push(js::Node::While(Box::new(js::Node::Bool(true)), loop_body));
                    return Some(js::Node::Void);
                }

                // `for e in &mut list` / `&list` — an indexed loop binding each
                // element as a view: a scalar element pairs to `[list, i]`, an
                // aggregate is `list[i]` (its own reference). `list.keys()` yields
                // the indices. The list is bound to a temp so it's evaluated once.
                if let Some(item_id) = *item_id
                    && self.program.for_each_views.contains_key(&item_id)
                {
                    let list_name = self.ng.next_name();
                    block.push(js::Node::ConstVariable(js::Variable {
                        name: list_name.clone(),
                        value: Box::new(t_iterable),
                    }));
                    let index_name = self.ng.next_name();
                    let element = if self.binding_holds_a_scalar_view_pair(item_id) {
                        js::Node::Array(vec![
                            js::Node::Local(list_name.clone()),
                            js::Node::Local(index_name.clone()),
                        ])
                    } else {
                        js::Node::PropertyIndex(
                            Box::new(js::Node::Local(list_name.clone())),
                            Box::new(js::Node::Local(index_name.clone())),
                        )
                    };
                    let mut loop_body = vec![js::Node::ConstVariable(js::Variable {
                        name: self.ng.name_for(item_id),
                        value: Box::new(element),
                    })];
                    loop_body.extend(self.walk_loop_body_nodes(&body.0, body.1));
                    let keys = js::Node::Call(
                        Box::new(js::Node::Property(
                            Box::new(js::Node::Local(list_name)),
                            "keys".to_string(),
                        )),
                        Vec::new(),
                    );
                    block.push(js::Node::ForOf(index_name, Box::new(keys), loop_body));
                    return Some(js::Node::Void);
                }

                // Otherwise a native `for...of` (a `List` is a JS array).
                // An element a view is taken of is a cell (B504): the loop
                // binds a fresh name and the body opens by declaring the cell.
                let boxed_item = item_id.filter(|item_id| self.local_is_boxed(*item_id));
                let binding = match (item_id, boxed_item) {
                    (_, Some(_)) => self.ng.next_name(),
                    (Some(item_id), None) => self.ng.name_for(*item_id),
                    (None, None) => "_".to_string(),
                };
                let mut t_body = Vec::new();
                if let Some(item_id) = boxed_item {
                    t_body.push(js::Node::ConstVariable(js::Variable {
                        name: self.ng.name_for(item_id),
                        value: Box::new(js::Node::Array(vec![js::Node::Local(binding.clone())])),
                    }));
                }
                t_body.extend(self.walk_loop_body_nodes(&body.0, body.1));
                block.push(js::Node::ForOf(binding, Box::new(t_iterable), t_body));
                js::Node::Void
            }
            Expr::Jump(target) => match *target {
                "break" => js::Node::Break,
                "continue" => js::Node::Continue,
                _ => js::Node::Void,
            },
            Expr::If(branch) => {
                /// `is_root` distinguishes the chain's OWN `if` from its `else
                /// if`s (B224). The root's condition runs unconditionally, so
                /// its statements belong in the enclosing block exactly as
                /// before; an `else if`'s condition runs only once every
                /// earlier branch has missed, so its statements walk into a
                /// prelude of their own and the branch is re-shaped as `else {
                /// <prelude> if (..) {..} else {..} }`. Before this they were
                /// walked into the OUTER block with the root's, so `if a is
                /// Some(let n) { .. } else if probe() is Some(let m) { .. }`
                /// called `probe` before the chain ran — and even when `a`
                /// matched.
                fn walk_branch<'src>(
                    t: &mut Transformer<'src>,
                    branch: &ExprIfBranch,
                    block: &mut Vec<js::Node<'src>>,
                    is_root: bool,
                    expr_variable_name: &mut Option<String>,
                ) -> js::IfBranch<'src> {
                    match branch {
                        ExprIfBranch::If(condition, body, else_) => {
                            let mark = t.pending_temporaries.len();
                            let mut prelude = Vec::new();
                            let slot = if is_root { &mut *block } else { &mut prelude };
                            let t_condition = t
                                .walk_value_read(*condition, slot)
                                .unwrap_or(js::Node::Bool(false));
                            let t_body = t.walk_branch_body(&body.0, body.1, expr_variable_name);
                            let inner = js::IfBranch::If(
                                Box::new(t_condition),
                                t_body,
                                else_.as_ref().map(|x| {
                                    Box::new(walk_branch(t, x, block, false, expr_variable_name))
                                }),
                            );
                            // The ROOT's condition already emitted into `block`,
                            // where the enclosing statement closes whatever it
                            // lifted — and an `if` that IS the statement cannot
                            // be re-shaped into an `else` anyway. Only an `else
                            // if` reaches the rest of this arm.
                            //
                            // A statement-free `else if` condition — every one
                            // in the estate — also stays in the chain
                            // untouched, so its emission is byte-identical.
                            if is_root
                                || (prelude.is_empty() && t.pending_temporaries.len() == mark)
                            {
                                return inner;
                            }
                            // The `if` goes into the prelude BEFORE the
                            // temporaries are closed, so a resource the
                            // condition acquired is destroyed after the branch
                            // that reads it rather than before it.
                            prelude.push(js::Node::If(inner));
                            t.close_temporaries(mark, 0, &mut prelude);
                            js::IfBranch::Else(prelude)
                        }
                        ExprIfBranch::Else(body) => {
                            let t_body = t.walk_branch_body(&body.0, body.1, expr_variable_name);
                            js::IfBranch::Else(t_body)
                        }
                    }
                }
                let mut expr_variable_name = None;
                let branch = walk_branch(self, branch, block, true, &mut expr_variable_name);
                match expr_variable_name {
                    Some(variable_name) => {
                        let expr_variable = js::Node::LetVariable(js::Variable {
                            name: variable_name.clone(),
                            value: Box::new(js::Node::Null),
                        });
                        block.push(expr_variable);
                        block.push(js::Node::If(branch));
                        js::Node::Local(variable_name)
                    }
                    // A value-less `if` (no branch produces a value) is a
                    // statement: emit it into the block and yield void, so a
                    // trailing `if` isn't mistaken for the block's/function's
                    // result (and wrapped in `return`/`process.exit`).
                    None => {
                        block.push(js::Node::If(branch));
                        js::Node::Void
                    }
                }
            }
            Expr::Is(subject_id, pattern) => {
                // Evaluate the subject once into a temp; the test reads from it,
                // and any captures alias its payload slots.
                let t_subject = self.walk_tested_subject(*subject_id, block);
                let subject_name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: subject_name.clone(),
                    value: Box::new(t_subject),
                }));
                let mut conditions = Vec::new();
                self.compile_is_pattern(pattern, js::Node::Local(subject_name), &mut conditions);
                // B53/B81: a capture that owes a copy, or that must be read at
                // the match, becomes a real binding here — beside the subject
                // temp and before the test. The test's outcome cannot change
                // what the binding holds (a failing test never reads the
                // capture), and the branch bodies are not reachable from this
                // arm.
                self.materialize_captures(pattern, block);
                // An irrefutable pattern (binding/wildcard/tuple) is always true.
                conditions
                    .into_iter()
                    .reduce(|a, b| js::Node::Binary(BinaryOp::And, Box::new(a), Box::new(b)))
                    .unwrap_or(js::Node::Bool(true))
            }
            Expr::Destructure(value_id, pattern) => {
                // `let (a, b) = value` -> bind the value to a temp (evaluated
                // once), then declare each binding from a positional slot:
                // `const __d = value; const a = __d[0]; const b = __d[1];`. An
                // irrefutable binder produces no conditions.
                let value = self.walk_entity(*value_id, block).unwrap_or(js::Node::Void);
                let temp_name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: temp_name.clone(),
                    value: Box::new(value),
                }));
                let mut conditions = Vec::new();
                let mut bindings = Vec::new();
                self.compile_pattern(
                    pattern,
                    js::Node::Local(temp_name),
                    &mut conditions,
                    &mut bindings,
                );
                for binding in bindings {
                    block.push(binding);
                }
                return None;
            }
            Expr::Match(subject_id, legs) => {
                // B577: a leg capturing a wrapped scalar view binds the pair,
                // so the subject keeps it; with no such capture (`Some("a")
                // => ..`, `_ => ..`) the legs test the VALUE and it is read out.
                let keeps_the_view = legs
                    .iter()
                    .any(|leg| self.captures_a_wrapped_scalar_view(&leg.pattern));
                let outer_subject = std::mem::replace(
                    &mut self.payload_view_subject,
                    keeps_the_view.then_some(*subject_id),
                );
                let t_subject = if keeps_the_view {
                    self.walk_entity(*subject_id, block)
                        .unwrap_or(js::Node::Void)
                } else {
                    self.walk_tested_subject(*subject_id, block)
                };
                self.payload_view_subject = outer_subject;
                // ...and a leg that does not capture it — a literal payload
                // (`Some("a") =>` beside a `Some(let v) =>`) — tests the value
                // read out of the kept subject.
                let kept_view_variants = if keeps_the_view {
                    self.payload_view_variants(*subject_id)
                } else {
                    Vec::new()
                };
                // Evaluate the subject once into a temporary; every variant
                // test and capture reads from it.
                let subject_name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: subject_name.clone(),
                    value: Box::new(t_subject),
                }));
                let result_name = self.ng.next_name();
                block.push(js::Node::LetVariable(js::Variable {
                    name: result_name.clone(),
                    value: Box::new(js::Node::Null),
                }));
                // Each leg becomes an optional variant test plus a body that
                // declares its captures and assigns the leg's value.
                let mut compiled_legs: Vec<MatchLeg<'src>> = Vec::new();
                for leg in legs {
                    let mut body = Vec::new();
                    let mut prelude = Vec::new();
                    let mut guard_condition = None;
                    let mut subject = js::Node::Local(subject_name.clone());
                    if self.pattern_reads_a_kept_payload(&leg.pattern, &kept_view_variants) {
                        subject = self.payload_view_read(subject, &kept_view_variants);
                    }
                    let mut conditions = Vec::new();
                    match leg.guard {
                        // No guard: captures are declared as `const`s in the body.
                        None => {
                            self.compile_pattern(&leg.pattern, subject, &mut conditions, &mut body)
                        }
                        // Guarded: the guard reads the pattern's captures, so they
                        // can't be `const`s declared inside the matched body — alias
                        // them to the subject's slots (like an `is` test) for the
                        // guard and body, then clear the aliases after this leg.
                        Some(guard_id) => {
                            self.compile_is_pattern(&leg.pattern, subject, &mut conditions);
                            // B53/B81: a capture that owes a copy, or that must
                            // be read at the match, becomes a real declaration.
                            // WHERE it lands is decided below, once the guard
                            // has been walked.
                            let mut copies = Vec::new();
                            self.materialize_captures(&leg.pattern, &mut copies);
                            let mut guard_prelude = Vec::new();
                            let outer_reads = self.is_binding_reads.replace(HashSet::default());
                            guard_condition = self.walk_value_read(guard_id, &mut guard_prelude);
                            let guard_reads =
                                std::mem::replace(&mut self.is_binding_reads, outer_reads)
                                    .unwrap_or_default();
                            // A guard nested inside another guard's expression
                            // still reads for the outer one.
                            if let Some(outer) = self.is_binding_reads.as_mut() {
                                outer.extend(guard_reads.iter().copied());
                            }
                            // B59: an else-if chain has no statement slot before a
                            // leg's condition, so a guard that needs statements —
                            // its own temporaries (an `is` test, a `?` lift, a
                            // nested `match`), or a capture's declaration it reads
                            // — gets the leg its own slot instead (see the
                            // emission below). B81 widens the second case from
                            // copies to every materialized capture: the guard is
                            // walked AFTER `materialize_captures` has re-pointed
                            // the alias table, so a guard reading one that was
                            // left in the body would name an undeclared binding.
                            let reads_a_declaration = Self::pattern_capture_ids(&leg.pattern)
                                .into_iter()
                                .any(|capture| {
                                    guard_reads.contains(&capture)
                                        && (self.capture_copies(capture)
                                            || self.capture_materializes(capture)
                                            || self.local_is_boxed(capture))
                                });
                            if guard_prelude.is_empty() && !reads_a_declaration {
                                // A plain guard stays an expression in the chain's
                                // condition, and its copies are made on ENTRY to
                                // the body, after the guard has already decided —
                                // a guard that rejects has copied nothing and left
                                // the subject exactly as it found it.
                                body = copies;
                            } else {
                                prelude = copies;
                                prelude.append(&mut guard_prelude);
                            }
                        }
                    }
                    let pattern_condition = conditions
                        .into_iter()
                        .reduce(|a, b| js::Node::Binary(BinaryOp::And, Box::new(a), Box::new(b)));
                    // B62: the resource payloads this leg captured are destroyed
                    // at its end. Read AFTER the pattern has been compiled, so a
                    // guarded leg's accessors (and any declaration `materialize_captures`
                    // re-pointed) are final. The teardown wraps the leg BODY only:
                    // a guard that rejects never enters it, so it destroys nothing
                    // and the next leg finds the subject exactly as it was.
                    let capture_drops = {
                        let captures = self.droppable_pattern_captures(&leg.pattern);
                        self.capture_drop_nodes(captures)
                    };
                    let mut leg_body = Vec::new();
                    let value = self.walk_entity(leg.body, &mut leg_body);
                    let value = value.unwrap_or(js::Node::Null);
                    // E257 S7: a leg's value is its tail, where a breakpoint
                    // on an arm (`Some(let x) => x * 2,`) binds.
                    self.mark_tail(self.tail_anchor(leg.body), &mut leg_body);
                    self.push_result_or_divergence(&result_name, value, &mut leg_body);
                    // A leg owing nothing splices its body in unchanged, which is
                    // what keeps every data match byte-identical.
                    if capture_drops.is_empty() {
                        body.append(&mut leg_body);
                    } else {
                        body.push(js::Node::Try(leg_body, capture_drops));
                    }
                    if leg.guard.is_some() {
                        for capture in Self::pattern_capture_ids(&leg.pattern) {
                            self.is_bindings.remove(&capture);
                        }
                    }
                    let is_catch_all = pattern_condition.is_none() && guard_condition.is_none();
                    compiled_legs.push(MatchLeg {
                        pattern_condition,
                        prelude,
                        guard_condition,
                        body,
                    });
                    if is_catch_all {
                        // Later legs are unreachable.
                        break;
                    }
                }
                // backed-enums.md §9 (candidate (b), ratified): the one match
                // whose final leg does NOT become a bare `else`. A backed enum
                // lowers to a bare host primitive (§3.5), so §1.5's
                // exhaustiveness proof is over the vilan-side VARIANT SET and
                // never was a proof about the runtime value's domain — the
                // host's. The final leg keeps its variant test and the `else`
                // traps, so a value outside the set is named instead of
                // silently becoming whichever variant the analyzer ordered
                // last (P11). Asked of the leg's own pattern, never of where
                // the subject came from — that is the whole point of (b) over
                // (a).
                //
                // §11.6 / B114: asked of the whole pattern, not of its root. A
                // backed test nested in a payload (`Pair::Of(Align::Start)`) is
                // the same hazard, and dropping the leg's condition drops that
                // `===` with the rest. The trap keys on backed tests ONLY, so a
                // match carrying none emits exactly as it always did.
                let mut trap_tests = Vec::new();
                if let Some(final_leg) = compiled_legs
                    .len()
                    .checked_sub(1)
                    .and_then(|index| legs.get(index))
                {
                    self.backed_pattern_tests(
                        &final_leg.pattern,
                        js::Node::Local(subject_name.clone()),
                        &mut trap_tests,
                    );
                }
                // B121 (backed-enums.md §13): a backed test in an EARLIER leg
                // can ALSO be what the bare `else` needs to trap for — a
                // hazard §12.1 does not reach because it only asks the FINAL
                // leg's own pattern. `Pair::Of(Align::Start) => .., Pair::Of
                // (Align::End) => .., Pair::Other => ..` carries no backed
                // test in `Other`'s leg (so `trap_tests` above is empty, same
                // as an ordinary bare `else`), but every `Of` leg tests a
                // SPECIFIC `Align` literal — together they are `Of`'s only
                // handler, so reaching this point with the subject's tag
                // actually `Of` is possible only when the payload left
                // `Align`'s set. §12.1's message still applies (which VALUE
                // left its set, not which TEST failed) but its trap point
                // does not: the payload slot depends on which variant the
                // subject turns out to be, which the final leg's own pattern
                // cannot say. So this re-dispatches on the tag INSIDE the
                // dropped leg's body instead — one partitioned variant at a
                // time, in the order its legs first appear — and traps only
                // for a tag that never got an unconditional (irrefutable-
                // payload) leg of its own; a tag covered that way already
                // matches its own leg earlier in the chain and never reaches
                // here, so re-testing it would-be dead code, not a wrong
                // trap. The final leg's own tag is what is left once none of
                // the partitioned ones matched, and it keeps the author's own
                // body underneath, unchanged.
                let mut earlier_variant_traps: Vec<(usize, js::Node<'src>, Vec<BackedTest<'src>>)> =
                    Vec::new();
                if trap_tests.is_empty()
                    && let Some(final_leg_index) = compiled_legs.len().checked_sub(1)
                    && let Some((final_enum_id, final_variant_index)) = legs
                        .get(final_leg_index)
                        .and_then(|leg| match &leg.pattern {
                            ExprPattern::Variant(enum_id, variant_index, _) => {
                                Some((*enum_id, *variant_index))
                            }
                            _ => None,
                        })
                {
                    for leg in legs.iter().take(final_leg_index) {
                        let ExprPattern::Variant(enum_id, variant_index, _) = &leg.pattern else {
                            continue;
                        };
                        if *enum_id != final_enum_id || *variant_index == final_variant_index {
                            continue;
                        }
                        let mut tests = Vec::new();
                        self.backed_pattern_tests(
                            &leg.pattern,
                            js::Node::Local(subject_name.clone()),
                            &mut tests,
                        );
                        if tests.is_empty() {
                            continue;
                        }
                        match earlier_variant_traps
                            .iter_mut()
                            .find(|(index, _, _)| index == variant_index)
                        {
                            Some((_, _, existing)) => {
                                for test in tests {
                                    let already_seen = existing.iter().any(|seen: &BackedTest| {
                                        seen.enum_id == test.enum_id
                                            && Self::same_trap_accessor(&seen.value, &test.value)
                                    });
                                    if !already_seen {
                                        existing.push(test);
                                    }
                                }
                            }
                            None => {
                                let tag_test = self.variant_tag_test(
                                    *enum_id,
                                    *variant_index,
                                    &js::Node::Local(subject_name.clone()),
                                );
                                earlier_variant_traps.push((*variant_index, tag_test, tests));
                            }
                        }
                    }
                }
                // The analyzer verified exhaustiveness, so an UNGUARDED final
                // leg can always be the `else` branch — its whole test is
                // dropped. Backed tests are the exception (§9/§11.6): the leg
                // keeps its condition and the `else` traps.
                //
                // B115: a GUARDED final leg never carries that proof — the
                // analyzer's walk counts unguarded legs only, so the legs
                // BEFORE this one are what make the match exhaustive, and this
                // one keeps its test, its prelude and its guard. The trap
                // composes cleanly: an in-set value this guard rejects was
                // taken by an earlier leg, so only an out-of-set value reaches
                // the trap, exactly as when the final leg is unguarded.
                let last_leg_droppable = compiled_legs
                    .last()
                    .is_some_and(|leg| leg.guard_condition.is_none());
                if last_leg_droppable && trap_tests.is_empty() && !earlier_variant_traps.is_empty()
                {
                    let mut chain = js::IfBranch::Else(std::mem::take(
                        &mut compiled_legs.last_mut().expect("checked above").body,
                    ));
                    for (_, tag_test, tests) in earlier_variant_traps.into_iter().rev() {
                        let trap = self.trap_body(tests);
                        chain = js::IfBranch::If(Box::new(tag_test), trap, Some(Box::new(chain)));
                    }
                    let last_leg = compiled_legs.last_mut().expect("checked above");
                    last_leg.body = vec![js::Node::If(chain)];
                    last_leg.pattern_condition = None;
                    last_leg.prelude.clear();
                } else if let Some(last_leg) = compiled_legs.last_mut()
                    && last_leg.guard_condition.is_none()
                {
                    if trap_tests.is_empty() {
                        last_leg.pattern_condition = None;
                    }
                    last_leg.prelude.clear();
                }
                if !trap_tests.is_empty() {
                    // ONE backed test is the whole story: reaching the trap
                    // proves that value left its set, so it is named
                    // unconditionally — which is the shipped §9 emission when
                    // the test is the pattern's root (the accessor is the
                    // subject itself), byte for byte.
                    //
                    // SEVERAL backed tests in one leg (`Two::Of(Align::End,
                    // Display::Inline)`) is the case §11.6 said needed a message
                    // design §9 does not have, and it needs none: which value
                    // failed is not knowable from the leg's condition, but it IS
                    // knowable by asking each value whether it is in its enum's
                    // set at all. The first that is not is named; the last is
                    // what is left when none of the others answered.
                    let trap_body = self.trap_body(trap_tests);
                    compiled_legs.push(MatchLeg {
                        pattern_condition: None,
                        prelude: Vec::new(),
                        guard_condition: None,
                        body: trap_body,
                    });
                }
                if compiled_legs.iter().all(|leg| leg.prelude.is_empty()) {
                    self.emit_match_chain(compiled_legs, block);
                } else {
                    self.emit_match_sequence(compiled_legs, block);
                }
                js::Node::Local(result_name)
            }
            Expr::List(ids) => {
                // An element read from a place is a construction slot: it copies
                // (B54), unless the analyzer elided it.
                let items = self
                    .walk_siblings_in_order(ids, block, |this, id, block| {
                        this.walk_entity(id, block)
                            .map(|node| this.maybe_clone(id, node))
                    })
                    .into_iter()
                    .map(|(_, node)| node)
                    .collect();
                js::Node::Array(items)
            }
            Expr::Repeat(value_id, length) => {
                // `[value; n]` -> `__repeat(value, n)`: the value is evaluated once
                // (the argument) and copied into each slot (a primitive fills, an
                // aggregate clones per slot — see the helper).
                self.used_helpers.insert("__repeat");
                self.used_helpers.insert("__clone");
                let value = self.walk_entity(*value_id, block).unwrap_or(js::Node::Void);
                let length = self.array_length_or_report(*length, id);
                js::Node::Call(
                    Box::new(js::Node::Local("__repeat".to_string())),
                    vec![value, js::Node::Number(length.to_string(), None)],
                )
            }
            Expr::ArrayLen(subject_id, length) => {
                // `arr.len()` — the length is in the type. A pure subject folds to
                // the literal; a side-effectful one (`make().len()`, `grid[i].len()`)
                // reads `subject.length` in place instead — same value (the array is
                // a plain JS array), evaluated exactly once in source order.
                match self.array_length(*length) {
                    Some(length) if !self.expr_has_side_effects(*subject_id) => {
                        js::Node::Number(length.to_string(), None)
                    }
                    // A side-effectful subject, or a length this instance did
                    // not resolve: the array is a plain JS array, so its
                    // `.length` is the same value.
                    _ => {
                        let subject = self
                            .walk_entity(*subject_id, block)
                            .unwrap_or(js::Node::Void);
                        js::Node::Property(Box::new(subject), "length".to_string())
                    }
                }
            }
            Expr::Tuple(ids) => {
                // Tuples store flat: a tuple-typed element's value is itself a flat
                // array, so splice its slots in (`...elem`) rather than nesting it.
                // A `..e` element splices because it was WRITTEN as one — the type
                // rule already proved the operand a tuple (variadic-generics.md
                // §T.2), so it needs no type lookup and cannot lose the splice to a
                // missing one, which the type-driven test does for an element whose
                // expression caches no type of its own (a call, an `if`).
                // The splice is applied AFTER the ordered walk, so a spilled
                // element is the value and never the `...` around it (B452).
                let mut walked = self.walk_siblings_in_order(ids, block, |this, id, block| {
                    let walked = this.walk_entity(id, block)?;
                    Some(this.maybe_clone(id, walked))
                });
                // B569 §4.1: a literal matched by name stores its entries in
                // its type's order, and still evaluates them as WRITTEN — so
                // every entry whose value a later one could change is bound
                // to a `const` first, in written order, and the array reads
                // the bindings in storage order.
                if let Some(layout) = self.program.tuple_literal_layouts.get(&id).cloned()
                    && layout.len() == walked.len()
                {
                    for (entry_id, value) in walked.iter_mut() {
                        if self.sibling_value_is_settled(*entry_id, value) {
                            continue;
                        }
                        let temp = self.ng.next_name();
                        let evaluated = std::mem::replace(value, js::Node::Local(temp.clone()));
                        block.push(js::Node::ConstVariable(js::Variable {
                            name: temp,
                            value: Box::new(evaluated),
                        }));
                    }
                    let mut written: Vec<Option<(Id, js::Node<'src>)>> =
                        walked.into_iter().map(Some).collect();
                    walked = layout
                        .iter()
                        .filter_map(|written_index| written[*written_index].take())
                        .collect();
                }
                let items = walked
                    .into_iter()
                    .map(|(id, value)| {
                        let splices =
                            self.program.spread_elements.contains(&id) || self.is_tuple_typed(id);
                        if splices {
                            js::Node::Spread(Box::new(value))
                        } else {
                            value
                        }
                    })
                    .collect();
                js::Node::Array(items)
            }
            Expr::StructInitializer(_struct_id, assignments) => {
                // Walked in the order the literal WROTE its fields (B452: an
                // initializer that needs statements spills the ones before
                // it), then laid out in declaration order.
                let field_ids: Vec<Id> = assignments.values().copied().collect();
                let mut walked =
                    self.walk_siblings_in_order(&field_ids, block, |this, id, block| {
                        this.walk_entity(id, block)
                            .map(|node| this.maybe_clone(id, node))
                    });
                // B596: the array evaluates its items in DECLARATION order, so
                // a literal written in another order (`Point { y = f(), x =
                // g() }`) would run `g` before `f` — natively a Rust struct
                // literal runs them as written. As B569 §4.1 does for a tuple
                // matched by name, every initializer whose value a later one
                // could change is bound to a `const` first, in written order,
                // and the array reads the bindings in declaration order.
                let written_in_declaration_order = assignments
                    .keys()
                    .is_sorted_by(|earlier, later| earlier < later);
                if !written_in_declaration_order {
                    for (field_id, value) in walked.iter_mut() {
                        if self.sibling_value_is_settled(*field_id, value) {
                            continue;
                        }
                        let temp = self.ng.next_name();
                        let evaluated = std::mem::replace(value, js::Node::Local(temp.clone()));
                        block.push(js::Node::ConstVariable(js::Variable {
                            name: temp,
                            value: Box::new(evaluated),
                        }));
                    }
                }
                let mut properties = walked
                    .into_iter()
                    .filter_map(|(id, node)| {
                        assignments
                            .iter()
                            .find(|(_, field_id)| **field_id == id)
                            .map(|(index, _)| (index, node))
                    })
                    .collect::<Vec<_>>();
                properties.sort_by(|a, b| a.0.cmp(b.0));
                let items = properties.into_iter().map(|x| x.1).collect::<Vec<_>>();
                js::Node::Array(items)
            }
            Expr::Module(_module_id) => {
                // println!("SEEN MODULE");
                // let module = self.program.modules.get(module_id).expect("failed to find module by id");
                // self.walk_entities(&module.body.0, block);
                return None;
            }
        })
    }

    /// The JS value for an enum variant. `bool` lowers to a native boolean
    /// (`false`/`true`), a BACKED enum to its bare backing value — a number or a
    /// string — and every other enum to an array `[index, ...data]`.
    fn variant_value(
        &self,
        enum_id: Id,
        variant_index: usize,
        data: Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        if Some(enum_id) == self.program.bool_enum_id {
            return js::Node::Bool(variant_index == 1);
        }
        if let Some(value) = self.backed_variant_value(enum_id, variant_index) {
            return value;
        }
        let mut items = vec![js::Node::Number(variant_index.to_string(), None)];
        items.extend(data);
        js::Node::Array(items)
    }

    /// The bare backing value of a variant if `enum_id` is a backed enum, else
    /// `None` (it uses the array representation). `Align::Start` is the JS
    /// string `"start"` exactly as `Ordering::Greater` is the JS number `1`:
    /// one rule, two literal kinds (backed-enums.md §3.5).
    fn backed_variant_value(&self, enum_id: Id, variant_index: usize) -> Option<js::Node<'src>> {
        let enum_ = self.program.enums.get(&enum_id)?;
        enum_.backing?;
        match &enum_.variants.get(variant_index)?.backing_value {
            BackingValue::Int(discriminant) => {
                Some(js::Node::Number(discriminant.to_string(), None))
            }
            // The declaration carries the RAW literal text, so it unescapes at
            // emission exactly like any other string literal.
            BackingValue::Str(text) => Some(js::Node::String(Cow::Owned(
                crate::lexing::unescape_string(text).into_owned(),
            ))),
        }
    }

    /// The name of `enum_id` if it is a BACKED enum, else `None`. `bool` is
    /// excluded deliberately: it lowers to a native scalar through its own
    /// special case rather than through a backing value (§3.4 rejects a `bool`
    /// backing), and a `match` over it is not what §9's trap arm guards.
    fn backed_enum_name(&self, enum_id: Id) -> Option<&'src str> {
        if Some(enum_id) == self.program.bool_enum_id {
            return None;
        }
        let enum_ = self.program.enums.get(&enum_id)?;
        enum_.backing?;
        Some(enum_.name)
    }

    /// For a variant of an enum that lowers to a native scalar — `bool`
    /// (`subject === true`) or a backed enum (`subject === backing value`) — the
    /// equality test. `None` for array-form enums, which test the `[0]` slot.
    ///
    /// A string backing needs no new codegen path: this is the same `===` chain
    /// a `match` over a raw `str` already emits, with a `js::Node::String` where
    /// the `js::Node::Number` is (§1.4's probe P2).
    fn scalar_variant_test(
        &self,
        enum_id: Id,
        variant_index: usize,
        subject: &js::Node<'src>,
    ) -> Option<js::Node<'src>> {
        let value = if Some(enum_id) == self.program.bool_enum_id {
            js::Node::Bool(variant_index == 1)
        } else {
            self.backed_variant_value(enum_id, variant_index)?
        };
        Some(js::Node::Binary(
            BinaryOp::Eq,
            Box::new(subject.clone()),
            Box::new(value),
        ))
    }

    /// Every BACKED-enum test `pattern` carries, in source order, each paired
    /// with the accessor that reads the value it tests.
    ///
    /// This is §9's trap question asked of the pattern TREE rather than of its
    /// root (§11.6, B114). A backed enum reached through a payload —
    /// `Pair::Of(Align::Start)` — is the same hazard one level down: its `===`
    /// rides in the leg's condition, and the final leg drops that condition
    /// whole. The walk mirrors `compile_pattern`'s accessors exactly, so the
    /// value named at the trap is the value the dropped test compared.
    ///
    /// A backed enum has no payload variants (§3.3), so a backed test is always
    /// a LEAF — the walk never recurses through one, and a variant's payload is
    /// only descended for the array-form enums that have one.
    fn backed_pattern_tests(
        &self,
        pattern: &ExprPattern,
        subject: js::Node<'src>,
        out: &mut Vec<BackedTest<'src>>,
    ) {
        match pattern {
            // Irrefutable, or refutable against something that is not an enum
            // value: a literal pattern's domain is the primitive's own, which no
            // host value can leave.
            ExprPattern::Wildcard | ExprPattern::Binding(_) | ExprPattern::Literal(_) => {}
            ExprPattern::Variant(enum_id, _, payload) => {
                if let Some(enum_name) = self.backed_enum_name(*enum_id) {
                    out.push(BackedTest {
                        enum_name,
                        enum_id: *enum_id,
                        value: subject,
                    });
                    return;
                }
                // `bool` lowers to a native scalar too (and carries no payload),
                // but its two values ARE its domain — nothing to trap.
                if Some(*enum_id) == self.program.bool_enum_id {
                    return;
                }
                for (data_index, sub_pattern) in payload.iter().enumerate() {
                    let element = js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number((data_index + 1).to_string(), None)),
                    );
                    self.backed_pattern_tests(sub_pattern, element, out);
                }
            }
            ExprPattern::Tuple(elements) => {
                let mut leaves = Vec::new();
                self.flatten_tuple_pattern(elements, &subject, 0, &mut leaves);
                for (sub_pattern, element) in leaves {
                    self.backed_pattern_tests(sub_pattern, element, out);
                }
            }
            ExprPattern::Array(elements) => {
                for (index, sub_pattern) in elements.iter().enumerate() {
                    let element = js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number(index.to_string(), None)),
                    );
                    self.backed_pattern_tests(sub_pattern, element, out);
                }
            }
        }
    }

    /// `value === v1 || value === v2 || …` over every variant of a backed enum:
    /// the runtime question "is this one of its values AT ALL", which is a
    /// different question from "did this leg's test match". Only the trap block
    /// asks it, and only when one leg carries more than one backed test — see
    /// `Expr::Match`.
    fn backed_value_membership(
        &self,
        enum_id: Id,
        value: &js::Node<'src>,
    ) -> Option<js::Node<'src>> {
        let enum_ = self.program.enums.get(&enum_id)?;
        (0..enum_.variants.len())
            .filter_map(|variant_index| self.scalar_variant_test(enum_id, variant_index, value))
            .reduce(|a, b| js::Node::Binary(BinaryOp::Or, Box::new(a), Box::new(b)))
    }

    /// The runtime test for "is this value variant `variant_index` of
    /// `enum_id`" — a native scalar comparison for `bool`/backed enums, else
    /// the array's own discriminant slot at index 0. `compile_pattern`'s
    /// `Variant` arm builds exactly this (inline, for the pattern it is
    /// walking); B121's earlier-leg re-dispatch needs the same test for a leg
    /// it is NOT walking through `compile_pattern` (it reads straight off the
    /// leg list), so it is pulled out here rather than duplicated ad hoc.
    fn variant_tag_test(
        &self,
        enum_id: Id,
        variant_index: usize,
        subject: &js::Node<'src>,
    ) -> js::Node<'src> {
        self.scalar_variant_test(enum_id, variant_index, subject)
            .unwrap_or_else(|| {
                js::Node::Binary(
                    BinaryOp::Eq,
                    Box::new(js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number("0".to_string(), None)),
                    )),
                    Box::new(js::Node::Number(variant_index.to_string(), None)),
                )
            })
    }

    /// Whether two trap accessors read the exact same slot. Restricted to the
    /// `Local`/`PropertyIndex`/`Number` shapes `backed_pattern_tests` ever
    /// builds (a chain of property reads off the match subject) — B121's
    /// per-variant grouping uses it to tell "the same `Align` slot, tested by
    /// two different legs of the same variant" from "two different slots that
    /// happen to share an enum", without a general `js::Node` equality that
    /// would have to answer for every other variant too. Anything outside
    /// that shape compares unequal, which only costs a redundant (harmless)
    /// trap test — never a wrong one.
    fn same_trap_accessor(a: &js::Node<'src>, b: &js::Node<'src>) -> bool {
        match (a, b) {
            (js::Node::Local(left), js::Node::Local(right)) => left == right,
            (js::Node::Number(left, _), js::Node::Number(right, _)) => left == right,
            (
                js::Node::PropertyIndex(left_object, left_index),
                js::Node::PropertyIndex(right_object, right_index),
            ) => {
                Self::same_trap_accessor(left_object, right_object)
                    && Self::same_trap_accessor(left_index, right_index)
            }
            _ => false,
        }
    }

    /// proposal/lazy.md §1 — what a call site emits for an argument standing in
    /// a `lazy` parameter. `None` for every other argument, which is every
    /// argument in a program that writes no `lazy`.
    ///
    /// Two answers, decided by the analyzer (`record_lazy_arguments`) rather
    /// than re-derived here, because the question is "what did this call
    /// resolve to" and that is the solver's answer:
    ///
    /// - a FORWARD — the argument is a bare reference to a binding that already
    ///   holds a cell, so the cell travels as-is. One memo however deep the
    ///   chain, which is the whole of §1's forwarding rule: the eventual first
    ///   read forces the ORIGINAL thunk, and nothing in between re-wraps it;
    /// - a THUNK — `__lazy(<name>, () => <the expression>)`. The expression is
    ///   walked into the closure's OWN block, so every statement its lowering
    ///   needs (temporaries, short-circuit slots, scope-end teardown) lands
    ///   INSIDE the thunk. Walking it into the enclosing block would evaluate at
    ///   the call site the very thing the whole feature defers. A thunk for a
    ///   BY-VALUE parameter (`by_value`) returns the value, read through a
    ///   scalar view as the eager argument is (B685: `unwrap_or`'s `lazy
    ///   fallback`, handed `&0` over an option whose payload B577 reads out).
    fn lazy_argument(&mut self, argument_id: Id, by_value: bool) -> Option<js::Node<'src>> {
        if self.program.lazy_argument_forwards.contains(&argument_id) {
            let Some(Expr::Local(binding)) = self.program.entity_map.get(&argument_id) else {
                return None;
            };
            let binding = *binding;
            self.referenced_globals.insert(binding);
            return Some(js::Node::Local(self.ng.name_for(binding)));
        }
        let name = *self.program.lazy_argument_thunks.get(&argument_id)?;
        let mark = self.pending_temporaries.len();
        let mut body: Vec<js::Node<'src>> = Vec::new();
        let value = if by_value {
            self.walk_value_read(argument_id, &mut body)
        } else {
            self.walk_entity(argument_id, &mut body)
        };
        if let Some(value) = value {
            // The same tail seam a closure body takes (B152): a divergent tail
            // is the statement, never a value to `return`.
            if value.is_divergent() {
                body.push(value);
            } else {
                body.push(js::Node::Return(Box::new(value)));
            }
        }
        self.seal_pending_temporaries(mark, &mut body);
        self.used_helpers.insert("__lazy");
        Some(js::Node::Call(
            Box::new(js::Node::Local("__lazy".to_string())),
            vec![
                js::Node::String(std::borrow::Cow::Owned(name.to_string())),
                js::Node::Closure(js::Closure {
                    parameters: Vec::new(),
                    body,
                    is_async: false,
                    origin: None,
                }),
            ],
        ))
    }

    /// The `__enum_trap` sequence for a set of backed tests read while
    /// reaching one point of a match: `K` tests become `K − 1`
    /// membership-guarded traps and one bare one (backed-enums.md §12.1) —
    /// the last needs no guard because it is what is left once none of the
    /// others answered. Factored out of `Expr::Match`'s final-leg trap so
    /// B121's earlier-leg re-dispatch can build the identical shape for a
    /// DIFFERENT reason to be there (a variant whose own legs, not the final
    /// one, exhausted their literals) without a second implementation to
    /// drift out of step with the first.
    fn trap_body(&mut self, tests: Vec<BackedTest<'src>>) -> Vec<js::Node<'src>> {
        self.used_helpers.insert("__enum_trap");
        let final_test = tests.len() - 1;
        let mut body = Vec::new();
        for (index, test) in tests.into_iter().enumerate() {
            let trap = js::Node::Call(
                Box::new(js::Node::Local("__enum_trap".to_string())),
                vec![
                    js::Node::String(Cow::Borrowed(test.enum_name)),
                    test.value.clone(),
                ],
            );
            match self.backed_value_membership(test.enum_id, &test.value) {
                Some(membership) if index < final_test => {
                    body.push(js::Node::If(js::IfBranch::If(
                        Box::new(js::Node::Unary('!', Box::new(membership))),
                        vec![trap],
                        None,
                    )))
                }
                _ => body.push(trap),
            }
        }
        body
    }

    /// B53 (rule 1): whether this capture's slot read copies AT THIS EMISSION.
    fn capture_copies(&self, capture_id: Id) -> bool {
        self.copy_applies(self.program.capture_clone_sites.get(&capture_id))
    }

    /// B81/B88: whether this capture must become a real declaration on the
    /// alias path even when it owes no copy — see
    /// [`Program::materialized_captures`].
    fn capture_materializes(&self, capture_id: Id) -> bool {
        self.program.materialized_captures.contains(&capture_id)
    }

    /// Emits a match as an else-if chain, each leg's test the conjunction of its
    /// pattern and its guard. The shape every match had before B59, and the one
    /// every match without a statement slot still has.
    fn emit_match_chain(&mut self, legs: Vec<MatchLeg<'src>>, block: &mut Vec<js::Node<'src>>) {
        let mut chain: Option<js::IfBranch<'src>> = None;
        for leg in legs.into_iter().rev() {
            let condition = match (leg.pattern_condition, leg.guard_condition) {
                (Some(pattern), Some(guard)) => Some(js::Node::Binary(
                    BinaryOp::And,
                    Box::new(pattern),
                    Box::new(guard),
                )),
                (Some(condition), None) | (None, Some(condition)) => Some(condition),
                (None, None) => None,
            };
            chain = Some(match condition {
                None => js::IfBranch::Else(leg.body),
                Some(condition) => {
                    js::IfBranch::If(Box::new(condition), leg.body, chain.map(Box::new))
                }
            });
        }
        match chain {
            // A lone catch-all needs no branching at all.
            Some(js::IfBranch::Else(body)) => block.extend(body),
            Some(chain) => block.push(js::Node::If(chain)),
            None => {}
        }
    }

    /// Emits a match whose legs need statement slots (B59): an else-if chain has
    /// nowhere to put the statements a guard hoists — an `is` test, a `?` lift, a
    /// nested `match` — so the guard's temporaries were walked and dropped, and
    /// the emitted condition referenced a name that was never declared.
    ///
    /// The legs become a flat statement sequence instead. Each leg's slot is the
    /// body of its own pattern test, so its prelude runs only once the pattern
    /// has matched (a guard's temporary may read a payload slot that only exists
    /// on the matched variant), and a `matched` flag stands in for the `else`s.
    fn emit_match_sequence(&mut self, legs: Vec<MatchLeg<'src>>, block: &mut Vec<js::Node<'src>>) {
        let matched_name = self.ng.next_name();
        block.push(js::Node::LetVariable(js::Variable {
            name: matched_name.clone(),
            value: Box::new(js::Node::Bool(false)),
        }));
        let leg_count = legs.len();
        for (index, leg) in legs.into_iter().enumerate() {
            let mut body = leg.body;
            // Nothing follows the final leg to fall through to, so it has no
            // flag to set — whether it is the `else` (unguarded) or keeps a test
            // of its own (a guarded final leg, B115).
            if index + 1 < leg_count {
                // Record the match BEFORE the body runs, so a body that returns,
                // breaks, or continues cannot leave the flag behind.
                body.insert(
                    0,
                    js::Node::Assignment(
                        Box::new(js::Node::Local(matched_name.clone())),
                        Box::new(js::Node::Bool(true)),
                    ),
                );
            }
            let mut slot = leg.prelude;
            match leg.guard_condition {
                Some(guard) => {
                    slot.push(js::Node::If(js::IfBranch::If(Box::new(guard), body, None)))
                }
                None => slot.extend(body),
            }
            // Every leg but the first falls through only while nothing has
            // matched; the first has nothing before it to fall through from.
            let unmatched =
                || js::Node::Unary('!', Box::new(js::Node::Local(matched_name.clone())));
            let test = match (index == 0, leg.pattern_condition) {
                (true, pattern) => pattern,
                (false, None) => Some(unmatched()),
                (false, Some(pattern)) => Some(js::Node::Binary(
                    BinaryOp::And,
                    Box::new(unmatched()),
                    Box::new(pattern),
                )),
            };
            match test {
                None => block.extend(slot),
                Some(test) => {
                    block.push(js::Node::If(js::IfBranch::If(Box::new(test), slot, None)))
                }
            }
        }
    }

    /// Emits `lhs && rhs` / `lhs || rhs` where the right operand needed
    /// STATEMENTS (B224), keeping them on the short-circuit's own side of the
    /// test. `scratch` is what walking the right operand emitted, `mark` the
    /// resource-temporary watermark from before that walk.
    ///
    /// Two shapes, and the first is preferred because it leaves the operator an
    /// EXPRESSION — so an `if` head, a `while` head, a `let` initializer and a
    /// nested operand all keep taking one node:
    ///
    /// - **A comma sequence.** Every scratch statement becomes an expression: a
    ///   `const`/`let` splits into an UNINITIALIZED declaration hoisted to the
    ///   enclosing block and an assignment inside the sequence, and everything
    ///   else is already one. `$a[0] === 0 && (($b = $a[1][0]), $b[0] === 0)`.
    ///
    ///   The hoist is not a convenience — it is what keeps B187's continuation
    ///   nameable. `if !(a is Some(let x) && x.f is Some(let y)) { ret; }
    ///   print(y)` reads `y` AFTER the `if`, and `y` aliases (or is declared
    ///   from) the right operand's temp, so that declaration cannot be nested
    ///   inside the condition. It is sound because the continuation is reached
    ///   only when the whole `&&` was true, which is exactly when the sequence
    ///   ran and assigned it.
    ///
    /// - **A statement fallback**, when some part has no expression form: an
    ///   if-expression's `if`, a resource temporary's `try`/`finally`, or a
    ///   divergent operand (`is_divergent`, B152 — a statement everywhere).
    ///   `let $r = lhs; if ($r) { <scratch> $r = rhs; }` — `if (!$r)` for `||`
    ///   — with the operator yielding `$r`. That is `&&`/`||` exactly: JS
    ///   yields the LEFT operand when it settles the test and the right one
    ///   otherwise, which is what the conditional overwrite of `$r` does.
    fn emit_short_circuit(
        &mut self,
        op: BinaryOp,
        lhs: js::Node<'src>,
        t_rhs: js::Node<'src>,
        scratch: Vec<js::Node<'src>>,
        mark: usize,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let expressible = self.pending_temporaries.len() == mark
            && !t_rhs.is_divergent()
            && scratch.iter().all(Self::node_is_expressible);
        if expressible {
            let mut sequence = Vec::with_capacity(scratch.len() + 1);
            for node in scratch {
                match node {
                    js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
                        // Declared `undefined` rather than with its own value:
                        // the value is what must not run yet. (The same split
                        // `hoist_declaration_out_of` makes when a temporary's
                        // `try` closes over a declaration.)
                        let already_split = matches!(*variable.value, js::Node::Void);
                        block.push(js::Node::LetVariable(js::Variable {
                            name: variable.name.clone(),
                            value: Box::new(js::Node::Void),
                        }));
                        // A declaration THIS split already made one level in —
                        // a nested `&&`'s own hoist — re-declares here and has
                        // nothing left to assign; emitting `($b = undefined)`
                        // into the sequence would be a no-op written out.
                        if !already_split {
                            sequence.push(js::Node::Assignment(
                                Box::new(js::Node::Local(variable.name)),
                                variable.value,
                            ));
                        }
                    }
                    node => sequence.push(node),
                }
            }
            // Every scratch statement was a declaration and nothing was left to
            // run before the operand: the hoists alone did the work, and the
            // operator emits as it always did.
            if sequence.is_empty() {
                return binary(op, lhs, t_rhs);
            }
            sequence.push(t_rhs);
            return binary(op, lhs, js::Node::Sequence(sequence));
        }
        let result_name = self.ng.next_name();
        block.push(js::Node::LetVariable(js::Variable {
            name: result_name.clone(),
            value: Box::new(lhs),
        }));
        let mut branch_body = scratch;
        if t_rhs.is_divergent() {
            branch_body.push(t_rhs);
        } else {
            branch_body.push(js::Node::Assignment(
                Box::new(js::Node::Local(result_name.clone())),
                Box::new(t_rhs),
            ));
        }
        // A resource temporary the right operand lifted is closed HERE, inside
        // the branch that acquired it: the `finally` then covers the operand's
        // own use of the value (the assignment is already in `branch_body`) and
        // nothing outside the short-circuit, and the pending entry's index —
        // recorded against `scratch`, which `branch_body` still is — is the one
        // `close_temporaries` reads.
        self.close_temporaries(mark, 0, &mut branch_body);
        let test = match op {
            BinaryOp::And => js::Node::Local(result_name.clone()),
            _ => js::Node::Unary('!', Box::new(js::Node::Local(result_name.clone()))),
        };
        block.push(js::Node::If(js::IfBranch::If(
            Box::new(test),
            branch_body,
            None,
        )));
        js::Node::Local(result_name)
    }

    /// Whether an emitted STATEMENT also has an expression form — whether it
    /// can be spliced into a [`js::Node::Sequence`] (B224). A declaration
    /// counts: `emit_short_circuit` splits it into a hoisted declaration and an
    /// assignment. Nothing with a body of its own does, and nothing divergent
    /// does; both take the statement fallback instead.
    ///
    /// Exhaustive on purpose — a new JS node has to answer this question rather
    /// than inherit a wrong default, because saying "yes" wrongly emits a
    /// bundle that does not parse.
    fn node_is_expressible(node: &js::Node<'src>) -> bool {
        match node {
            js::Node::ConstVariable(_)
            | js::Node::LetVariable(_)
            | js::Node::Assignment(_, _)
            | js::Node::Call(_, _)
            | js::Node::Await(_)
            | js::Node::Binary(_, _, _)
            | js::Node::Unary(_, _)
            | js::Node::Property(_, _)
            | js::Node::PropertyIndex(_, _)
            | js::Node::Array(_)
            | js::Node::Vtable(_)
            | js::Node::Closure(_)
            | js::Node::Sequence(_)
            | js::Node::Local(_)
            | js::Node::Number(_, _)
            | js::Node::String(_)
            | js::Node::Bool(_)
            | js::Node::Null
            | js::Node::Void
            // E257 S5: a statement mark prints nothing of its own, and a
            // sequence carries it onto the item after it.
            | js::Node::Mark(_) => true,
            js::Node::At(_, inner) => Self::node_is_expressible(inner),
            // A block form (no expression spelling), a hoisted `function`
            // declaration, a `...spread` (legal only inside a literal), or a
            // divergent statement.
            js::Node::If(_)
            | js::Node::While(_, _)
            | js::Node::ForOf(_, _, _)
            | js::Node::Try(_, _)
            | js::Node::Labeled(_, _)
            | js::Node::Function(_)
            | js::Node::Spread(_)
            | js::Node::Return(_)
            | js::Node::Break
            | js::Node::BreakLabel(_)
            | js::Node::Continue
            | js::Node::Throw(_) => false,
        }
    }

    /// Turn an ALIASED pattern's captures (`is`, a guarded match leg) into real
    /// declarations. That path binds nothing — each capture is recorded as an
    /// accessor into the subject and substituted at every reference — so a
    /// capture that owes anything gets a declaration here, and its alias
    /// re-points at the declared name.
    ///
    /// Two independent reasons to declare one, and they compose into one
    /// statement:
    ///
    /// - **B53 (rule 1) — it COPIES.** The declaration wraps the slot read in
    ///   `__clone`; the alias alone would hand the body the subject's own
    ///   storage. Captures that share or move own nothing to copy and keep
    ///   their accessor, which is what keeps the elisions free — and a RESOURCE
    ///   capture never copies (R1).
    /// - **B81/B88 — it must be READ at the match.** A subject whose storage a
    ///   write can reach IN PLACE — through a writable view, or through a
    ///   COMPONENT write / `&mut` / `&mut self` call on an owned place — is
    ///   mutated under the temp, so an accessor re-read later in the leg
    ///   returns post-write state. The declaration freezes the read without
    ///   touching the value: no `__clone`, so a SHARE stays a share and a
    ///   resource stays the loan B62's leg teardown destroys through
    ///   (`capture_drop_nodes` reads the alias table after this runs, so it
    ///   finds the declared name and destroys the very value the leg
    ///   captured).
    ///
    /// WHERE `out` goes decides WHEN that happens, and the callers answer
    /// differently: an `is` test emits into the statements before it (reading an
    /// unmatched payload yields `undefined`, so a failing test pays nothing),
    /// while a guarded leg picks between its prelude and its body once the guard
    /// has been walked (see `Expr::Match`).
    fn materialize_captures(&mut self, pattern: &ExprPattern, out: &mut Vec<js::Node<'src>>) {
        for capture_id in Self::pattern_capture_ids(pattern) {
            let copies = self.capture_copies(capture_id);
            // B504: a capture a view is taken of is a CELL, declared like every
            // boxed binder — an alias into the subject has no slot of its own
            // for `&capture` to name.
            let boxed = self.local_is_boxed(capture_id);
            if !copies && !boxed && !self.capture_materializes(capture_id) {
                continue;
            }
            let Some(accessor) = self.is_bindings.get(&capture_id).cloned() else {
                continue;
            };
            let read = if copies {
                self.used_helpers.insert("__clone");
                js::Node::Call(
                    Box::new(js::Node::Local("__clone".to_string())),
                    vec![accessor],
                )
            } else {
                accessor
            };
            let name = self.ng.name_for(capture_id);
            let variable = js::Variable {
                name: name.clone(),
                value: Box::new(self.declare_cell_if_boxed(capture_id, read)),
            };
            let mutable = self
                .program
                .variables
                .get(&capture_id)
                .is_some_and(|variable| variable.mutable);
            // B150: a capture an explicit `drop(c)` empties is rebound once.
            out.push(if mutable || self.slot_is_emptied_early(capture_id) {
                js::Node::LetVariable(variable)
            } else {
                js::Node::ConstVariable(variable)
            });
            // A boxed capture's every read and write goes through its slot.
            let accessor = if boxed {
                js::Node::PropertyIndex(
                    Box::new(js::Node::Local(name)),
                    Box::new(js::Node::Number("0".to_string(), None)),
                )
            } else {
                js::Node::Local(name)
            };
            self.is_bindings.insert(capture_id, accessor);
        }
    }

    // Compiles a match pattern against the JS expression holding the value it
    // matches: variant tests are appended to `conditions` and capture
    // declarations to `bindings`.
    /// Compiles a pattern for an `is` test: collects the boolean test conditions
    /// and records each capture as an alias to the subject's payload slot (so
    /// references compile to `t[i]` rather than a binding statement). A capture
    /// that owes a copy is turned into a real binding afterwards by
    /// `materialize_captures` — the alias alone would hand the body the
    /// subject's own storage.
    fn compile_is_pattern(
        &mut self,
        pattern: &ExprPattern,
        subject: js::Node<'src>,
        conditions: &mut Vec<js::Node<'src>>,
    ) {
        match pattern {
            ExprPattern::Wildcard => {}
            ExprPattern::Binding(capture_id) => {
                let subject = self.payload_view_capture_value(*capture_id, subject);
                self.is_bindings.insert(*capture_id, subject);
            }
            ExprPattern::Variant(enum_id, variant_index, payload) => {
                // `bool` and numeric enums lower to native values (see
                // `compile_pattern`), so they test by value, not array slot.
                if let Some(test) = self.scalar_variant_test(*enum_id, *variant_index, &subject) {
                    conditions.push(test);
                    return;
                }
                conditions.push(js::Node::Binary(
                    BinaryOp::Eq,
                    Box::new(js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number("0".to_string(), None)),
                    )),
                    Box::new(js::Node::Number(variant_index.to_string(), None)),
                ));
                for (data_index, sub_pattern) in payload.iter().enumerate() {
                    let element = js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number((data_index + 1).to_string(), None)),
                    );
                    self.compile_is_pattern(sub_pattern, element, conditions);
                }
            }
            ExprPattern::Tuple(elements) => {
                let mut leaves = Vec::new();
                self.flatten_tuple_pattern(elements, &subject, 0, &mut leaves);
                for (sub_pattern, element) in leaves {
                    self.compile_is_pattern(sub_pattern, element, conditions);
                }
            }
            // Array binders are irrefutable and parse only in binder position
            // (`let`/parameters) in v1, so an `is`/match array pattern cannot
            // reach here — but sub-patterns recurse defensively, condition-free.
            ExprPattern::Array(elements) => {
                for (index, sub_pattern) in elements.iter().enumerate() {
                    let element = js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number(index.to_string(), None)),
                    );
                    self.compile_is_pattern(sub_pattern, element, conditions);
                }
            }
            ExprPattern::Literal(literal_id) => {
                conditions.push(self.literal_equality(*literal_id, subject));
            }
        }
    }

    /// Flattens a tuple pattern's elements to `(sub-pattern, subject-slot)` leaves
    /// for flat storage: a nested tuple pattern recurses (accumulating the flat
    /// offset), a width-1 element reads `subject[offset]`, and a multi-slot capture
    /// (a binding/wildcard of tuple type) reslices `subject.slice(offset, end)`.
    ///
    /// Each element carries its TYPE and the width is computed here, under the
    /// instance's substitution (B310) — the pattern was resolved once for a
    /// generic body, where an element typed `V` looks one slot wide however wide
    /// the binding makes it.
    fn flatten_tuple_pattern<'a>(
        &self,
        elements: &'a [(ExprPattern, TypeId)],
        subject: &js::Node<'src>,
        base: usize,
        out: &mut Vec<(&'a ExprPattern, js::Node<'src>)>,
    ) {
        let mut offset = base;
        for (sub_pattern, element_type_id) in elements {
            let width = self.flat_width(*element_type_id);
            match sub_pattern {
                ExprPattern::Tuple(inner) => {
                    self.flatten_tuple_pattern(inner, subject, offset, out);
                }
                _ if width == 1 => out.push((
                    sub_pattern,
                    js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number(offset.to_string(), None)),
                    ),
                )),
                _ => out.push((
                    sub_pattern,
                    js::Node::Call(
                        Box::new(js::Node::Property(
                            Box::new(subject.clone()),
                            "slice".to_string(),
                        )),
                        vec![
                            js::Node::Number(offset.to_string(), None),
                            js::Node::Number((offset + width).to_string(), None),
                        ],
                    ),
                )),
            }
            offset += width;
        }
    }

    /// B397 — a tuple comprehension `(x in source => body)` emitted UNROLLED,
    /// for the instance whose flat layout a runtime `.map` would get wrong.
    ///
    /// The source is a mapped tuple `(U in T: F<U>)`; in this instance `T` is a
    /// concrete tuple `(X0, .., Xn)`, so element `i` is `F[U := Xi]`, which is
    /// `width(F[U := Xi])` slots of the flat source array, and the body's value
    /// for it is `B[U := Xi]` — spliced into the result when it is a tuple. With
    /// every source element one non-tuple slot and every result a non-tuple,
    /// `.map` is exactly right and this answers `None`, which is what keeps every
    /// comprehension that was correct byte-identical (`combine` over scalar
    /// cells). Otherwise: the source is evaluated ONCE into a temporary, each
    /// element is read at its flat offset (a slot, or a `.slice` for a
    /// multi-slot element), and the body runs once per element as `((x) =>
    /// body)(element)` with `U` bound to that element's type while it is
    /// emitted — so a call inside the body specializes per element too.
    ///
    /// `combine((SignalCell::new((1, 2)), SignalCell::new("c")))` is the
    /// exhibit: the `.map` answered `[[1, 2], "c"]`, which the flat reader
    /// `((x, y), l)` read as `x = 1,2`, `y = c`, `l = undefined`.
    fn unrolled_comprehension(
        &mut self,
        comprehension_id: Id,
        binder_id: Id,
        source_id: Id,
        body_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> Option<js::Node<'src>> {
        // A122: the walk's own view — its fresh binder over the family — which
        // is also what a `T: (2..)` VALUE source is read as (`(U in T: U)`).
        let source_type_id = match self.program.tuple_walk_views.get(&comprehension_id) {
            Some(view_id) => *view_id,
            None => self.expr_type_id(source_id)?,
        };
        let Some(Type::Mapped(binder, source_tuple, template)) = self
            .program
            .type_id_to_type_map
            .get(&source_type_id)
            .cloned()
        else {
            return None;
        };
        let comprehension_type_id = self.expr_type_id(comprehension_id)?;
        let Some(Type::Mapped(_, _, body_template)) = self
            .program
            .type_id_to_type_map
            .get(&comprehension_type_id)
            .cloned()
        else {
            return None;
        };
        let Some(Type::Tuple(elements, _)) = self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(source_tuple))
            .cloned()
        else {
            return None;
        };
        // Each element's (source width, whether the body's value is a tuple).
        let mut layout: Vec<(TypeId, usize, bool)> = Vec::with_capacity(elements.len());
        for element in &elements {
            let element = self.resolve_type_id(*element);
            let outer = self.enter_comprehension_element(binder, element);
            let source_width = self.flat_width(template);
            let source_is_tuple = matches!(
                self.program
                    .type_id_to_type_map
                    .get(&self.resolve_type_id(template)),
                Some(Type::Tuple(_, _))
            );
            let result_is_tuple = matches!(
                self.program
                    .type_id_to_type_map
                    .get(&self.resolve_type_id(body_template)),
                Some(Type::Tuple(_, _))
            );
            self.current_substitution = outer;
            if source_is_tuple && source_width == 1 {
                // A one-slot tuple element still reads as an ARRAY; `.slice`
                // below is what gives it one.
                layout.push((element, usize::MAX, result_is_tuple));
            } else {
                layout.push((element, source_width, result_is_tuple));
            }
        }
        // B399: a binder that inherits an ELEMENT bound (`T: (2..:
        // PartialEq)`) lets the body dispatch through it — `==`, `to_string()`
        // — and a dispatch is chosen per element type. One shared `.map` body
        // has no element type to choose by, so a bounded binder always unrolls.
        let binder_is_bounded = self.program.generic_bounds.contains_key(&binder);
        if !binder_is_bounded
            && layout
                .iter()
                .all(|(_, width, result_is_tuple)| *width == 1 && !*result_is_tuple)
        {
            return None;
        }
        let source = self.walk_entity(source_id, block).unwrap_or(js::Node::Void);
        let source = match source {
            js::Node::Local(name) => js::Node::Local(name),
            other => {
                let name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: name.clone(),
                    value: Box::new(other),
                }));
                js::Node::Local(name)
            }
        };
        let parameter_name = self.ng.name_for(binder_id);
        let mut offset = 0usize;
        let mut items = Vec::with_capacity(layout.len());
        for (element, width, result_is_tuple) in layout {
            let slots = match width {
                usize::MAX => 1,
                width => width,
            };
            let slot = match width {
                1 => js::Node::PropertyIndex(
                    Box::new(source.clone()),
                    Box::new(js::Node::Number(offset.to_string(), None)),
                ),
                _ => js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(source.clone()),
                        "slice".to_string(),
                    )),
                    vec![
                        js::Node::Number(offset.to_string(), None),
                        js::Node::Number((offset + slots).to_string(), None),
                    ],
                ),
            };
            offset += slots;
            let outer = self.enter_comprehension_element(binder, element);
            let mut body = Vec::new();
            if let Some(value) = self.walk_entity(body_id, &mut body) {
                body.push(js::Node::Return(Box::new(value)));
            }
            self.current_substitution = outer;
            let call = js::Node::Call(
                Box::new(js::Node::Closure(js::Closure {
                    parameters: vec![js::Parameter {
                        name: parameter_name.clone(),
                    }],
                    body,
                    is_async: false,
                    origin: None,
                })),
                vec![slot],
            );
            items.push(match result_is_tuple {
                true => js::Node::Spread(Box::new(call)),
                false => call,
            });
        }
        Some(js::Node::Array(items))
    }

    /// A122 §4.4 — a `for` over a tuple FAMILY, whose body the analyzer checked
    /// once at the view's binder `U`. Emitted by the same rule as a
    /// comprehension (`unrolled_comprehension`): where every element is one
    /// non-tuple slot and `U` carries no bound to dispatch through, the flat
    /// array IS the element sequence and a native `for...of` walks it; anything
    /// else walks the POSITIONS, and each position's branch binds its element
    /// (a slot, or a `.slice`) and emits the body with `U` bound to that
    /// element's type. The branches sit in one `for...of`, so `break` and
    /// `continue` keep their meaning.
    fn tuple_for_each(
        &mut self,
        view_id: TypeId,
        iterable: js::Node<'src>,
        item_id: Option<Id>,
        body: &(Vec<Id>, Id),
        block: &mut Vec<js::Node<'src>>,
    ) {
        let binding = item_id
            .map(|item_id| self.ng.name_for(item_id))
            .unwrap_or_else(|| "_".to_string());
        let Some(Type::Mapped(binder, _, _)) =
            self.program.type_id_to_type_map.get(&view_id).cloned()
        else {
            let t_body = self.walk_loop_body_nodes(&body.0, body.1);
            block.push(js::Node::ForOf(binding, Box::new(iterable), t_body));
            return;
        };
        let elements = self.tuple_family_elements(view_id);
        let positions = self.tuple_positions(view_id);
        let bounded = self.program.generic_bounds.contains_key(&binder);
        let (Some(elements), Some(positions)) = (elements, positions) else {
            let t_body = self.walk_loop_body_nodes(&body.0, body.1);
            block.push(js::Node::ForOf(binding, Box::new(iterable), t_body));
            return;
        };
        let one_slot_each = positions
            .iter()
            .enumerate()
            .all(|(at, (offset, _, is_tuple))| !*is_tuple && *offset == at);
        if one_slot_each && !bounded {
            let t_body = self.walk_loop_body_nodes(&body.0, body.1);
            block.push(js::Node::ForOf(binding, Box::new(iterable), t_body));
            return;
        }
        let tuple = match iterable {
            js::Node::Local(name) => js::Node::Local(name),
            other => {
                let name = self.ng.next_name();
                block.push(js::Node::ConstVariable(js::Variable {
                    name: name.clone(),
                    value: Box::new(other),
                }));
                js::Node::Local(name)
            }
        };
        let position_name = self.ng.next_name();
        let mut chain: Option<js::IfBranch<'src>> = None;
        let branches: Vec<(usize, (usize, usize, bool), Vec<(TypeId, TypeId)>)> = positions
            .into_iter()
            .zip(elements)
            .enumerate()
            .map(|(at, (position, (_, bindings)))| (at, position, bindings))
            .collect();
        let count = branches.len();
        for (at, (offset, width, is_tuple), bindings) in branches.into_iter().rev() {
            let element = match is_tuple {
                false => js::Node::PropertyIndex(
                    Box::new(tuple.clone()),
                    Box::new(js::Node::Number(offset.to_string(), None)),
                ),
                true => js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(tuple.clone()),
                        "slice".to_string(),
                    )),
                    vec![
                        js::Node::Number(offset.to_string(), None),
                        js::Node::Number((offset + width).to_string(), None),
                    ],
                ),
            };
            // `U` bound to this position's element (the view's own binding is
            // the last its family walk recorded), under whatever the family's
            // own mappings bound on the way.
            let mut inner = self.current_substitution.clone();
            inner.extend(bindings);
            let outer = std::mem::replace(&mut self.current_substitution, inner);
            let mut branch = vec![js::Node::ConstVariable(js::Variable {
                name: binding.clone(),
                value: Box::new(element),
            })];
            branch.extend(self.walk_loop_body_nodes(&body.0, body.1));
            self.current_substitution = outer;
            let test = js::Node::Binary(
                BinaryOp::Eq,
                Box::new(js::Node::Local(position_name.clone())),
                Box::new(js::Node::Number(at.to_string(), None)),
            );
            chain = Some(js::IfBranch::If(
                Box::new(test),
                branch,
                chain.map(Box::new),
            ));
        }
        let loop_body = chain
            .map(|chain| vec![js::Node::If(chain)])
            .unwrap_or_default();
        block.push(js::Node::ForOf(
            position_name,
            Box::new(js::Node::Array(
                (0..count)
                    .map(|at| js::Node::Number(at.to_string(), None))
                    .collect(),
            )),
            loop_body,
        ));
    }

    /// B183 — a ZIPPED comprehension `(a in aa, b in bb => body)`, whose sources
    /// are one family (the analyzer checked it), emitted UNROLLED: each source
    /// evaluated once, and per position the body run as `((a, b) =>
    /// body)(aa_i, bb_i)` with the walk's `U` bound to that position's element,
    /// each source's element read at ITS OWN flat offset (the sources are
    /// different mappings of one family, so their layouts differ), and a
    /// tuple-valued result spliced. A family still abstract here (no instance
    /// binds it) walks the first source's array by index, reading the others at
    /// the same index — exact when every element is one slot.
    fn zipped_comprehension(
        &mut self,
        comprehension_id: Id,
        bindings: &[(Id, Id)],
        body_id: Id,
        block: &mut Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let mut sources = Vec::with_capacity(bindings.len());
        for (_, source_id) in bindings {
            let source = self
                .walk_entity(*source_id, block)
                .unwrap_or(js::Node::Void);
            let source = match source {
                js::Node::Local(name) => js::Node::Local(name),
                other => {
                    let name = self.ng.next_name();
                    block.push(js::Node::ConstVariable(js::Variable {
                        name: name.clone(),
                        value: Box::new(other),
                    }));
                    js::Node::Local(name)
                }
            };
            sources.push(source);
        }
        let parameters: Vec<js::Parameter> = bindings
            .iter()
            .map(|(binder_id, _)| js::Parameter {
                name: self.ng.name_for(*binder_id),
            })
            .collect();
        let views = self
            .program
            .tuple_zip_views
            .get(&comprehension_id)
            .cloned()
            .unwrap_or_default();
        let result_template = self.expr_type_id(comprehension_id).and_then(|type_id| {
            match self.program.type_id_to_type_map.get(&type_id) {
                Some(Type::Mapped(_, _, template)) => Some(*template),
                _ => None,
            }
        });
        let layouts: Option<Vec<(Vec<(usize, usize, bool)>, Vec<Vec<(TypeId, TypeId)>>)>> = views
            .iter()
            .map(|view| {
                let positions = self.tuple_positions(*view)?;
                let elements = self.tuple_family_elements(*view)?;
                Some((
                    positions,
                    elements.into_iter().map(|(_, bindings)| bindings).collect(),
                ))
            })
            .collect();
        let Some(layouts) = layouts.filter(|layouts| layouts.len() == bindings.len()) else {
            // The abstract fallback: index the other sources in step.
            let index_name = "$zip".to_string();
            let mut body = Vec::new();
            for (parameter, source) in parameters.iter().zip(&sources).skip(1) {
                body.push(js::Node::ConstVariable(js::Variable {
                    name: parameter.name.clone(),
                    value: Box::new(js::Node::PropertyIndex(
                        Box::new(source.clone()),
                        Box::new(js::Node::Local(index_name.clone())),
                    )),
                }));
            }
            if let Some(value) = self.walk_entity(body_id, &mut body) {
                body.push(js::Node::Return(Box::new(value)));
            }
            return js::Node::Call(
                Box::new(js::Node::Property(
                    Box::new(sources[0].clone()),
                    "map".to_string(),
                )),
                vec![js::Node::Closure(js::Closure {
                    parameters: vec![parameters[0].clone(), js::Parameter { name: index_name }],
                    body,
                    is_async: false,
                    origin: None,
                })],
            );
        };
        let count = layouts[0].0.len();
        let mut items = Vec::with_capacity(count);
        for at in 0..count {
            let mut arguments = Vec::with_capacity(sources.len());
            let mut inner = self.current_substitution.clone();
            for ((positions, bindings), source) in layouts.iter().zip(&sources) {
                let (offset, width, is_tuple) = positions[at];
                arguments.push(match is_tuple {
                    false => js::Node::PropertyIndex(
                        Box::new(source.clone()),
                        Box::new(js::Node::Number(offset.to_string(), None)),
                    ),
                    true => js::Node::Call(
                        Box::new(js::Node::Property(
                            Box::new(source.clone()),
                            "slice".to_string(),
                        )),
                        vec![
                            js::Node::Number(offset.to_string(), None),
                            js::Node::Number((offset + width).to_string(), None),
                        ],
                    ),
                });
                inner.extend(bindings[at].iter().copied());
            }
            let outer = std::mem::replace(&mut self.current_substitution, inner);
            let result_is_tuple = result_template.is_some_and(|template| {
                matches!(
                    self.program
                        .type_id_to_type_map
                        .get(&self.resolve_type_id(template)),
                    Some(Type::Tuple(_, _))
                )
            });
            let mut body = Vec::new();
            if let Some(value) = self.walk_entity(body_id, &mut body) {
                body.push(js::Node::Return(Box::new(value)));
            }
            self.current_substitution = outer;
            let call = js::Node::Call(
                Box::new(js::Node::Closure(js::Closure {
                    parameters: parameters.clone(),
                    body,
                    is_async: false,
                    origin: None,
                })),
                arguments,
            );
            items.push(match result_is_tuple {
                true => js::Node::Spread(Box::new(call)),
                false => call,
            });
        }
        js::Node::Array(items)
    }

    /// Binds a comprehension's element binder to one element's type on top of
    /// the substitution in force, answering the substitution to restore.
    fn enter_comprehension_element(
        &mut self,
        binder: TypeId,
        element: TypeId,
    ) -> HashMap<TypeId, TypeId> {
        let mut inner = self.current_substitution.clone();
        inner.insert(binder, element);
        std::mem::replace(&mut self.current_substitution, inner)
    }

    /// B538: whether a tuple assignment target is a JS destructuring pattern
    /// as it stands — every element a one-slot place JS can assign through
    /// (a binding, a field, a one-slot tuple position). An element (`__at`
    /// is a call), a nested tuple (a spread) and a multi-slot element (a
    /// reslice) are not.
    fn tuple_target_destructures(&self, target_id: Id) -> bool {
        let Some(Expr::Tuple(elements)) = self.program.entity_map.get(&target_id) else {
            return true;
        };
        elements.iter().all(|element| {
            !matches!(
                self.program.entity_map.get(element),
                Some(Expr::Tuple(_) | Expr::Index(..))
            ) && self
                .expr_type_id(*element)
                .is_none_or(|type_id| self.flat_width(type_id) == 1)
        })
    }

    /// B538: one write per leaf of a tuple target, reading each leaf's value
    /// out of `value` (the flat temporary) at its flat offset — a slot for a
    /// one-slot leaf, a `slice` for a tuple-typed one — and a nested tuple
    /// target recursing at its own offset. Answers the slots it consumed —
    /// a nested target's own width, which no recorded type states.
    fn assign_tuple_target_leaves(
        &mut self,
        target_id: Id,
        value: &js::Node<'src>,
        base: usize,
        block: &mut Vec<js::Node<'src>>,
    ) -> usize {
        let Some(Expr::Tuple(elements)) = self.program.entity_map.get(&target_id).cloned() else {
            return 1;
        };
        let mut offset = base;
        for element in elements {
            if let Some(Expr::Tuple(_)) = self.program.entity_map.get(&element) {
                offset += self.assign_tuple_target_leaves(element, value, offset, block);
                continue;
            }
            let width = self
                .expr_type_id(element)
                .map_or(1, |type_id| self.flat_width(type_id));
            let slot = if width == 1 {
                js::Node::PropertyIndex(
                    Box::new(value.clone()),
                    Box::new(js::Node::Number(offset.to_string(), None)),
                )
            } else {
                js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(value.clone()),
                        "slice".to_string(),
                    )),
                    vec![
                        js::Node::Number(offset.to_string(), None),
                        js::Node::Number((offset + width).to_string(), None),
                    ],
                )
            };
            match self.program.entity_map.get(&element).cloned() {
                Some(Expr::Index(subject_id, index_id))
                    if self.program.key_subscripts.contains(&element) =>
                {
                    let write = self.key_subscript_write(subject_id, index_id, slot, block);
                    block.push(write);
                }
                Some(Expr::Index(subject_id, index_id)) => {
                    let subject = self
                        .walk_entity(subject_id, block)
                        .unwrap_or(js::Node::Void);
                    let index = self.walk_entity(index_id, block).unwrap_or(js::Node::Void);
                    let location = self.subscript_location(element, block);
                    self.used_helpers.insert("__at_put");
                    block.push(js::Node::Call(
                        Box::new(js::Node::Local("__at_put".to_string())),
                        vec![subject, index, slot, location],
                    ));
                }
                Some(Expr::TupleIndex(subject_id, baked_offset, baked_width))
                    if self
                        .tuple_index_slot(element, (baked_offset, baked_width))
                        .1
                        > 1 =>
                {
                    let (into, into_width) =
                        self.tuple_index_slot(element, (baked_offset, baked_width));
                    let subject = self
                        .walk_entity(subject_id, block)
                        .unwrap_or(js::Node::Void);
                    for position in 0..into_width {
                        block.push(js::Node::Assignment(
                            Box::new(js::Node::PropertyIndex(
                                Box::new(subject.clone()),
                                Box::new(js::Node::Number((into + position).to_string(), None)),
                            )),
                            Box::new(js::Node::PropertyIndex(
                                Box::new(value.clone()),
                                Box::new(js::Node::Number((offset + position).to_string(), None)),
                            )),
                        ));
                    }
                }
                _ => {
                    let place = self.walk_entity(element, block).unwrap_or(js::Node::Void);
                    block.push(js::Node::Assignment(Box::new(place), Box::new(slot)));
                }
            }
            offset += width;
        }
        offset - base
    }

    /// The number of flat slots a value of `type_id` occupies once tuples are
    /// flattened, under the substitution in force: a tuple is the sum of its
    /// elements', anything else (including a generic this instance does not
    /// bind) is one. The emission-side twin of the analyzer's
    /// `tuple_flat_width`, which answers the same question for the walk that
    /// sees a generic body's parameters abstract.
    fn flat_width(&self, type_id: TypeId) -> usize {
        let Some(_guard) = crate::util::RecursionGuard::enter() else {
            return 1;
        };
        match self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(type_id))
        {
            Some(Type::Tuple(elements, _)) => {
                elements.clone().iter().map(|id| self.flat_width(*id)).sum()
            }
            _ => 1,
        }
    }

    /// The flat offset and width of one positional tuple access
    /// (`Expr::TupleIndex`), recomputed from the layout-free path the analyzer
    /// recorded — the root subject's tuple type and the chain of element
    /// indices — under the substitution this instance was emitted with (B310).
    ///
    /// The `Expr`'s own offset and width are the analyzer's answer, and the
    /// analyzer walks a generic body ONCE with its parameters abstract: a
    /// `(K, V)` whose `V` instantiates to `(str, str)` is two slots there and
    /// three here, so `entry.1` has to reslice rather than read a slot. They
    /// stay as the fallback for an access with no recorded path.
    fn tuple_index_slot(&self, expr_id: Id, baked: (usize, usize)) -> (usize, usize) {
        let Some((root_type_id, path)) = self.program.tuple_index_paths.get(&expr_id) else {
            return baked;
        };
        let mut type_id = self.resolve_type_id(*root_type_id);
        let mut offset = 0;
        for index in path {
            let Some(Type::Tuple(elements, _)) = self.program.type_id_to_type_map.get(&type_id)
            else {
                return baked;
            };
            let elements = elements.clone();
            let Some(element_type_id) = elements.get(*index) else {
                return baked;
            };
            offset += elements[..*index]
                .iter()
                .map(|id| self.flat_width(*id))
                .sum::<usize>();
            type_id = self.resolve_type_id(*element_type_id);
        }
        (offset, self.flat_width(type_id))
    }

    /// Lowers an `[extern]`-bound call to its host (JS) form. The first argument
    /// is the receiver for method/property bindings; a `Function` binding with a
    /// module records the import to emit.
    /// B436: a trait OBJECT handed to the host at an `any` parameter crosses
    /// as the value it erased, not as the `[value, table]` pair — the pair is
    /// this backend's representation, and `print(object)` printed it
    /// (`[ [ 5 ], {} ]`). Native renders the object's value the same way
    /// (`vilan-rt`'s `Js for Dyn`), so both print `[ 5 ]`. B503: and so does an
    /// object inside a `List` handed there (`[ [ 2 ], [ 3 ] ]`).
    fn host_arguments(
        &self,
        target_id: Id,
        argument_ids: &[Id],
        mut args: Vec<js::Node<'src>>,
    ) -> Vec<js::Node<'src>> {
        let Some(external) = self.program.external_functions.get(&target_id) else {
            return args;
        };
        for (index, (parameter_id, argument_id)) in
            external.parameters.iter().zip(argument_ids).enumerate()
        {
            let takes_any = self
                .program
                .parameters
                .get(parameter_id)
                .is_some_and(|parameter| {
                    matches!(
                        self.program.type_id_to_type_map.get(&parameter.type_id),
                        Some(Type::Any)
                    )
                });
            if let Some(type_id) = self.expr_type_id(*argument_id)
                && takes_any
                && self.holds_a_hosted_object(type_id)
                && let Some(argument) = args.get_mut(index)
            {
                let value = std::mem::replace(argument, js::Node::Void);
                *argument = self.hosted_value(type_id, value, 0);
            }
        }
        args
    }

    /// B503: whether a value of `type_id` reaches the host holding a trait
    /// object where it must arrive as the value it erased — the object itself
    /// (B436), or one inside a `List` (or fixed array), at any depth of lists.
    /// Other containers hand their objects over as stored; the native `Js`
    /// impls render the same split (`Js::js_hosted`).
    fn holds_a_hosted_object(&self, type_id: TypeId) -> bool {
        let Some(_guard) = crate::util::RecursionGuard::enter() else {
            return false;
        };
        match self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(type_id))
        {
            Some(Type::Dyn(..)) => true,
            Some(Type::Array(element, _)) => self.holds_a_hosted_object(*element),
            Some(Type::Struct(struct_id, arguments))
                if arguments.len() == 1
                    && self
                        .program
                        .structs
                        .get(struct_id)
                        .is_some_and(|declaration| declaration.name == "List") =>
            {
                self.holds_a_hosted_object(arguments[0])
            }
            _ => false,
        }
    }

    /// `value` as the host receives it: an object's `[ value, table ]` pair
    /// replaced by its value, and a list of them mapped element-wise into a
    /// NEW array (the program's own list is not touched). Only reached where
    /// [`Self::holds_a_hosted_object`] said so.
    fn hosted_value(&self, type_id: TypeId, value: js::Node<'src>, depth: usize) -> js::Node<'src> {
        let element = match self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(type_id))
        {
            Some(Type::Dyn(..)) => {
                return js::Node::PropertyIndex(
                    Box::new(value),
                    Box::new(js::Node::Number("0".to_string(), None)),
                );
            }
            Some(Type::Array(element, _)) => *element,
            Some(Type::Struct(_, arguments)) => arguments[0],
            _ => return value,
        };
        let name = format!("__hosted{depth}");
        let converted = self.hosted_value(element, js::Node::Local(name.clone()), depth + 1);
        js::Node::Call(
            Box::new(js::Node::Property(Box::new(value), "map".to_string())),
            vec![js::Node::Closure(js::Closure {
                parameters: vec![js::Parameter { name }],
                body: vec![js::Node::Return(Box::new(converted))],
                is_async: false,
                origin: None,
            })],
        )
    }

    fn emit_extern(
        &mut self,
        target_id: Id,
        binding: ExternBinding<'src>,
        args: Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        match binding {
            ExternBinding::Function { module, symbol } => {
                if let Some(module) = module {
                    self.used_imports
                        .entry(module.to_string())
                        .or_default()
                        .insert(symbol.to_string());
                }
                // A `__`-named free extern is a runtime helper whose source
                // lives in the helper table (glue for shapes the extern binding
                // forms can't express — option-object arguments, `??`
                // flattening, global property reads).
                if symbol.starts_with("__gfx_") || symbol.starts_with("__ui_") {
                    self.gpu_reached.get_or_insert(symbol);
                    return js::Node::Call(
                        Box::new(js::Node::Property(
                            Box::new(js::Node::Local(DEV_HOST_BINDING.to_string())),
                            symbol.to_string(),
                        )),
                        args,
                    );
                }
                if let Some(native_only) = native_only_extern(symbol) {
                    self.native_only_reached
                        .get_or_insert((symbol, native_only));
                }
                if let Some(helper) = extern_helper(symbol) {
                    self.used_helpers.insert(helper);
                    // `__nursery_new_detached` builds on the base `__Nursery`
                    // class + `__nursery_new` factory (it makes a detached
                    // nursery and overrides its failure path), and its owned
                    // tasks make `__task` reach `__nursery_is_cancel` — which
                    // lives in the `__nursery_run` helper (a free/awaited task
                    // short-circuits that call, so a plain spawn never needs
                    // it, but an OWNED task does). There is no transitive helper
                    // resolver, so co-emit both — the `__repeat` -> `__clone`
                    // precedent.
                    if helper == "__nursery_new_detached" {
                        self.used_helpers.insert("__nursery_new");
                        self.used_helpers.insert("__nursery_run");
                    }
                }
                js::Node::Call(Box::new(js::Node::Local(symbol.to_string())), args)
            }
            ExternBinding::Method { symbol } => {
                // The JS method name defaults to the external's source name.
                let method = symbol
                    .or_else(|| {
                        self.program
                            .external_functions
                            .get(&target_id)
                            .map(|e| e.name)
                    })
                    .unwrap_or("")
                    .to_string();
                let mut args = args.into_iter();
                let receiver = args.next().unwrap_or(js::Node::Void);
                js::Node::Call(
                    Box::new(js::Node::Property(Box::new(receiver), method)),
                    args.collect(),
                )
            }
            ExternBinding::Get { symbol } => {
                let receiver = args.into_iter().next().unwrap_or(js::Node::Void);
                js::Node::Property(Box::new(receiver), symbol.to_string())
            }
            ExternBinding::Set { symbol } => {
                let mut args = args.into_iter();
                let receiver = args.next().unwrap_or(js::Node::Void);
                let value = args.next().unwrap_or(js::Node::Void);
                js::Node::Assignment(
                    Box::new(js::Node::Property(Box::new(receiver), symbol.to_string())),
                    Box::new(value),
                )
            }
            // `new Symbol(args)` — the callee renders verbatim, and an extern is
            // only ever emitted as a direct call, so the textual form is exact.
            // A module-qualified class imports first (the `Function` rule).
            ExternBinding::New { module, symbol } => {
                if let Some(module) = module {
                    self.used_imports
                        .entry(module.to_string())
                        .or_default()
                        .insert(symbol.to_string());
                }
                js::Node::Call(Box::new(js::Node::Local(format!("new {symbol}"))), args)
            }
            // B654: a triple-quoted host expression, its text laid out by the
            // multiline rule (the parser refused a malformed one) and called
            // PARENTHESIZED — a multi-line arrow or `function` written bare
            // would take the argument list into its own body.
            ExternBinding::Code { text } => {
                let code =
                    crate::util::trim_multiline_string(text).unwrap_or_else(|_| text.to_string());
                js::Node::Call(Box::new(js::Node::Local(format!("({code})"))), args)
            }
        }
    }

    /// Lowers an `external` std intrinsic call. Method intrinsics take the
    /// receiver as the first argument; helper-backed ones record the helper so
    /// it's emitted in the prelude.
    fn emit_intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        args: Vec<js::Node<'src>>,
        call_expr_id: Option<Id>,
    ) -> js::Node<'src> {
        // `Shared::write()` over a SCALAR pointee is a view like any other, so
        // it lowers to the `(base, key)` pair the view machinery reads. `cell.v`
        // alone is the VALUE: passing it where a `&mut i32` is expected handed
        // the callee a number, and `slot[0][slot[1]]` on it is `undefined` — a
        // runtime crash, not a diagnostic. The assign-through and deref sites
        // take the `v` slot back off the pair. Whether the pointee is scalar is
        // decidable only here, per monomorphization.
        if call_expr_id.is_some_and(|id| self.emits_scalar_shared_write(intrinsic, id)) {
            let cell = args.into_iter().next().unwrap_or(js::Node::Void);
            return js::Node::Array(vec![
                cell,
                js::Node::String(std::borrow::Cow::Borrowed("v")),
            ]);
        }
        // A method that maps directly onto a native JS method (`str`, `Set`, `Map`):
        // the receiver is `self` (the first argument), the rest pass through as args.
        fn native_method<'a, I: Iterator<Item = js::Node<'a>>>(
            args: &mut I,
            native: &str,
        ) -> js::Node<'a> {
            let receiver = args.next().unwrap_or(js::Node::Void);
            js::Node::Call(
                Box::new(js::Node::Property(Box::new(receiver), native.to_string())),
                args.collect(),
            )
        }
        let mut args = args.into_iter();
        match intrinsic {
            Intrinsic::StrTrim => native_method(&mut args, "trim"),
            Intrinsic::StrToLowercase => native_method(&mut args, "toLowerCase"),
            Intrinsic::StrToUppercase => native_method(&mut args, "toUpperCase"),
            Intrinsic::StrContains => native_method(&mut args, "includes"),
            Intrinsic::StrStartsWith => native_method(&mut args, "startsWith"),
            Intrinsic::StrEndsWith => native_method(&mut args, "endsWith"),
            Intrinsic::StrReplace => {
                let arguments: Vec<js::Node> = args.collect();
                if matches!(arguments.get(1), Some(js::Node::String(pattern)) if !pattern.is_empty())
                {
                    native_method(&mut arguments.into_iter(), "replaceAll")
                } else {
                    self.used_helpers.insert("__str_replace");
                    js::Node::Call(
                        Box::new(js::Node::Local("__str_replace".to_string())),
                        arguments,
                    )
                }
            }
            Intrinsic::StrRepeat => native_method(&mut args, "repeat"),
            Intrinsic::StrSplit => {
                let arguments: Vec<js::Node> = args.collect();
                if matches!(arguments.get(1), Some(js::Node::String(pattern)) if !pattern.is_empty())
                {
                    native_method(&mut arguments.into_iter(), "split")
                } else {
                    self.used_helpers.insert("__str_split");
                    js::Node::Call(
                        Box::new(js::Node::Local("__str_split".to_string())),
                        arguments,
                    )
                }
            }
            // NOT `native_method`: JS `substring` clamps negatives to 0 and
            // SWAPS an inverted pair, so `s.substring(offset, -1)` silently
            // returns the prefix — the complement of what was asked for. The
            // checked helper refuses instead, the way `list[i]` goes through
            // `__at` rather than a bare subscript.
            Intrinsic::StrSubstring => {
                self.used_helpers.insert("__substring");
                js::Node::Call(
                    Box::new(js::Node::Local("__substring".to_string())),
                    args.collect(),
                )
            }
            // `List::new()` builds an empty JS array literal. Receiverless,
            // like `Set::new` and `Map::new` beside it.
            Intrinsic::ListNew => js::Node::Array(Vec::new()),
            // `list.push(x)` is the native array method — the receiver is the
            // method call's first (`self`) argument, which is what
            // `native_method` does, so this rides it rather than repeating the
            // shape (N109: the id-keyed arm it replaces was written out twice,
            // once for a named call and once for a dispatch, and keeping those
            // two byte-identical was a standing obligation).
            Intrinsic::ListPush => native_method(&mut args, "push"),
            Intrinsic::StrLen | Intrinsic::ListLen => js::Node::Property(
                Box::new(args.next().unwrap_or(js::Node::Void)),
                "length".to_string(),
            ),
            Intrinsic::ListGet => {
                self.used_helpers.insert("__list_get");
                self.used_helpers.insert("__clone");
                js::Node::Call(
                    Box::new(js::Node::Local("__list_get".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::ListPop => {
                self.used_helpers.insert("__list_pop");
                js::Node::Call(
                    Box::new(js::Node::Local("__list_pop".to_string())),
                    args.collect(),
                )
            }
            // NOT `native_method`: `splice` clamps and reads from the end, so
            // the bounds panic `remove`/`insert` document has to be a helper's
            // (the same reason `substring` is not the native method).
            Intrinsic::ListRemove => {
                self.used_helpers.insert("__remove_at");
                js::Node::Call(
                    Box::new(js::Node::Local("__remove_at".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::ListInsert => {
                self.used_helpers.insert("__insert_at");
                js::Node::Call(
                    Box::new(js::Node::Local("__insert_at".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::ListSortBy => {
                self.used_helpers.insert("__list_sort_by");
                js::Node::Call(
                    Box::new(js::Node::Local("__list_sort_by".to_string())),
                    args.collect(),
                )
            }
            // A172: the length is the call's own `N` under this instance, a
            // number by the time anything emits (a `const N` binder no
            // substitution reached is an analyzer bug, not a program).
            Intrinsic::ListToArray => {
                self.used_helpers.insert("__list_to_array");
                self.used_helpers.insert("__clone");
                let length = call_expr_id
                    .and_then(|id| self.list_to_array_length(id))
                    .expect("internal: `to_array`'s `N` is a length under every instance");
                let receiver = args.next().unwrap_or(js::Node::Void);
                js::Node::Call(
                    Box::new(js::Node::Local("__list_to_array".to_string())),
                    vec![receiver, js::Node::Number(length.to_string(), None)],
                )
            }
            // `opt.take()` / `opt.replace(v)` (destruction.md §6): the receiver is
            // the `&mut self` slot (a JS array, mutated in place so the caller's
            // binding sees the change). Each snapshots the old contents, rewrites
            // the slot to `None` / `Some(value)`, and returns the snapshot.
            Intrinsic::OptionTake => {
                self.used_helpers.insert("__option_take");
                js::Node::Call(
                    Box::new(js::Node::Local("__option_take".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            // M191: the `Some` payload as a view — the payload object itself when
            // it is an aggregate (a view of an aggregate IS the object), the
            // `(slot, 1)` pair when it is a scalar, decided per instance as a
            // scalar `Shared::write()` is.
            Intrinsic::OptionSomeView => {
                let slot = args.next().unwrap_or(js::Node::Void);
                if call_expr_id.is_some_and(|id| self.option_payload_is_scalar(id)) {
                    js::Node::Array(vec![slot, js::Node::Number("1".to_string(), None)])
                } else {
                    js::Node::PropertyIndex(
                        Box::new(slot),
                        Box::new(js::Node::Number("1".to_string(), None)),
                    )
                }
            }
            Intrinsic::OptionReplace => {
                self.used_helpers.insert("__option_replace");
                js::Node::Call(
                    Box::new(js::Node::Local("__option_replace".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::ParseI32 => {
                self.used_helpers.insert("__parse_i32");
                js::Node::Call(
                    Box::new(js::Node::Local("__parse_i32".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            Intrinsic::TryParseJson => {
                self.used_helpers.insert("__try_parse_json");
                js::Node::Call(
                    Box::new(js::Node::Local("__try_parse_json".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            Intrinsic::ParseF64 => {
                self.used_helpers.insert("__parse_f64");
                js::Node::Call(
                    Box::new(js::Node::Local("__parse_f64".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            Intrinsic::RandomInt => {
                self.used_helpers.insert("__random_int");
                js::Node::Call(
                    Box::new(js::Node::Local("__random_int".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::RandomFloat => {
                self.used_helpers.insert("__random_float");
                js::Node::Call(
                    Box::new(js::Node::Local("__random_float".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::Args => {
                self.used_helpers.insert("__args");
                js::Node::Call(Box::new(js::Node::Local("__args".to_string())), Vec::new())
            }
            Intrinsic::Env => {
                self.used_helpers.insert("__env");
                js::Node::Call(
                    Box::new(js::Node::Local("__env".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            // `Shared::new(value)` -> a `{ v: value }` cell (a JS object, so
            // `__clone` shares it by reference rather than deep-copying).
            Intrinsic::SharedNew => {
                self.used_helpers.insert("__shared_new");
                js::Node::Call(
                    Box::new(js::Node::Local("__shared_new".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            // `shared.clone()` -> the same cell (the receiver, unchanged).
            Intrinsic::SharedClone => args.next().unwrap_or(js::Node::Void),
            // `shared.downgrade()` -> the same cell, for `clone`'s reason and
            // one more: nothing counts on this backend, so a weak handle has
            // nothing to be weaker THAN and the cell object is the whole of it
            // (C14 S2). What lands is the SHAPE — the type, the `Option` on the
            // way back, the graph edge that says "follow me, do not keep me
            // alive" — ahead of the count that makes `None` reachable (C14 S4).
            Intrinsic::SharedDowngrade => args.next().unwrap_or(js::Node::Void),
            // `weak.upgrade()` -> `[ 0, cell ]`, the `Some` arm of the Option
            // array form. Always `Some` here; under counting, `Some` while a
            // strong handle lives and `None` the instant the last one dies.
            Intrinsic::WeakUpgrade => js::Node::Array(vec![
                js::Node::Number("0".to_string(), None),
                args.next().unwrap_or(js::Node::Void),
            ]),
            // `weak.get()` -> `[ 0, cell.v ]`: `Some` of the same slot
            // `SharedValue` names. The payload is a VIEW (`Option<&T> borrows
            // self`), so — unlike a `read()` in a storing position — the clone
            // pass never wraps it, which is what makes this its own intrinsic.
            // `Arena::get` lowers to the same shape (`[ 0, slot ]`), which is
            // the point of the two verbs matching.
            Intrinsic::WeakGet => js::Node::Array(vec![
                js::Node::Number("0".to_string(), None),
                js::Node::Property(
                    Box::new(args.next().unwrap_or(js::Node::Void)),
                    "v".to_string(),
                ),
            ]),
            // `shared.identity()` -> the cell's stamped identity, taken on the
            // first ask (M66). The stamp goes on the cell OBJECT, beside its
            // `v` slot, so every handle to the cell reads the one number and a
            // cell nothing ever asks about carries no property at all.
            Intrinsic::SharedIdentity => {
                self.used_helpers.insert("__shared_identity");
                js::Node::Call(
                    Box::new(js::Node::Local("__shared_identity".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                )
            }
            // `shared.read()` / `shared.write()` -> the cell's slot, `self.v`.
            // Both name the storage; what separates them is what the ANALYZER
            // does with it. A `read` in a storing position is wrapped in
            // `__clone` by the clone pass (B256 — §6.1's value return copies),
            // and one B267's cell-aware elision admits is not; a `write` is a
            // view and is never wrapped, and the write-*through* (rebind vs
            // merge) is handled where the assignment is lowered.
            Intrinsic::SharedValue | Intrinsic::SharedWrite => js::Node::Property(
                Box::new(args.next().unwrap_or(js::Node::Void)),
                "v".to_string(),
            ),
            // `Set::new()` -> `new Set()` (no constructor args).
            Intrinsic::SetNew => {
                js::Node::Call(Box::new(js::Node::Local("new Set".to_string())), Vec::new())
            }
            Intrinsic::SetInsert => native_method(&mut args, "add"),
            Intrinsic::SetContains => native_method(&mut args, "has"),
            Intrinsic::SetRemove => native_method(&mut args, "delete"),
            Intrinsic::SetLen => js::Node::Property(
                Box::new(args.next().unwrap_or(js::Node::Void)),
                "size".to_string(),
            ),
            // `Map::new()` -> `new Map()` (no constructor args).
            Intrinsic::MapNew => {
                js::Node::Call(Box::new(js::Node::Local("new Map".to_string())), Vec::new())
            }
            Intrinsic::MapInsert => native_method(&mut args, "set"),
            Intrinsic::MapGet => {
                self.used_helpers.insert("__map_get");
                self.used_helpers.insert("__clone");
                js::Node::Call(
                    Box::new(js::Node::Local("__map_get".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::MapContainsKey => native_method(&mut args, "has"),
            Intrinsic::MapRemove => native_method(&mut args, "delete"),
            Intrinsic::MapLen => js::Node::Property(
                Box::new(args.next().unwrap_or(js::Node::Void)),
                "size".to_string(),
            ),
            Intrinsic::MapKeys => {
                self.used_helpers.insert("__map_keys");
                self.used_helpers.insert("__clone");
                js::Node::Call(
                    Box::new(js::Node::Local("__map_keys".to_string())),
                    args.collect(),
                )
            }
            Intrinsic::MapValues => {
                self.used_helpers.insert("__map_values");
                self.used_helpers.insert("__clone");
                js::Node::Call(
                    Box::new(js::Node::Local("__map_values".to_string())),
                    args.collect(),
                )
            }
            // `NativeMap::new()` -> the `[ map, pending ]` pair (M191).
            Intrinsic::KeyedNew => js::Node::Array(vec![
                js::Node::Call(Box::new(js::Node::Local("new Map".to_string())), Vec::new()),
                js::Node::Void,
            ]),
            Intrinsic::KeyedInsert
            | Intrinsic::KeyedGet
            | Intrinsic::KeyedKey
            | Intrinsic::KeyedLend
            | Intrinsic::KeyedSlot
            | Intrinsic::KeyedContainsKey
            | Intrinsic::KeyedRemove
            | Intrinsic::KeyedLen
            | Intrinsic::KeyedHashes
            | Intrinsic::KeyedKeys
            | Intrinsic::KeyedValues => {
                let helper = match intrinsic {
                    Intrinsic::KeyedInsert => "__nmap_insert",
                    Intrinsic::KeyedGet => "__nmap_get",
                    Intrinsic::KeyedKey => "__nmap_key",
                    Intrinsic::KeyedLend => "__nmap_lend",
                    Intrinsic::KeyedSlot => "__nmap_slot",
                    Intrinsic::KeyedContainsKey => "__nmap_has",
                    Intrinsic::KeyedRemove => "__nmap_remove",
                    Intrinsic::KeyedLen => "__nmap_len",
                    Intrinsic::KeyedHashes => "__nmap_hashes",
                    Intrinsic::KeyedKeys => "__nmap_keys",
                    _ => "__nmap_values",
                };
                self.used_helpers.insert(helper);
                if matches!(
                    intrinsic,
                    Intrinsic::KeyedInsert | Intrinsic::KeyedSlot | Intrinsic::KeyedRemove
                ) {
                    self.used_helpers.insert("__nmap_settle");
                }
                if matches!(
                    intrinsic,
                    Intrinsic::KeyedGet
                        | Intrinsic::KeyedKey
                        | Intrinsic::KeyedKeys
                        | Intrinsic::KeyedValues
                ) {
                    self.used_helpers.insert("__clone");
                }
                js::Node::Call(
                    Box::new(js::Node::Local(helper.to_string())),
                    args.collect(),
                )
            }
            Intrinsic::JsonField => {
                let receiver = args.next().unwrap_or(js::Node::Void);
                let key = args.next().unwrap_or(js::Node::Void);
                js::Node::PropertyIndex(Box::new(receiver), Box::new(key))
            }
            Intrinsic::JsonTag => {
                self.used_helpers.insert("__json_tag");
                js::Node::Call(
                    Box::new(js::Node::Local("__json_tag".to_string())),
                    args.collect(),
                )
            }
            // A parsed JSON array already is a JS array, so `elements` is the
            // receiver itself (typed as `List<JsonValue>`).
            Intrinsic::JsonElements => args.next().unwrap_or(js::Node::Void),
            // `self === null` — the `Option::None` discriminator.
            Intrinsic::JsonIsNull => js::Node::Binary(
                BinaryOp::Eq,
                Box::new(args.next().unwrap_or(js::Node::Void)),
                Box::new(js::Node::Null),
            ),
            // The normalized JSON kind string, for the decode type checks.
            Intrinsic::JsonKind => {
                self.used_helpers.insert("__json_kind");
                js::Node::Call(
                    Box::new(js::Node::Local("__json_kind".to_string())),
                    args.collect(),
                )
            }
            // The canonical key of a value (Hashable / value-keyed Map/Set).
            Intrinsic::CanonicalHash => {
                self.used_helpers.insert("__hash");
                js::Node::Call(
                    Box::new(js::Node::Local("__hash".to_string())),
                    args.collect(),
                )
            }
            // `a === b` — the body of `impl Hash with PartialEq`. A `Hash` is
            // always a JS primitive, so native equality IS its equality
            // (hashable-keys.md §3.2); no helper, the comparison is the node.
            Intrinsic::HashEq => js::Node::Binary(
                BinaryOp::Eq,
                Box::new(args.next().unwrap_or(js::Node::Void)),
                Box::new(args.next().unwrap_or(js::Node::Void)),
            ),
            Intrinsic::TupleMap => {
                let receiver = args.next().unwrap_or(js::Node::Void);
                let transform = args.next().unwrap_or(js::Node::Void);
                self.emit_tuple_map(receiver, transform, call_expr_id)
            }
            // B711 S3a: `MaybeKey`'s continuations, over the run-time walk.
            Intrinsic::MaybeKeyGet
            | Intrinsic::MaybeKeyView
            | Intrinsic::MaybeKeyChange
            | Intrinsic::MaybeKeyPut => {
                self.emit_maybe_key_intrinsic(intrinsic, args.collect(), call_expr_id)
            }
            Intrinsic::OptionSomeKey => match self.program.option_enum_id {
                Some(option) => {
                    js::Node::Local(self.emit_key_literal(&[KeyLiteralStep::Variant(option, 0, 0)]))
                }
                None => js::Node::Void,
            },
            // B711 S3b: the one step `[at]`, rooted at the collection.
            Intrinsic::PositionKey => {
                let at = args.next().unwrap_or(js::Node::Void);
                let part = self.key_part(KeyLiteralStep::Position(Id(0)), Some(at));
                js::Node::Array(vec![js::Node::Array(vec![js::Node::Array(vec![part])])])
            }
            Intrinsic::EntryKey => {
                let hash = args.next().unwrap_or(js::Node::Void);
                let part = self.key_part(KeyLiteralStep::Entry(Id(0)), Some(hash));
                js::Node::Array(vec![js::Node::Array(vec![js::Node::Array(vec![part])])])
            }
            // B711 S4: a root type's shape, a hoisted constant per type; the
            // node of a type in it, a number; a checked path's key, the path.
            Intrinsic::KeyShape => match self.key_shape_root(call_expr_id, 1) {
                Some(handles) => js::Node::Local(self.emit_key_shape(&handles[0])),
                None => js::Node::Void,
            },
            Intrinsic::KeyShapeNode => match self.key_shape_root(call_expr_id, 2) {
                Some(handles) => {
                    let mut types = JsShapeTypes { transformer: self };
                    let shape =
                        crate::key_shape::build(self.program, &mut types, handles[0].clone());
                    let node = shape
                        .node_of(&mut types, &handles[1])
                        .unwrap_or(shape.nodes.len());
                    js::Node::Number(node.to_string(), None)
                }
                None => js::Node::Void,
            },
            Intrinsic::ForgeKey | Intrinsic::ForgeMaybeKey => {
                js::Node::Array(vec![args.next().unwrap_or(js::Node::Void)])
            }
            // B711 S3b: a `Hash` is a JS primitive; its JSON text.
            Intrinsic::HashSpelling => js::Node::Call(
                Box::new(js::Node::Local("JSON.stringify".to_string())),
                vec![args.next().unwrap_or(js::Node::Void)],
            ),
            // B711 S1c: a key's position, `[at]`'s one slot.
            Intrinsic::TupleKeyIndex => js::Node::PropertyIndex(
                Box::new(args.next().unwrap_or(js::Node::Void)),
                Box::new(js::Node::Number("0".to_string(), None)),
            ),
            Intrinsic::TupleLen
            | Intrinsic::TupleKeys
            | Intrinsic::TupleEntries
            | Intrinsic::TupleGet => {
                let receiver = args.next().unwrap_or(js::Node::Void);
                let key = args.next();
                self.emit_tuple_intrinsic(intrinsic, receiver, key, call_expr_id)
            }
            // `Array.from(document.querySelectorAll(selector))` — the NodeList as a
            // real array, so `List` operations (`map`/`push`/…) behave.
            Intrinsic::QuerySelectorAll => {
                let query = js::Node::Call(
                    Box::new(js::Node::Local("document.querySelectorAll".to_string())),
                    vec![args.next().unwrap_or(js::Node::Void)],
                );
                js::Node::Call(
                    Box::new(js::Node::Local("Array.from".to_string())),
                    vec![query],
                )
            }
        }
    }

    /// A122 — `std::tuple`'s four intrinsics, lowered against the receiver's
    /// CONCRETE layout in this instance (`tuple_positions`): the arity for
    /// `len`, a `TupleKey` (`[at]`, the struct's one field) per position for
    /// `keys`, a spliced `(key, value)` per position for `entries`, and for
    /// `get` a read at the position's own flat offset — a slot, or a `.slice`
    /// for an element that is itself a tuple.
    ///
    /// A receiver whose layout this instance does not know (its family still
    /// abstract — no instantiation reaches such a call today) reads every
    /// position as one slot, which is exactly right whenever no element is a
    /// tuple.
    fn emit_tuple_intrinsic(
        &mut self,
        intrinsic: Intrinsic,
        receiver: js::Node<'src>,
        key: Option<js::Node<'src>>,
        call_expr_id: Option<Id>,
    ) -> js::Node<'src> {
        let positions = call_expr_id
            .and_then(|call_expr_id| self.call_receiver_type_id(call_expr_id))
            .and_then(|type_id| self.tuple_positions(type_id));
        let number = |value: usize| js::Node::Number(value.to_string(), None);
        let key_at =
            |key: js::Node<'src>| js::Node::PropertyIndex(Box::new(key), Box::new(number(0)));
        // Evaluates the receiver once, wherever the answer reads it more than
        // once or not at all: an arrow over it, called with it.
        let over_receiver = |receiver: js::Node<'src>, body: js::Node<'src>| match receiver {
            js::Node::Local(_) => body,
            receiver => js::Node::Call(
                Box::new(js::Node::Closure(js::Closure {
                    parameters: vec![js::Parameter {
                        name: "$tuple".to_string(),
                    }],
                    body: vec![js::Node::Return(Box::new(body))],
                    is_async: false,
                    origin: None,
                })),
                vec![receiver],
            ),
        };
        let subject = |receiver: &js::Node<'src>| match receiver {
            js::Node::Local(name) => js::Node::Local(name.clone()),
            _ => js::Node::Local("$tuple".to_string()),
        };
        // One position's element, read out of the flat receiver.
        let element =
            |tuple: js::Node<'src>, (offset, width, is_tuple): (usize, usize, bool)| match is_tuple
            {
                false => js::Node::PropertyIndex(Box::new(tuple), Box::new(number(offset))),
                true => js::Node::Call(
                    Box::new(js::Node::Property(Box::new(tuple), "slice".to_string())),
                    vec![number(offset), number(offset + width)],
                ),
            };
        match intrinsic {
            Intrinsic::TupleLen => match positions {
                Some(positions) => match receiver {
                    js::Node::Local(_) => number(positions.len()),
                    receiver => js::Node::Sequence(vec![receiver, number(positions.len())]),
                },
                None => js::Node::Property(Box::new(receiver), "length".to_string()),
            },
            Intrinsic::TupleKeys => match positions {
                Some(positions) => {
                    let keys = js::Node::Array(
                        (0..positions.len())
                            .map(|at| js::Node::Array(vec![number(at)]))
                            .collect(),
                    );
                    match receiver {
                        js::Node::Local(_) => keys,
                        receiver => js::Node::Sequence(vec![receiver, keys]),
                    }
                }
                None => js::Node::Call(
                    Box::new(js::Node::Property(Box::new(receiver), "map".to_string())),
                    vec![js::Node::Closure(js::Closure {
                        parameters: vec![
                            js::Parameter {
                                name: "_".to_string(),
                            },
                            js::Parameter {
                                name: "$at".to_string(),
                            },
                        ],
                        body: vec![js::Node::Return(Box::new(js::Node::Array(vec![
                            js::Node::Local("$at".to_string()),
                        ])))],
                        is_async: false,
                        origin: None,
                    })],
                ),
            },
            // B543: with no concrete layout (a family no call instantiated —
            // a constant template `(U in T: bool)` binds nothing), the pairs
            // are built over the receiver as `keys` builds its keys, one slot
            // per position. It answered `[ ]` before, so the walk ran no times.
            Intrinsic::TupleEntries if positions.is_none() => js::Node::Call(
                Box::new(js::Node::Property(Box::new(receiver), "map".to_string())),
                vec![js::Node::Closure(js::Closure {
                    parameters: vec![
                        js::Parameter {
                            name: "$value".to_string(),
                        },
                        js::Parameter {
                            name: "$at".to_string(),
                        },
                    ],
                    body: vec![js::Node::Return(Box::new(js::Node::Array(vec![
                        js::Node::Array(vec![js::Node::Local("$at".to_string())]),
                        js::Node::Local("$value".to_string()),
                    ])))],
                    is_async: false,
                    origin: None,
                })],
            ),
            Intrinsic::TupleEntries => {
                let positions = positions.unwrap_or_default();
                let tuple = subject(&receiver);
                let mut items = Vec::with_capacity(positions.len() * 2);
                for (at, position) in positions.into_iter().enumerate() {
                    items.push(js::Node::Array(vec![number(at)]));
                    let (offset, width, is_tuple) = position;
                    match is_tuple {
                        false => items.push(element(tuple.clone(), position)),
                        // The pair `(key, value)` is itself flat: a tuple value
                        // contributes its slots, not a nested array.
                        true => items.extend((offset..offset + width).map(|slot| {
                            js::Node::PropertyIndex(Box::new(tuple.clone()), Box::new(number(slot)))
                        })),
                    }
                }
                over_receiver(receiver, js::Node::Array(items))
            }
            Intrinsic::TupleGet => {
                let key = key_at(key.unwrap_or(js::Node::Void));
                match positions {
                    Some(positions)
                        if positions
                            .iter()
                            .enumerate()
                            .any(|(at, (offset, _, is_tuple))| *is_tuple || *offset != at) =>
                    {
                        // `((tuple, at) => { if (at === 0) return ..; .. })(r, key[0])`
                        let tuple = js::Node::Local("$tuple".to_string());
                        let at = js::Node::Local("$at".to_string());
                        let last = positions.len().saturating_sub(1);
                        let mut body = Vec::with_capacity(positions.len());
                        for (index, position) in positions.into_iter().enumerate() {
                            let read = js::Node::Return(Box::new(element(tuple.clone(), position)));
                            if index == last {
                                body.push(read);
                            } else {
                                body.push(js::Node::If(js::IfBranch::If(
                                    Box::new(js::Node::Binary(
                                        BinaryOp::Eq,
                                        Box::new(at.clone()),
                                        Box::new(number(index)),
                                    )),
                                    vec![read],
                                    None,
                                )));
                            }
                        }
                        js::Node::Call(
                            Box::new(js::Node::Closure(js::Closure {
                                parameters: vec![
                                    js::Parameter {
                                        name: "$tuple".to_string(),
                                    },
                                    js::Parameter {
                                        name: "$at".to_string(),
                                    },
                                ],
                                body,
                                is_async: false,
                                origin: None,
                            })),
                            vec![receiver, key],
                        )
                    }
                    // Every position one slot at its own index: the read IS the
                    // subscript.
                    _ => js::Node::PropertyIndex(Box::new(receiver), Box::new(key)),
                }
            }
            _ => unreachable!("emit_tuple_intrinsic takes only the four tuple intrinsics"),
        }
    }

    /// A122 §3 — `t.map(|x| e)`, the comprehension `(x in t => e)` spelled as
    /// a call, emitted by the comprehension's own rule
    /// (`unrolled_comprehension`): where every source element and every
    /// result is one non-tuple slot and the binder dispatches through no
    /// bound, the flat array's own `.map` over the closure is exact; anything
    /// else is unrolled — the receiver read once, the closure emitted once per
    /// position with `U` bound to that position's element, each result
    /// spliced when it is a tuple.
    fn emit_tuple_map(
        &mut self,
        receiver: js::Node<'src>,
        transform: js::Node<'src>,
        call_expr_id: Option<Id>,
    ) -> js::Node<'src> {
        let native = |receiver: js::Node<'src>, transform: js::Node<'src>| {
            js::Node::Call(
                Box::new(js::Node::Property(Box::new(receiver), "map".to_string())),
                vec![transform],
            )
        };
        let Some(call_expr_id) = call_expr_id else {
            return native(receiver, transform);
        };
        let view = self.program.tuple_walk_views.get(&call_expr_id).copied();
        let result = self.program.tuple_map_results.get(&call_expr_id).copied();
        let closure_id = match self.program.entity_map.get(&call_expr_id) {
            Some(Expr::Call(call_id)) => self
                .program
                .function_calls
                .get(call_id)
                .and_then(|call| call.argument_ids.get(1).copied()),
            _ => None,
        };
        let (Some(view), Some(result), Some(closure_id)) = (view, result, closure_id) else {
            return native(receiver, transform);
        };
        let (Some(Type::Mapped(binder, _, _)), Some(Type::Mapped(_, _, result_template))) = (
            self.program.type_id_to_type_map.get(&view).cloned(),
            self.program.type_id_to_type_map.get(&result).cloned(),
        ) else {
            return native(receiver, transform);
        };
        let (Some(elements), Some(positions)) =
            (self.tuple_family_elements(view), self.tuple_positions(view))
        else {
            return native(receiver, transform);
        };
        let results_are_tuples: Vec<bool> = elements
            .iter()
            .map(|(_, bindings)| {
                let mut inner = self.current_substitution.clone();
                inner.extend(bindings.iter().copied());
                let outer = std::mem::replace(&mut self.current_substitution, inner);
                let is_tuple = matches!(
                    self.program
                        .type_id_to_type_map
                        .get(&self.resolve_type_id(result_template)),
                    Some(Type::Tuple(_, _))
                );
                self.current_substitution = outer;
                is_tuple
            })
            .collect();
        let bounded = self.program.generic_bounds.contains_key(&binder);
        let one_slot_each = positions
            .iter()
            .enumerate()
            .all(|(at, (offset, _, is_tuple))| !*is_tuple && *offset == at);
        if one_slot_each && !bounded && !results_are_tuples.contains(&true) {
            return native(receiver, transform);
        }
        let tuple = js::Node::Local("$tuple".to_string());
        let mut items = Vec::with_capacity(positions.len());
        for (((offset, width, is_tuple), (_, bindings)), result_is_tuple) in
            positions.into_iter().zip(elements).zip(results_are_tuples)
        {
            let element = match is_tuple {
                false => js::Node::PropertyIndex(
                    Box::new(tuple.clone()),
                    Box::new(js::Node::Number(offset.to_string(), None)),
                ),
                true => js::Node::Call(
                    Box::new(js::Node::Property(
                        Box::new(tuple.clone()),
                        "slice".to_string(),
                    )),
                    vec![
                        js::Node::Number(offset.to_string(), None),
                        js::Node::Number((offset + width).to_string(), None),
                    ],
                ),
            };
            let mut inner = self.current_substitution.clone();
            inner.extend(bindings);
            let outer = std::mem::replace(&mut self.current_substitution, inner);
            let mut throwaway = Vec::new();
            let closure = self
                .walk_entity(closure_id, &mut throwaway)
                .unwrap_or(js::Node::Void);
            self.current_substitution = outer;
            let call = js::Node::Call(Box::new(closure), vec![element]);
            items.push(match result_is_tuple {
                true => js::Node::Spread(Box::new(call)),
                false => call,
            });
        }
        js::Node::Call(
            Box::new(js::Node::Closure(js::Closure {
                parameters: vec![js::Parameter {
                    name: "$tuple".to_string(),
                }],
                body: vec![js::Node::Return(Box::new(js::Node::Array(items)))],
                is_async: false,
                origin: None,
            })),
            vec![receiver],
        )
    }

    /// The type the receiver of a method-call intrinsic has in this instance —
    /// the call's first argument's recorded type (a method call's `self`).
    fn call_receiver_type_id(&self, call_expr_id: Id) -> Option<TypeId> {
        if let Some(receiver_type_id) = self.program.tuple_call_receivers.get(&call_expr_id) {
            return Some(*receiver_type_id);
        }
        let Some(Expr::Call(call_id)) = self.program.entity_map.get(&call_expr_id) else {
            return None;
        };
        let receiver_id = *self
            .program
            .function_calls
            .get(call_id)?
            .argument_ids
            .first()?;
        self.expr_type_id(receiver_id)
    }

    /// A122 — each position of a tuple FAMILY value, as `(flat offset, flat
    /// width, whether the element is itself a tuple)`, under the substitution
    /// in force: a concrete tuple's elements directly, and a mapped tuple's
    /// `F[U := X]` per element `X` of its (recursively concrete) family. `None`
    /// when the family is still abstract here.
    fn tuple_positions(&mut self, type_id: TypeId) -> Option<Vec<(usize, usize, bool)>> {
        let elements = self.tuple_family_elements(type_id)?;
        let mut offset = 0;
        let mut positions = Vec::with_capacity(elements.len());
        for (element, bindings) in elements {
            let mut inner = self.current_substitution.clone();
            inner.extend(bindings);
            let outer = std::mem::replace(&mut self.current_substitution, inner);
            let width = self.flat_width(element);
            let is_tuple = matches!(
                self.program
                    .type_id_to_type_map
                    .get(&self.resolve_type_id(element)),
                Some(Type::Tuple(_, _))
            );
            self.current_substitution = outer;
            positions.push((offset, width, is_tuple));
            offset += width;
        }
        Some(positions)
    }

    /// The elements of a tuple family value in this instance, each with the
    /// binder bindings that type it: a concrete tuple's elements bind nothing;
    /// a mapped tuple `(U in T: F<U>)`'s element is its template `F` with `U`
    /// bound to `T`'s element (and whatever that element itself needed).
    fn tuple_family_elements(
        &self,
        type_id: TypeId,
    ) -> Option<Vec<(TypeId, Vec<(TypeId, TypeId)>)>> {
        let _guard = crate::util::RecursionGuard::enter()?;
        match self
            .program
            .type_id_to_type_map
            .get(&self.resolve_type_id(type_id))?
        {
            Type::Tuple(elements, _) => Some(
                elements
                    .iter()
                    .map(|element| (*element, Vec::new()))
                    .collect(),
            ),
            Type::Mapped(binder, family, template) => {
                let (binder, template) = (*binder, *template);
                let family = self.tuple_family_elements(*family)?;
                Some(
                    family
                        .into_iter()
                        .map(|(element, mut bindings)| {
                            bindings.push((binder, element));
                            (template, bindings)
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }

    /// `subject === <literal>` — the test a literal pattern compiles to.
    fn literal_equality(&mut self, literal_id: Id, subject: js::Node<'src>) -> js::Node<'src> {
        let mut throwaway = Vec::new();
        let literal = self
            .walk_entity(literal_id, &mut throwaway)
            .unwrap_or(js::Node::Void);
        js::Node::Binary(BinaryOp::Eq, Box::new(subject), Box::new(literal))
    }

    /// The capture variable ids a pattern binds, in order — so a guarded leg can
    /// clear their subject-slot aliases after the leg is compiled.
    fn pattern_capture_ids(pattern: &ExprPattern) -> Vec<Id> {
        let mut ids = Vec::new();
        fn collect(pattern: &ExprPattern, ids: &mut Vec<Id>) {
            match pattern {
                ExprPattern::Binding(capture_id) => ids.push(*capture_id),
                ExprPattern::Variant(_, _, payload) => {
                    for sub_pattern in payload {
                        collect(sub_pattern, ids);
                    }
                }
                ExprPattern::Tuple(elements) => {
                    for (sub_pattern, _width) in elements {
                        collect(sub_pattern, ids);
                    }
                }
                ExprPattern::Array(elements) => {
                    for sub_pattern in elements {
                        collect(sub_pattern, ids);
                    }
                }
                ExprPattern::Wildcard | ExprPattern::Literal(_) => {}
            }
        }
        collect(pattern, &mut ids);
        ids
    }

    fn compile_pattern(
        &mut self,
        pattern: &ExprPattern,
        subject: js::Node<'src>,
        conditions: &mut Vec<js::Node<'src>>,
        bindings: &mut Vec<js::Node<'src>>,
    ) {
        match pattern {
            ExprPattern::Wildcard => {}
            ExprPattern::Binding(capture_id) => {
                let name = self.ng.name_for(*capture_id);
                let mutable = self
                    .program
                    .variables
                    .get(capture_id)
                    .map(|variable| variable.mutable)
                    .unwrap_or(false);
                // B53 (rule 1): an aggregate capture from a place subject is
                // a value copy, like any binding of an aggregate place. The
                // `Array` arm below cloned its element reads already — skip
                // the second wrap when this subject is one of those.
                let already_cloned = matches!(
                    &subject,
                    js::Node::Call(callee, _)
                        if matches!(callee.as_ref(), js::Node::Local(name) if name == "__clone")
                );
                let subject = self.payload_view_capture_value(*capture_id, subject);
                let subject = if self.capture_copies(*capture_id) && !already_cloned {
                    self.used_helpers.insert("__clone");
                    js::Node::Call(
                        Box::new(js::Node::Local("__clone".to_string())),
                        vec![subject],
                    )
                } else {
                    subject
                };
                let variable = js::Variable {
                    name,
                    value: Box::new(self.declare_cell_if_boxed(*capture_id, subject)),
                };
                // B150: a capture an explicit `drop(c)` empties is rebound once.
                bindings.push(if mutable || self.slot_is_emptied_early(*capture_id) {
                    js::Node::LetVariable(variable)
                } else {
                    js::Node::ConstVariable(variable)
                });
            }
            ExprPattern::Variant(enum_id, variant_index, payload) => {
                // `bool` and numeric (C-like) enums lower to native scalars, so
                // their variants test by value (`subject === true` / `=== -1`)
                // rather than by array discriminant slot.
                if let Some(test) = self.scalar_variant_test(*enum_id, *variant_index, &subject) {
                    conditions.push(test);
                    return;
                }
                conditions.push(js::Node::Binary(
                    BinaryOp::Eq,
                    Box::new(js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number("0".to_string(), None)),
                    )),
                    Box::new(js::Node::Number(variant_index.to_string(), None)),
                ));
                for (data_index, sub_pattern) in payload.iter().enumerate() {
                    // Variant data sits after the variant index.
                    let element = js::Node::PropertyIndex(
                        Box::new(subject.clone()),
                        Box::new(js::Node::Number((data_index + 1).to_string(), None)),
                    );
                    self.compile_pattern(sub_pattern, element, conditions, bindings);
                }
            }
            ExprPattern::Tuple(elements) => {
                // Tuples store flat: read each leaf at its flat offset, reslicing a
                // multi-slot (sub-tuple) capture.
                let mut leaves = Vec::new();
                self.flatten_tuple_pattern(elements, &subject, 0, &mut leaves);
                for (sub_pattern, element) in leaves {
                    self.compile_pattern(sub_pattern, element, conditions, bindings);
                }
            }
            ExprPattern::Array(elements) => {
                // A fixed array stores as a plain JS array: element `i` reads
                // `subject[i]`, CLONED — a destructured binding is a value copy
                // (rule 1), and `__clone` is identity on scalars. Indices are
                // statically in range (count == length was checked at
                // resolution), so no bounds helper is needed.
                self.used_helpers.insert("__clone");
                for (index, sub_pattern) in elements.iter().enumerate() {
                    let element = js::Node::Call(
                        Box::new(js::Node::Local("__clone".to_string())),
                        vec![js::Node::PropertyIndex(
                            Box::new(subject.clone()),
                            Box::new(js::Node::Number(index.to_string(), None)),
                        )],
                    );
                    self.compile_pattern(sub_pattern, element, conditions, bindings);
                }
            }
            ExprPattern::Literal(literal_id) => {
                conditions.push(self.literal_equality(*literal_id, subject));
            }
        }
    }

    fn function(&mut self, function: &Function<'src>) -> js::Node<'src> {
        let name = self.ng.name_for(function.id);
        self.function_with_name(function, name)
    }

    fn function_with_name(&mut self, function: &Function<'src>, name: String) -> js::Node<'src> {
        // Never-silent (B55): every path that emits a callable funnels through
        // here, so this is where "a call resolved to NOTHING" becomes visible. A
        // function with no source body is a trait's signature-only requirement —
        // it is never the answer to a call, only what a call falls back to when
        // the receiver's generic never got bound. Record it; assembly refuses.
        if !function.has_body {
            // E190: with the frame that asked for it — the innermost emission
            // already on the stack, which is the caller's body, not this one.
            let requester = self.emitting_stack.last().copied();
            self.bodyless_emissions.push((function.id, requester));
        }
        self.emitting_stack.push(function.id);
        // M118: an `--explain-cost` report charges the selections this body's
        // calls compute to the declaration that wrote them.
        let enclosing_owner = crate::impl_select::set_selection_owner(Some(function.id));
        let parameters = function
            .parameters
            .iter()
            .map(|parameter_id| js::Parameter {
                name: self.ng.name_for(*parameter_id),
            })
            .collect::<Vec<_>>();
        // A body owning resource locals is restructured into per-resource
        // `try`/`finally` teardown (destruction.md §7); one owning none emits
        // exactly as before (byte-identical corpus gate).
        let mut body = self.parameter_entry_preludes(&function.parameters);
        body.extend(self.walk_function_body(function));
        // An `own` resource parameter not moved out drops at its LAST USE — or,
        // when the dataflow refuses to say, at the body's scope end
        // (destruction.md §6). `walk_function_body` above has already emitted
        // the split form when the last use is short of the end; this wraps the
        // whole body otherwise, keeping parameters last in the reverse order.
        let body = self.wrap_own_param_drops(function, body);
        crate::impl_select::set_selection_owner(enclosing_owner);
        self.emitting_stack.pop();
        self.record_function_frame(function, &name);
        js::Node::Function(js::Function {
            name,
            parameters,
            body,
            is_async: self.program.async_functions.contains(&function.id)
                || self
                    .current_instance
                    .as_ref()
                    .is_some_and(|instance| instance.is_async),
            origin: js::Function::origin_of(function.id),
        })
    }

    /// The function body's statements and tail, restructured for teardown.
    ///
    /// Three shapes, narrowest first, so a program that owns nothing keeps the
    /// bytes it had:
    ///
    /// 1. no resource declarations and no early-dropping `own` parameter — the
    ///    plain statement list;
    /// 2. resource declarations only — [`Self::walk_scope_body`] over the whole
    ///    body, which places each local's drop at its own last use;
    /// 3. an `own` resource parameter whose last use is short of the body's end
    ///    — the body SPLIT at that statement, the prefix wrapped in the
    ///    parameters' `try`/`finally` and the suffix (with the tail) emitted
    ///    after it. This is the parameter twin of a local's early drop, and it
    ///    is done here rather than in [`Self::wrap_own_param_drops`] because by
    ///    the time that runs the statement boundaries are gone.
    fn walk_function_body(&mut self, function: &Function<'src>) -> Vec<js::Node<'src>> {
        let mark = self.pending_temporaries.len();
        let mut body = self.walk_function_body_nodes(function);
        self.seal_pending_temporaries(mark, &mut body);
        body
    }

    fn walk_function_body_nodes(&mut self, function: &Function<'src>) -> Vec<js::Node<'src>> {
        let statements = &function.body.0;
        let tail = function.body.1;
        if let Some(split) = self.own_param_split(function) {
            let prefix = self.walk_scope_body(statements, 0, split, None);
            let finally = self.own_param_drop_nodes(function);
            let mut out = vec![js::Node::Try(prefix, finally)];
            out.extend(self.walk_scope_body(
                statements,
                split,
                statements.len(),
                Some((tail, TailDisposition::Return)),
            ));
            return out;
        }
        if self.scope_needs_drops(statements) {
            return self.walk_scope_body(
                statements,
                0,
                statements.len(),
                Some((tail, TailDisposition::Return)),
            );
        }
        let mut body = self.walk_list(statements);
        if let Some(return_expr) = self.walk_entity(tail, &mut body) {
            match return_expr {
                js::Node::Void => {}
                // A tail that already left the function — `fun a(): i32 { ret 1
                // }` — is the statement, not a value to return (B152: wrapping
                // it emitted `return return 1;`).
                node if node.is_divergent() => {
                    self.mark_tail(tail, &mut body);
                    body.push(node)
                }
                _ => {
                    self.mark_tail(tail, &mut body);
                    body.push(js::Node::Return(Box::new(return_expr)));
                }
            }
        }
        body
    }

    /// The statement index (exclusive) at which this function's owned resource
    /// parameters stop being live, when that is short of the body's end —
    /// `None` when they run to the end (the shipped whole-body wrap), when the
    /// dataflow refuses to answer for any of them, or when the function owns no
    /// droppable parameter at all.
    ///
    /// A parameter is declared before every statement, so its region starts at
    /// index 0 and the group discharges together at the LAST of their last uses
    /// — which keeps the reverse-declaration order `own_param_drop_nodes`
    /// emits for a simultaneous discharge.
    fn own_param_split(&self, function: &Function<'src>) -> Option<usize> {
        let parameters = self.own_param_drops(function);
        if parameters.is_empty() {
            return None;
        }
        let statements = &function.body.0;
        let bindings: Vec<Id> = parameters.iter().map(|(id, _)| *id).collect();
        // The parameters' region starts at the body's entry rather than after a
        // declaration statement, and — like any region — must cover every
        // teardown declared inside it.
        let end = statements.len();
        let extent = teardown::region_end(self.program, &bindings, statements, 0, end);
        (extent < end).then_some(extent)
    }

    /// This function's `own` resource parameters that actually destroy
    /// something, in declaration order.
    fn own_param_drops(&self, function: &Function<'src>) -> Vec<(Id, TypeId)> {
        function
            .parameters
            .iter()
            .filter(|parameter_id| self.program.dropped_bindings.contains(parameter_id))
            .filter_map(|parameter_id| {
                let type_id = self.program.parameters.get(parameter_id)?.type_id;
                teardown::drops_nontrivially(self.program, type_id)
                    .then_some((*parameter_id, type_id))
            })
            .collect()
    }

    /// The `finally` nodes destroying this function's owned resource parameters,
    /// in reverse declaration order.
    fn own_param_drop_nodes(&mut self, function: &Function<'src>) -> Vec<js::Node<'src>> {
        let mut finally: Vec<js::Node<'src>> = Vec::new();
        for (parameter_id, type_id) in self.own_param_drops(function).iter().rev() {
            let value = js::Node::Local(self.ng.name_for(*parameter_id));
            if let Some(drop) = self.slot_drop_node(*parameter_id, *type_id, value) {
                finally.push(drop);
            }
        }
        finally
    }

    /// Wrap a function body in a `try`/`finally` that drops its owned resource
    /// parameters (destruction.md §6) in reverse declaration order, or return the
    /// body unchanged when it has none — which every resource-free program does,
    /// keeping its output byte-identical. The parameter type ids match the glue
    /// `build_drop_glue` seeded from the same `parameters` table.
    ///
    /// A function whose parameters drop EARLY has already been split by
    /// [`Self::walk_function_body`]; this returns its body untouched, because
    /// `own_param_split` answering `Some` is exactly the case that already
    /// emitted the `finally`.
    fn wrap_own_param_drops(
        &mut self,
        function: &Function<'src>,
        body: Vec<js::Node<'src>>,
    ) -> Vec<js::Node<'src>> {
        if self.own_param_split(function).is_some() {
            return body;
        }
        let param_drops: Vec<(Id, TypeId)> = self.own_param_drops(function);
        if param_drops.is_empty() {
            return body;
        }
        let mut finally: Vec<js::Node<'src>> = Vec::new();
        for (parameter_id, type_id) in param_drops.iter().rev() {
            let value = js::Node::Local(self.ng.name_for(*parameter_id));
            if let Some(drop) = self.slot_drop_node(*parameter_id, *type_id, value) {
                finally.push(drop);
            }
        }
        vec![js::Node::Try(body, finally)]
    }

    /// How a `for` loop's protocol call (`next` / `next_mut`) lowers. The loop
    /// is a call site like any other and takes the SAME dispatch precedence as
    /// `Expr::Call`: a generic subject re-dispatches to the concrete type its
    /// constraint is bound to here; `self` in a trait default re-dispatches to
    /// the type the default is being specialized for; a concrete receiver whose
    /// impl is generic monomorphizes against the loop's recorded bindings.
    /// Emitting by bare id — which is all this did — left a generic callee's own
    /// parameters unbound, so ITS bounded calls resolved to the trait's empty
    /// abstract member (B55).
    fn for_each_next_dispatch(&mut self, for_each_id: Id, next_id: Id) -> Dispatch<'src> {
        let member = self.program.generic_dispatch.get(&for_each_id).copied();
        let concrete = match member {
            Some(GenericDispatch::OnConstraint(constraint_id, _)) => {
                self.current_substitution.get(&constraint_id).copied()
            }
            Some(GenericDispatch::OnType(type_id, _)) => type_id.or(self.current_self_type),
            None => None,
        };
        if let Some((GenericDispatch::OnConstraint(_, member_name), type_id))
        | Some((GenericDispatch::OnType(_, member_name), type_id)) = member.zip(concrete)
        {
            let preferred = self
                .program
                .bound_dispatch_traits
                .get(&for_each_id)
                .cloned();
            if let Some(dispatch) = self.resolve_dispatch_with(type_id, member_name, &[], preferred)
            {
                return dispatch;
            }
        }
        let name = match self.call_substitution(for_each_id, next_id, &[]) {
            Some(substitution) => self.emit_instance(next_id, &substitution),
            None => {
                self.ensure_function_emitted(next_id);
                self.ng.name_for(next_id)
            }
        };
        Dispatch::Call(name, self.program.async_functions.contains(&next_id))
    }

    /// The gate this call is retargeted to, if it is one of the split build's
    /// recognized route matches. `None` for every other call in every other
    /// build — which is why a flagless build emits exactly what it always did.
    fn split_gate_target(&self, call_id: Id, target_id: Id) -> Option<(Id, Id, usize)> {
        let gate = self.chunk_gate.as_ref()?;
        if !gate.calls.contains(&call_id) {
            return None;
        }
        gate.retarget
            .iter()
            .find(|(from, _, _)| *from == target_id)
            .map(|(_, to, source_at)| (*to, gate.preload, *source_at))
    }

    /// Re-keys a type substitution from one function's generic parameters onto
    /// another's, by position. The two must declare the same generics in the
    /// same order — which is the standing requirement on `swap`/`swap_split`,
    /// pinned by the gate's own test.
    fn rebind_by_position(
        &self,
        from: Id,
        to: Id,
        substitution: &HashMap<TypeId, TypeId>,
    ) -> HashMap<TypeId, TypeId> {
        let (Some(from), Some(to)) = (
            self.program.functions.get(&from),
            self.program.functions.get(&to),
        ) else {
            return HashMap::default();
        };
        from.generic_parameter_constraint_ids
            .iter()
            .zip(to.generic_parameter_constraint_ids.iter())
            .filter_map(|(from, to)| substitution.get(from).map(|bound| (*to, *bound)))
            .collect()
    }

    /// Notes a requirement in the frame currently being recorded — called at
    /// every requirement, memo hit or fresh emission alike (`const-eval.md`
    /// §10.6). A no-op outside the const pass.
    fn record_require(&mut self, key: Option<EmissionId>) {
        if let (Some(recorder), Some(key)) = (&mut self.recorder, key)
            && let Some(frame) = recorder.frames.last_mut()
        {
            frame.requires.push(key);
        }
    }

    /// Registers a keyed emission whose body is about to be walked: reserves its
    /// identity, files it under the memo key its emitter looks it up by, and
    /// notes it as a requirement of the frame that asked for it.
    fn record_keyed(
        &mut self,
        remember: impl FnOnce(&mut EmissionRecorder, EmissionId),
    ) -> Option<EmissionId> {
        let key = {
            let recorder = self.recorder.as_mut()?;
            let key = EmissionId::Keyed(recorder.keyed_slots.len());
            recorder.keyed_slots.push(None);
            remember(recorder, key);
            key
        };
        CONST_LOWERING_COUNT.with(|count| count.set(count.get() + 1));
        self.record_require(Some(key));
        Some(key)
    }

    /// Notes a keyed emission the memo already held as a requirement of the
    /// asking frame — the path that makes a memo hit contribute exactly what a
    /// fresh emission would.
    fn record_hit(&mut self, lookup: impl FnOnce(&EmissionRecorder) -> Option<EmissionId>) {
        let key = self.recorder.as_ref().and_then(lookup);
        self.record_require(key);
    }

    /// Pushes a freshly emitted instance body, or — when it turns out to be a
    /// copy of one already emitted for the same subject — shares that one and
    /// pushes nothing (backlog M16, audit run 6's F18).
    ///
    /// A generic function whose emitted body does not depend on `T` gets one
    /// byte-identical JS copy per instantiation: the five `with_file*` forms
    /// share one `scoped_file<T>` and `file.mjs` carried two copies of its
    /// nine-line helper. The memo key upstream is the type substitution, which
    /// is the right key for "have I emitted THIS instantiation" and the wrong
    /// one for "have I emitted this CODE" — so the question is asked again
    /// here, of the thing that actually matters, the emitted body.
    ///
    /// **T-independence is decided by the body rather than inferred from the
    /// types**, and the decision is exact rather than conservative: two bodies
    /// that render identically once each is stripped of its own name ARE the
    /// same function, whatever the substitution did on the way. Nothing has to
    /// reason about which of the transformer's dozens of
    /// per-monomorphization decisions the body consulted.
    ///
    /// **The safety condition is `landed_before`**, and it is what makes the
    /// share sound rather than merely plausible. A body may be shared only if
    /// walking it pushed NO new keyed emission of its own. If it pushed none,
    /// every name the body mentions was already emitted before this instance
    /// existed, so an identical earlier body calls exactly the same functions
    /// and swapping one for the other cannot change what runs. If it pushed
    /// one, that emission's freshly minted name would be in this body and not
    /// in the earlier one — the two could not render identically — except in
    /// the one shape where it could: a mutually recursive emission that
    /// mentions THIS instance's name, which the condition also refuses. The
    /// duplicate is always the LATER instance, whose nested requirements are
    /// all memo hits, so the condition costs the optimization nothing.
    ///
    /// The name this instance minted is spent either way. That is not waste
    /// but the recursion contract one seam up: an instance's identity is
    /// reserved BEFORE its body is walked, so a self-recursive body can call
    /// itself, and the body cannot be rendered — let alone compared — until
    /// the name exists. Spending it also keeps every LATER name where it was,
    /// so what a shared body does to the emitted file is exactly "one function
    /// fewer, its callers pointed at the survivor" and nothing else.
    fn push_or_share(
        &mut self,
        subject: SharedBodySubject,
        name: &str,
        js_function: js::Node<'src>,
        emission: Option<EmissionId>,
        landed_before: usize,
    ) -> Option<SharedBody> {
        if self.monomorphized.len() == landed_before {
            let body = canonical_instance_body(&js_function, name, &self.ng.minted);
            if let Some(shared) = self.shared_bodies.get(&(subject, body.clone())) {
                let shared = shared.clone();
                self.record_shared_frame(name, &shared.name);
                return Some(shared);
            }
            self.shared_bodies.insert(
                (subject, body),
                SharedBody {
                    name: name.to_string(),
                    emission,
                },
            );
        }
        self.monomorphized.push(js_function);
        self.record_landed(emission);
        None
    }

    /// Records where a keyed emission's node landed, once it is pushed.
    fn record_landed(&mut self, key: Option<EmissionId>) {
        let slot = self.monomorphized.len().checked_sub(1);
        if let (Some(recorder), Some(EmissionId::Keyed(index)), Some(slot)) =
            (self.recorder.as_mut(), key, slot)
        {
            recorder.keyed_slots[index] = Some(slot);
        }
    }

    /// Opens a recording frame: the three accumulating sets are lent to it, so
    /// what the body about to be walked adds is exactly what the frame holds.
    /// Returns `None` (and does nothing) outside the const pass.
    fn record_enter(&mut self) -> Option<FrameSets> {
        self.recorder.as_ref()?;
        let saved = (
            std::mem::take(&mut self.referenced_globals),
            std::mem::take(&mut self.used_helpers),
            std::mem::take(&mut self.used_imports),
        );
        if let Some(recorder) = &mut self.recorder {
            recorder.frames.push(EmissionRecord::default());
        }
        Some(saved)
    }

    /// Closes a frame, files it under `key`, and merges what it captured back
    /// into the enclosing accumulation — so an enclosing frame, and the
    /// assembly of a whole-program transform, see exactly what they saw before.
    /// Returns the closed frame when it is not filed under a key — the const
    /// world's site walk and prelude build both read their own frame back.
    fn record_leave(
        &mut self,
        saved: Option<FrameSets>,
        key: Option<EmissionId>,
    ) -> Option<EmissionRecord> {
        let (globals, helpers, imports) = saved?;
        let mut frame = self
            .recorder
            .as_mut()
            .and_then(|recorder| recorder.frames.pop())
            .unwrap_or_default();
        frame.globals = std::mem::replace(&mut self.referenced_globals, globals);
        frame.helpers = std::mem::replace(&mut self.used_helpers, helpers);
        frame.imports = std::mem::replace(&mut self.used_imports, imports);
        self.referenced_globals
            .extend(frame.globals.iter().copied());
        self.used_helpers.extend(frame.helpers.iter().copied());
        for (module, symbols) in &frame.imports {
            self.used_imports
                .entry(module.clone())
                .or_default()
                .extend(symbols.iter().cloned());
        }
        match (self.recorder.as_mut(), key) {
            (Some(recorder), Some(key)) => {
                recorder.records.insert(key, frame);
                None
            }
            _ => Some(frame),
        }
    }

    /// Emits a concrete (non-generic) function once, keyed by its id. Any active
    /// substitution and self-type are cleared while walking it, since its body
    /// has no generic parameters of its own and is not a default being
    /// specialized.
    fn ensure_function_emitted(&mut self, function_id: Id) {
        self.record_require(Some(EmissionId::Function(function_id)));
        if self.required_functions.contains_key(&function_id) {
            return;
        }
        // Already walking this body higher up the stack (a recursive call): the
        // call site just needs the name, so don't re-enter — otherwise a recursive
        // function would emit its body forever. The outer call records it below.
        if !self.emitting.insert(function_id) {
            return;
        }
        if let Some(function) = self.program.functions.get(&function_id) {
            if self.recorder.is_some() {
                CONST_LOWERING_COUNT.with(|count| count.set(count.get() + 1));
            }
            let saved = std::mem::take(&mut self.current_substitution);
            let saved_self = self.current_self_type.take();
            let saved_instance = self.enter_instance(function_id, Vec::new());
            let frame = self.record_enter();
            let js_function = self.function(function);
            self.record_leave(frame, Some(EmissionId::Function(function_id)));
            self.restore_instance(saved_instance);
            self.current_substitution = saved;
            self.current_self_type = saved_self;
            self.required_functions.insert(function_id, js_function);
        }
        self.emitting.remove(&function_id);
    }

    /// Re-dispatches a trait method call to the receiver's concrete `type_id`:
    /// resolves to the type's own impl member if it declares one, otherwise an
    /// inherited trait default specialized for the type (so the default's inner
    /// `self.method()` calls dispatch to this type too). The member may be an
    /// intrinsic or an `[extern]` external — which lower to a host form, not a
    /// call to an emitted function — so this returns a [`Dispatch`] describing
    /// how to emit it; `emit_dispatch` turns that into the actual call node. A
    /// generic dispatch resolving to an extern/intrinsic without this would mint
    /// a dangling name for a function that is never emitted.
    fn resolve_dispatch(&mut self, type_id: TypeId, member: &str) -> Option<Dispatch<'src>> {
        self.resolve_dispatch_with(type_id, member, &[], None)
    }

    /// The trait arguments a bound wrote, resolved through the current
    /// monomorphization — what [`crate::impl_select`] needs to tell an impl
    /// providing `MaybeSignal<str>` from one providing
    /// `MaybeSignal<SignalCell<str>>` on the same receiver.
    fn wanted_trait_arguments(&self, arguments: &[TypeId]) -> Vec<TypeId> {
        arguments
            .iter()
            .map(|argument| self.resolve_type_id(*argument))
            .collect()
    }

    /// `resolve_dispatch`, additionally binding the target method's OWN generics
    /// from `own_generic_values` (the call's bindings in declaration order —
    /// recorded against the trait member the analyzer saw, whose ids differ from
    /// each concrete impl's, so only positional values cross the re-dispatch),
    /// and — when the analyzer resolved the call through a trait — dispatching on
    /// THAT trait's surface (`preferred_trait`): its impl's override, else its
    /// default, never an inherent method that happens to share the name.
    fn resolve_dispatch_with(
        &mut self,
        type_id: TypeId,
        member: &str,
        own_generic_values: &[TypeId],
        preferred_trait: Option<(Id, Vec<TypeId>)>,
    ) -> Option<Dispatch<'src>> {
        let type_id = self.resolve_type_id(type_id);
        // A124 R3, THE BLANKET: a generic body whose parameter bound to a trait
        // OBJECT. There is no impl to select — the concrete type is gone — so
        // the member comes out of the value's own table, which is the same
        // lowering a written `o.member()` on a `dyn` takes.
        //
        // Only for a member the object's trait DECLARES (its own or a
        // supertrait's) — those are the table's. A member some BLANKET
        // provides (`impl type S: Src with Loud`) is not in the table, and
        // falls through to the ordinary selection with the object as the
        // concrete type, where the blanket is what applies.
        if let Some(Type::Dyn(trait_id, _)) = self.program.type_id_to_type_map.get(&type_id)
            && let Some(declared_async) = self.object_member_declared_async(*trait_id, member)
        {
            return Some(Dispatch::Object(member.to_string(), declared_async));
        }
        if let Some((trait_id, trait_arguments)) = preferred_trait {
            // Resolve strictly within the trait AND its instantiation (B73 R1).
            // The impl's override first...
            if let Some((member_id, impl_subject)) =
                self.resolve_member_on_trait_impl(type_id, trait_id, &trait_arguments, member)
            {
                return Some(self.dispatch_to_member(
                    member_id,
                    impl_subject,
                    type_id,
                    own_generic_values,
                ));
            }
            // ...else the trait's own default, specialized for this type.
            if let Some(default_id) =
                crate::mono::trait_default_member(self.program, trait_id, member)
            {
                let is_async = self.program.async_functions.contains(&default_id);
                return Some(Dispatch::Call(
                    self.emit_default_instance(default_id, type_id, own_generic_values),
                    is_async,
                ));
            }
            // The preference didn't materialize (shouldn't happen for a call the
            // analyzer resolved) — fall through to the general lookup.
        }
        if let Some((member_id, impl_subject)) = self.resolve_member_on_type(type_id, member) {
            return Some(self.dispatch_to_member(
                member_id,
                impl_subject,
                type_id,
                own_generic_values,
            ));
        }
        let default_id = crate::mono::resolve_inherited_default(
            self.program,
            self.current_admitting_file,
            type_id,
            member,
        )?;
        let is_async = self.program.async_functions.contains(&default_id);
        Some(Dispatch::Call(
            self.emit_default_instance(default_id, type_id, own_generic_values),
            is_async,
        ))
    }

    /// Lowers a resolved member to its dispatch: an intrinsic, an extern, or an
    /// emitted (possibly monomorphized) instance. Binds the impl's generics from
    /// the concrete receiver type — so a method whose body uses the impl's type
    /// parameter (`T::from_json_value` inside `List<T>::from_json_value`)
    /// resolves it concretely even when reached as a *nested* dispatch — plus
    /// the method's OWN generics from the call's ordered values (without which
    /// the instance emitted with them unbound — the silent no-op through a
    /// bound).
    fn dispatch_to_member(
        &mut self,
        member_id: Id,
        impl_subject: TypeId,
        type_id: TypeId,
        own_generic_values: &[TypeId],
    ) -> Dispatch<'src> {
        if let Some(intrinsic) = self.program.intrinsics.get(&member_id).copied() {
            return Dispatch::Intrinsic(intrinsic);
        }
        if let Some(binding) = self
            .program
            .external_functions
            .get(&member_id)
            .and_then(|external| external.extern_binding.clone())
        {
            return Dispatch::Extern(member_id, binding);
        }
        // The two arms above are the WHOLE external surface, and that is N109's
        // point. `List`'s `new` and `push` used to carry neither an `Intrinsic`
        // row nor an `[extern]` binding — the named-callee path recognized them
        // by function id — so a DISPATCH reaching one had no arm here, fell
        // through to the emitted-function name below, and minted a mangled name
        // for a function nothing ever emits: `impl List<type T> with Pusher<T>`
        // plus a `self.push(v)` in a trait default compiled clean and threw
        // `ReferenceError: $b is not defined` at runtime (B359). They are rows
        // in `intrinsics` now, so every external a dispatch can land on has a
        // lowering keyed by member id and this function cannot be incomplete
        // again for the same reason.
        // The impl's binders bind from the receiver's SHAPE and then from its
        // BOUNDS: in `impl Stage<type S, type R: IntoFlow<type N: Default>>`
        // the body's `N::default()` names `N`, which only `R`'s own `IntoFlow`
        // impl grounds. Reached through a bound (`f.fresh()` with `F:
        // Fresh<T>`), the shape alone left `N` open and the static call landed
        // on `Default`'s bodiless requirement — B498's internal error. The
        // analyzer's direct call records the same binders, and the native
        // emitter has always bound both halves.
        let mut substitution = HashMap::default();
        impl_select::bind_subject_and_bounds(
            self.program,
            impl_subject,
            type_id,
            &mut substitution,
        );
        if !own_generic_values.is_empty()
            && let Some(function) = self.program.functions.get(&member_id)
        {
            for (constraint_id, value) in function
                .generic_parameter_constraint_ids
                .iter()
                .zip(own_generic_values.iter())
            {
                substitution.insert(*constraint_id, *value);
            }
        }
        let name = if substitution.is_empty() {
            self.ensure_function_emitted(member_id);
            self.ng.name_for(member_id)
        } else {
            self.emit_instance(member_id, &substitution)
        };
        let is_async = self.program.async_functions.contains(&member_id);
        Dispatch::Call(name, is_async)
    }

    /// A member provided by `type_id`'s impl OF `trait_id` specifically — the
    /// trait-scoped counterpart of `resolve_member_on_type`, immune to inherent
    /// name collisions. The selection is [`crate::impl_select`]'s, so a blanket
    /// impl is reachable here (B158) and a constructor-headed impl outranks it.
    fn resolve_member_on_trait_impl(
        &self,
        type_id: TypeId,
        trait_id: Id,
        trait_arguments: &[TypeId],
        member: &str,
    ) -> Option<(Id, TypeId)> {
        let arguments = self.wanted_trait_arguments(trait_arguments);
        if let Some(selected) = self.select_member_here(
            type_id,
            member,
            Some(impl_select::WantedTrait {
                trait_id,
                arguments: &arguments,
            }),
        ) {
            return Some((selected.member_id, selected.impl_subject));
        }
        // B359: the member may be provided through a SUB-trait's clause —
        // [`crate::mono::select_member_through_subtraits`] has the rule, shared
        // with the native emitter. It goes through `impl_select::select_member`
        // rather than `select_member_here`: a failed scoped lookup RECORDS an
        // admission miss (E185's plumbing), and a probe that is expected to
        // miss must not leave one behind.
        crate::mono::select_member_through_subtraits(
            self.program,
            self.current_admitting_file,
            type_id,
            trait_id,
            member,
        )
        .map(|selected| (selected.member_id, selected.impl_subject))
    }

    /// Lowers a resolved [`Dispatch`] to its call node with `args` (the receiver
    /// is the first argument). An async member is awaited.
    fn emit_dispatch(
        &mut self,
        dispatch: Dispatch<'src>,
        args: Vec<js::Node<'src>>,
        call_expr_id: Option<Id>,
    ) -> js::Node<'src> {
        match dispatch {
            Dispatch::Intrinsic(intrinsic) => self.emit_intrinsic(intrinsic, args, call_expr_id),
            Dispatch::Extern(member_id, binding) => {
                let call = self.emit_extern(member_id, binding, args);
                self.maybe_await(member_id, call)
            }
            Dispatch::Call(name, is_async) => {
                let call = js::Node::Call(Box::new(js::Node::Local(name)), args);
                if is_async {
                    js::Node::Await(Box::new(call))
                } else {
                    call
                }
            }
            Dispatch::Object(member_name, declared_async) => {
                let call = self.emit_object_call(&member_name, args);
                if declared_async {
                    js::Node::Await(Box::new(call))
                } else {
                    call
                }
            }
        }
    }

    /// A124 R3 / trait-objects.md §6.2: the module-level vtable for one coerced
    /// `(type, trait)` pair, emitted once and shared by every coercion of that
    /// pair.
    ///
    /// ```js
    /// const $vt = { get: get3, on_change: on_change4 };
    /// ```
    ///
    /// A member name maps to the emitted free function for that pair. **No
    /// adapter shim is needed** for the common case, which is §6.2's own
    /// finding: a method is already a free function taking the receiver as
    /// argument 0, so the slot is the function itself. An intrinsic or an
    /// `[extern]`-bound member has no such function, so those slots take a
    /// wrapping arrow — the only shape that needs one.
    ///
    /// The slot set is what an object can dispatch, which is NOT the trait's
    /// whole surface: a generic member (`Source::map<U>`) and one naming `Self`
    /// are unreachable through an object (the analyzer refuses those calls by
    /// name) and take no slot. `Source` therefore has exactly two, which is the
    /// two-slot table A124's cost table prices.
    ///
    /// Keyed by `(trait, type key)` so deduplication is free, exactly as §6.2
    /// asks: two coercions of one pair share one table because the key is
    /// identical.
    fn emit_vtable(&mut self, type_id: TypeId, trait_id: Id, trait_arguments: &[TypeId]) -> String {
        let type_id = self.resolve_type_id(type_id);
        // B437: the TRAIT APPLICATION is part of the key. `impl Square with
        // Shape<i32>` and `with Shape<str>` are two tables over one type, and
        // keying by the trait alone handed `dyn Shape<str>` the first one built
        // — its `area` answered `16` where native answered `"big"`.
        let mut type_key = self.type_key(type_id);
        type_key.push('@');
        self.write_type_key_arguments(trait_arguments, &mut type_key);
        let key = (trait_id, type_key);
        if let Some(name) = self.vtables.get(&key) {
            let name = name.clone();
            self.record_hit(|recorder| recorder.vtables.get(&name).copied());
            return name;
        }
        let name = self.ng.next_name();
        // Inserted BEFORE the slots are resolved: a member's body may coerce a
        // value of this very pair (a node holding a `dyn` of its own kind), and
        // the recursion has to find the name rather than build a second table.
        self.vtables.insert(key, name.clone());
        // G25: a table is a keyed emission like an instance — a `const`
        // evaluation reaching a `dyn` coercion reaches the table and, through
        // its frame, the members it names. Unrecorded, the const world had no
        // declaration for it (`$a` is not defined).
        let emission = self.record_keyed(|recorder, id| {
            recorder.vtables.insert(name.clone(), id);
        });
        let frame = self.record_enter();
        let members = self.object_dispatchable_members(trait_id);
        let mut entries: Vec<(String, js::Node<'src>)> = Vec::with_capacity(members.len());
        for member_name in members {
            // B532: a supertrait's member is selected at the SUPERTRAIT's
            // instantiation, which the clause chain passes down.
            let preferred = crate::mono::object_member_preference(
                self.program,
                trait_id,
                trait_arguments,
                member_name,
            )
            .or_else(|| Some((trait_id, trait_arguments.to_vec())));
            let Some(dispatch) = self.resolve_dispatch_with(type_id, member_name, &[], preferred)
            else {
                continue;
            };
            let slot = match dispatch {
                // §6.2: the emitted function IS the slot.
                Dispatch::Call(function_name, false) => js::Node::Local(function_name),
                // An async member, an intrinsic or an extern has no plain
                // receiver-first function to name, so the slot is the one-line
                // arrow that calls it. The arity is the member's, so the
                // wrapper forwards exactly what the call site passes.
                other => {
                    let arity = self.object_member_arity(trait_id, member_name);
                    let parameters: Vec<js::Parameter> = (0..arity)
                        .map(|_| js::Parameter {
                            name: self.ng.next_name(),
                        })
                        .collect();
                    let arguments: Vec<js::Node<'src>> = parameters
                        .iter()
                        .map(|parameter| js::Node::Local(parameter.name.clone()))
                        .collect();
                    let is_async = matches!(other, Dispatch::Call(_, true));
                    let call = self.emit_dispatch(other, arguments, None);
                    js::Node::Closure(js::Closure {
                        parameters,
                        body: vec![js::Node::Return(Box::new(call))],
                        is_async,
                        origin: None,
                    })
                }
            };
            entries.push((member_name.to_string(), slot));
        }
        // S1b: in a program that prints a `dbg`, the table also carries the
        // value's printer, so a `dyn` prints what it holds. `$show` cannot
        // collide with a member: no vilan name starts with `$`.
        if let Some(show) = self.object_show_slot(type_id) {
            entries.push(("$show".to_string(), show));
        }
        // E324: the sidecar names this table by its functions (a listed arm:
        // it records, it emits nothing).
        self.record_vtable(type_id, trait_id, &entries);
        // M89: a table whose every slot names a function is a function of its
        // slot set, so a second pair answering every member with the same
        // functions — a blanket's members over two stage types, say — names
        // the first table rather than building an identical object. The name
        // reserved above stays (a member body may already have taken it), as
        // an alias of the first.
        let slot_set: Option<Vec<(String, String)>> = entries
            .iter()
            .map(|(member, slot)| match slot {
                js::Node::Local(function_name) => Some((member.clone(), function_name.clone())),
                _ => None,
            })
            .collect();
        if let Some(slot_set) = slot_set {
            if let Some(first) = self.vtables_by_slots.get(&slot_set) {
                let first = first.clone();
                self.record_hit(|recorder| recorder.vtables.get(&first).copied());
                self.monomorphized
                    .push(js::Node::ConstVariable(js::Variable {
                        name: name.clone(),
                        value: Box::new(js::Node::Local(first)),
                    }));
                self.record_leave(frame, emission);
                self.record_landed(emission);
                return name;
            }
            self.vtables_by_slots.insert(slot_set, name.clone());
        }
        self.monomorphized
            .push(js::Node::ConstVariable(js::Variable {
                name: name.clone(),
                value: Box::new(js::Node::Vtable(entries)),
            }));
        self.record_leave(frame, emission);
        self.record_landed(emission);
        name
    }

    /// The members an object over `trait_id` can dispatch, in declaration order
    /// (the trait's own, then each supertrait's) — the trait's members minus the
    /// two shapes no table slot can hold: a generic one, and one naming `Self`.
    ///
    /// Shares its filter with the analyzer's per-call refusal, which is what
    /// keeps the two from drifting: a member this list drops is a member
    /// `resolve_method_call` reports `NotThroughObject` for, so no call can
    /// reach a slot that was never built.
    fn object_dispatchable_members(&self, trait_id: Id) -> Vec<&'src str> {
        let mut out: Vec<&'src str> = Vec::new();
        let mut stack = vec![trait_id];
        let mut seen: HashSet<Id> = HashSet::default();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(trait_) = self.program.traits.get(&id) else {
                continue;
            };
            for (member_name, member_id) in &trait_.declared_members {
                let Some(function) = self.program.functions.get(member_id) else {
                    continue;
                };
                if !function.generic_parameter_constraint_ids.is_empty() {
                    continue;
                }
                let names_self = |type_id: &TypeId| {
                    matches!(
                        self.program.type_id_to_type_map.get(type_id),
                        Some(Type::Trait(mentioned, _)) if *mentioned == id
                    )
                };
                if function.return_type_id.as_ref().is_some_and(names_self) {
                    continue;
                }
                let receiverless = function
                    .parameters
                    .first()
                    .and_then(|parameter_id| self.program.parameters.get(parameter_id))
                    .is_none_or(|parameter| parameter.name != "self");
                if receiverless {
                    continue;
                }
                // §6.2's reachability: a slot for a member no call reaches
                // through an object would make that member a monomorphization
                // root for nothing.
                if !self
                    .program
                    .dyn_dispatched_members
                    .contains(&(trait_id, *member_name))
                {
                    continue;
                }
                if out.contains(member_name) {
                    continue;
                }
                out.push(member_name);
            }
            for supertrait_type_id in &trait_.supertraits {
                if let Some(Type::Trait(super_id, _)) =
                    self.program.type_id_to_type_map.get(supertrait_type_id)
                {
                    stack.push(*super_id);
                }
            }
        }
        out
    }

    /// Whether `trait_id` (or the supertrait that declares it) declares
    /// `member` async — the await a call through the object's table takes —
    /// or `None` when no trait in the chain declares it at all.
    fn object_member_declared_async(&self, trait_id: Id, member: &str) -> Option<bool> {
        let mut stack = vec![trait_id];
        let mut seen: HashSet<Id> = HashSet::default();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(trait_) = self.program.traits.get(&id) else {
                continue;
            };
            if let Some(member_id) = trait_.declarations.get(member) {
                return Some(self.program.async_functions.contains(member_id));
            }
            for supertrait_type_id in &trait_.supertraits {
                if let Some(Type::Trait(super_id, _)) =
                    self.program.type_id_to_type_map.get(supertrait_type_id)
                {
                    stack.push(*super_id);
                }
            }
        }
        None
    }

    /// A trait member's parameter count INCLUDING the receiver — the arity a
    /// vtable slot's wrapping arrow forwards.
    fn object_member_arity(&self, trait_id: Id, member: &str) -> usize {
        let mut stack = vec![trait_id];
        let mut seen: HashSet<Id> = HashSet::default();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(trait_) = self.program.traits.get(&id) else {
                continue;
            };
            if let Some(member_id) = trait_.declarations.get(member)
                && let Some(function) = self.program.functions.get(member_id)
            {
                return function.parameters.len();
            }
            for supertrait_type_id in &trait_.supertraits {
                if let Some(Type::Trait(super_id, _)) =
                    self.program.type_id_to_type_map.get(supertrait_type_id)
                {
                    stack.push(*super_id);
                }
            }
        }
        1
    }

    /// A call through a trait object's table (A124 R3): `o[1].get(o[0], ..)`.
    ///
    /// The pair is read twice, so a receiver whose evaluation is observable
    /// cannot simply be written twice. A PURE receiver — a local, or an index
    /// or property read reaching one — is duplicated, which is the common case
    /// (a binding, a parameter, a struct field) and costs nothing; anything
    /// else is bound by a one-argument arrow applied to it, which evaluates it
    /// exactly once and keeps the whole thing an expression, so no statement
    /// slot is needed and no short-circuit context changes meaning.
    fn emit_object_call(
        &mut self,
        member_name: &str,
        mut args: Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        if args.is_empty() {
            // The analyzer wires a method call's receiver as argument 0, so an
            // empty list is a compiler bug rather than a program's mistake.
            return js::Node::Void;
        }
        let receiver = args.remove(0);
        if Self::node_is_pure_read(&receiver) {
            return Self::object_call_node(receiver.clone(), receiver, member_name, args);
        }
        let binder = self.ng.next_name();
        let bound = js::Node::Local(binder.clone());
        let call = Self::object_call_node(bound.clone(), bound, member_name, args);
        js::Node::Call(
            Box::new(js::Node::Closure(js::Closure {
                parameters: vec![js::Parameter { name: binder }],
                body: vec![js::Node::Return(Box::new(call))],
                is_async: false,
                origin: None,
            })),
            vec![receiver],
        )
    }

    fn object_call_node(
        table_of: js::Node<'src>,
        value_of: js::Node<'src>,
        member_name: &str,
        rest: Vec<js::Node<'src>>,
    ) -> js::Node<'src> {
        let index = |node: js::Node<'src>, slot: &str| {
            js::Node::PropertyIndex(
                Box::new(node),
                Box::new(js::Node::Number(slot.to_string(), None)),
            )
        };
        let mut arguments = vec![index(value_of, "0")];
        arguments.extend(rest);
        js::Node::Call(
            Box::new(js::Node::Property(
                Box::new(index(table_of, "1")),
                member_name.to_string(),
            )),
            arguments,
        )
    }

    /// Whether re-evaluating this node is unobservable — a name, or a read
    /// chain that bottoms out in one. Deliberately narrow: anything with a
    /// call, an assignment or an operator in it answers `false` and takes the
    /// binding arrow.
    fn node_is_pure_read(node: &js::Node<'src>) -> bool {
        match node {
            js::Node::Local(_) => true,
            js::Node::Property(subject, _) => Self::node_is_pure_read(subject),
            js::Node::PropertyIndex(subject, index) => {
                Self::node_is_pure_read(subject)
                    && matches!(**index, js::Node::Number(..) | js::Node::String(_))
            }
            _ => false,
        }
    }

    /// Emits a trait default method specialized for a concrete type, keyed by
    /// (default, type) so each pairing is emitted once. While walking the body,
    /// `current_self_type` is the concrete type so its `self.method()` calls
    /// re-dispatch there, and `current_substitution` binds the TRAIT's own
    /// generic parameters to the arguments this type implements it at (B58) —
    /// so a `T`-typed value's bound-member call grounds the same way it does
    /// in a generic function's body.
    ///
    /// B566: a default with generic parameters of its OWN (`fun shown<S:
    /// Show>(self, item: S)`) is one instance per binding of them as well as
    /// per receiver type — `own_generic_values` is the call's binding of them
    /// in declaration order (positional, as every re-dispatch carries them;
    /// the native emitter's F34 rule). Keyed by the type alone, the default
    /// ran with `S` unbound, so its `item.show()` reached `Show`'s body-less
    /// requirement: the never-silent internal error, from a program the
    /// inherent spelling of the same member built.
    fn emit_default_instance(
        &mut self,
        default_id: Id,
        type_id: TypeId,
        own_generic_values: &[TypeId],
    ) -> String {
        let own_entries: Vec<(TypeId, TypeId)> = self
            .program
            .functions
            .get(&default_id)
            .map(|function| {
                function
                    .generic_parameter_constraint_ids
                    .iter()
                    .copied()
                    .zip(own_generic_values.iter().copied())
                    .collect()
            })
            .unwrap_or_default();
        let mut key_text = self.type_key(type_id);
        for (_, value) in &own_entries {
            key_text.push('|');
            key_text.push_str(&self.type_key(*value));
        }
        let key = (default_id, key_text);
        if let Some(name) = self.default_instances.get(&key) {
            let name = name.clone();
            self.record_hit(|recorder| recorder.defaults.get(&key).copied());
            return name;
        }
        let source_name = self
            .program
            .functions
            .get(&default_id)
            .map(|function| function.name);
        let name = self.ng.instance_name(source_name);
        self.default_instances.insert(key.clone(), name.clone());
        if let Some(function) = self.program.functions.get(&default_id) {
            let emission = self.record_keyed(|recorder, id| {
                recorder.defaults.insert(key.clone(), id);
            });
            let mut substitution = self.trait_parameter_substitution(default_id, type_id);
            // The receiver may still NAME the enclosing instance's parameters
            // (`Mapped<S, i32, str>` built inside `fun doubled<S: Src<i32>>`
            // and read through a default there): its binders bind TO them
            // (`S := S`), and the body runs under this substitution alone, so
            // the enclosing instance's `S := Root` was dropped at the door and
            // the impl's `self.up.get()` reached `Src`'s body-less `get` (the
            // never-silent internal error). Resolve what the receiver binds
            // through the enclosing substitution, and carry the bindings of
            // the parameters the receiver's own type mentions. The instance
            // key (`type_key`) already spells those parameters resolved.
            for value in substitution.values_mut() {
                *value = self.resolve_type_id(*value);
            }
            let mut mentioned = Vec::new();
            crate::mono::collect_type_generics(self.program, type_id, 0, &mut mentioned);
            // B566: the default's own generics, resolved the same way — a
            // value written in the CALLER's binders (`Option<U>`) keeps
            // those binders' bindings beside it.
            for (constraint_id, value) in &own_entries {
                substitution.insert(*constraint_id, self.resolve_type_id(*value));
                crate::mono::collect_type_generics(self.program, *value, 0, &mut mentioned);
            }
            for generic in mentioned {
                if !substitution.contains_key(&generic)
                    && let Some(bound) = self.current_substitution.get(&generic).copied()
                {
                    substitution.insert(generic, self.resolve_type_id(bound));
                }
            }
            let saved_self = self.current_self_type.replace(type_id);
            let saved_substitution =
                std::mem::replace(&mut self.current_substitution, substitution);
            // B743: the default's OWN instance record, never the caller's. A
            // default is emitted once per receiver type, from whichever body
            // reaches it first, and that body's record answered "async" for it
            // whenever the caller was async — an `async function` its
            // synchronous call sites did not await (`[object Promise]`).
            let saved_adapted = std::mem::take(&mut self.current_adapted);
            let saved_instance = std::mem::replace(
                &mut self.current_instance,
                self.program
                    .adapted_instances
                    .get(&(default_id, Vec::new()))
                    .cloned(),
            );
            let frame = self.record_enter();
            let landed_before = self.monomorphized.len();
            let js_function = self.function_with_name(function, name.clone());
            self.current_adapted = saved_adapted;
            self.current_instance = saved_instance;
            self.current_self_type = saved_self;
            self.current_substitution = saved_substitution;
            // A trait default's body is specialized per type exactly as a
            // generic body is per `T`, and pays the same per-instantiation
            // copy when it does not depend on the type (backlog M16).
            let shared = self.push_or_share(
                SharedBodySubject::Default(default_id),
                &name,
                js_function,
                emission,
                landed_before,
            );
            self.record_leave(frame, emission);
            if let Some(shared) = shared {
                self.default_instances
                    .insert(key.clone(), shared.name.clone());
                if let Some(recorder) = self.recorder.as_mut()
                    && let Some(emission) = shared.emission
                {
                    recorder.defaults.insert(key, emission);
                }
                self.record_require(shared.emission);
                return shared.name;
            }
        }
        name
    }

    /// B58: the substitution a trait default body is specialized under — the
    /// trait's own generic parameters bound to the arguments `type_id`
    /// implements the trait at (`impl Box with Holder<Dog>` binds `T = Dog`),
    /// plus the providing impl's own binders bound from the concrete receiver
    /// (`impl Bag<type E> with Holder<E>` against `Bag<Dog>` binds `E = Dog`,
    /// which is what grounds a trait argument written in the impl's terms).
    ///
    /// Without this the body ran under an EMPTY substitution, so a call the
    /// analyzer resolved through `T`'s declared bound
    /// (`GenericDispatch::OnConstraint`) had nothing to ground `T` to and fell
    /// through to the trait's abstract member — which the never-silent guard
    /// (B55) now reports rather than emitting an empty body.
    fn trait_parameter_substitution(
        &self,
        default_id: Id,
        type_id: TypeId,
    ) -> HashMap<TypeId, TypeId> {
        crate::mono::trait_parameter_substitution(
            self.program,
            self.current_admitting_file,
            default_id,
            type_id,
        )
    }

    /// Whether a scope needs `try`/`finally` teardown: some direct statement
    /// declares a resource this scope drops (destruction.md §7) whose destruction
    /// is not a complete no-op. A resource-free program never hits this (empty
    /// `dropped_bindings`), so its output stays byte-identical.
    fn scope_needs_drops(&self, statements: &[Id]) -> bool {
        statements
            .iter()
            .any(|statement| !matches!(self.statement_teardown(*statement), ScopeTeardown::None))
    }

    /// What a direct statement of a scope owes at the scope's end: a resource
    /// `let`'s teardown, or — B62 — the resource payloads a `let`-pattern
    /// captured out of a consumed subject. Nothing for every other statement.
    fn statement_teardown(&self, statement: Id) -> ScopeTeardown {
        // N154: what a statement owes is `teardown::statement_teardown`'s
        // answer, which the native emitter reads too; the shape (one `let`, or
        // a destructure's captures) is this emitter's, since it decides how
        // the drop is written.
        let bindings = teardown::statement_teardown(self.program, statement);
        if bindings.is_empty() {
            return ScopeTeardown::None;
        }
        match self.program.entity_map.get(&statement) {
            Some(Expr::Variable(variable_id)) => ScopeTeardown::Binding(*variable_id),
            _ => ScopeTeardown::Captures(bindings),
        }
    }

    /// The pattern's captures this scope must destroy, in declaration order: the
    /// ones the drop planner left owning a resource payload at their scope's end
    /// (B62). Empty for every data pattern, and for a capture moved onward.
    fn droppable_pattern_captures(&self, pattern: &ExprPattern) -> Vec<Id> {
        Self::pattern_capture_ids(pattern)
            .into_iter()
            .filter(|capture_id| {
                self.program.dropped_bindings.contains(capture_id)
                    && teardown::binding_drops_nontrivially(self.program, *capture_id)
            })
            .collect()
    }

    /// The `finally` nodes for a pattern's owned captures, in REVERSE declaration
    /// order — the order a scope's own locals drop in.
    ///
    /// The value destroyed is the capture's binding on the DECLARED path
    /// (`compile_pattern`) and its subject-slot accessor on the ALIASED path
    /// (`compile_is_pattern`, which a guarded leg uses): a resource never copies,
    /// so a guarded leg's capture is still an accessor here, and the slot it
    /// names has exactly one owner because the match consumed the subject.
    fn capture_drop_nodes(&mut self, captures: Vec<Id>) -> Vec<js::Node<'src>> {
        let mut drops = Vec::new();
        for capture_id in captures.into_iter().rev() {
            let Some(type_id) = self
                .program
                .variables
                .get(&capture_id)
                .map(|variable| variable.type_id)
            else {
                continue;
            };
            let accessor = self.is_bindings.get(&capture_id).cloned();
            let value = accessor.unwrap_or_else(|| js::Node::Local(self.ng.name_for(capture_id)));
            if let Some(drop) = self.slot_drop_node(capture_id, type_id, value) {
                drops.push(drop);
            }
        }
        drops
    }

    /// Emit a scope body (statements + tail) with per-resource `try`/`finally`
    /// teardown (destruction.md §7, as amended by `lifetimes.md` §6). Each owned
    /// resource declaration is emitted, then the statements it stays live across
    /// are wrapped in a `try` whose `finally` drops it — declarations stay
    /// OUTSIDE their own `try` (a panic mid-acquisition never drops an
    /// unacquired value), and nested tries discharge in reverse declaration
    /// order. `ret` / `break` / `continue` / a thrown panic all leave through
    /// the finallys natively.
    ///
    /// **S3: the region ends at the LAST USE, not at the scope's end.**
    /// [`Self::teardown_extent`] answers where, as an exclusive statement index;
    /// the scope then continues *after* the `try` instead of being nested inside
    /// it. An extent of `end` reproduces the shipped scope-end shape exactly,
    /// which is what an opaque binding falls back to.
    ///
    /// `start`/`end` bound the statement range this call owns, and `tail` is
    /// `Some` only when the range reaches the scope's own end — a range cut
    /// short by an earlier drop point has no tail to emit.
    fn walk_scope_body(
        &mut self,
        statements: &[Id],
        start: usize,
        end: usize,
        tail: Option<(Id, TailDisposition)>,
    ) -> Vec<js::Node<'src>> {
        let mut out: Vec<js::Node<'src>> = Vec::new();
        let mut tail = tail;
        let mut index = start;
        while index < end {
            let statement = statements[index];
            let teardown = self.statement_teardown(statement);
            if !matches!(teardown, ScopeTeardown::None) {
                // Emit the declaration (outside its own `try`).
                self.emit_statement(statement, &mut out);
                let extent = self.teardown_extent(&teardown, statements, index, end);
                let inner_tail = if extent == end { tail.take() } else { None };
                // A binding nothing reads again drops right here, and an empty
                // `try` would be the only thing between the acquisition and the
                // drop: there is no window for a throw to escape through, so
                // the bare call is the same program, shorter.
                let region_is_empty = extent == index + 1 && inner_tail.is_none();
                // The region is walked BEFORE the teardown is built, in both
                // shapes: `capture_drop_nodes` reads the `is_bindings` alias
                // table the walk fills in, and every minted name is drawn from
                // the same generator, so building the drop first would rename
                // every helper after it.
                let inner = (!region_is_empty)
                    .then(|| self.walk_scope_body(statements, index + 1, extent, inner_tail));
                let teardown_nodes = match teardown {
                    ScopeTeardown::None => Vec::new(),
                    ScopeTeardown::Binding(variable_id) => {
                        let type_id = self.program.variables.get(&variable_id).unwrap().type_id;
                        let value = js::Node::Local(self.ng.name_for(variable_id));
                        self.slot_drop_node(variable_id, type_id, value)
                            .map(|node| vec![node])
                            .unwrap_or_default()
                    }
                    ScopeTeardown::Captures(captures) => self.capture_drop_nodes(captures),
                };
                match inner {
                    Some(inner) => out.push(js::Node::Try(inner, teardown_nodes)),
                    None => out.extend(teardown_nodes),
                }
                index = extent;
                continue;
            }
            self.emit_statement(statement, &mut out);
            index += 1;
        }
        if let Some((tail, disposition)) = tail {
            self.emit_scope_tail(tail, disposition, &mut out);
        }
        out
    }

    /// Where a declaration's teardown region ends — an EXCLUSIVE index into
    /// `statements`, never past `end` and never before `declaration + 1`.
    ///
    /// The analyzer answers per BINDING ([`crate::analyzer::DropExtent`],
    /// `lifetimes.md` §6) with
    /// the chain of statements enclosing the last read, outermost first; this
    /// picks the chain element that is a direct statement of the range being
    /// emitted. Three refusals all fall back to `end`, which is the scope-end
    /// law that shipped: no answer at all (an opaque binding — a capture, a
    /// cross-region read, an unfollowable loan), an explicit `ScopeEnd`, and a
    /// chain naming no statement of this range (the read is in the scope's tail
    /// or somewhere this walk does not emit).
    ///
    /// A last read *inside* a branch or a loop resolves to that branch or loop
    /// STATEMENT, so the drop lands at the join and every path through it —
    /// taken, not-taken, `ret`, `jump` — releases through the one `finally`.
    /// That is §6.3's drop specialization with no runtime flag anywhere.
    ///
    /// A `ScopeTeardown::Captures` group shares one region, so the group's
    /// extent is the LAST of its members' — simultaneous discharge, in the
    /// reverse declaration order `capture_drop_nodes` already emits.
    ///
    /// **Regions nest.** The region lowers to a JS block, so every `const` a
    /// statement inside it declares dies at its brace: the region is widened
    /// until it covers the last read of every name declared within it (a
    /// fixpoint — widening admits more declarations, which may widen again).
    /// Without that the emitted program reads a name out of scope, which is how
    /// this was found (`owner.enter(…)`'s result, read after the owner's drop
    /// point). The widening question is deliberately SYNTACTIC — see
    /// `liveness::LastUse::syntactic_extent`: block scope is about where a name
    /// may be written down, not about when a value may be destroyed.
    fn teardown_extent(
        &self,
        teardown: &ScopeTeardown,
        statements: &[Id],
        declaration: usize,
        end: usize,
    ) -> usize {
        let bindings: &[Id] = match teardown {
            ScopeTeardown::None => return end,
            ScopeTeardown::Binding(binding) => std::slice::from_ref(binding),
            ScopeTeardown::Captures(captures) => captures.as_slice(),
        };
        teardown::region_end(self.program, bindings, statements, declaration + 1, end)
    }

    /// Emit a loop body's nodes (statements + discarded tail), with per-resource
    /// `try`/`finally` teardown when it owns resource locals (destruction.md §7)
    /// so they drop each iteration and `jump break`/`continue` leave through the
    /// finally; a resource-free body emits exactly as before.
    fn walk_loop_body_nodes(&mut self, statements: &[Id], tail: Id) -> Vec<js::Node<'src>> {
        if self.scope_needs_drops(statements) {
            self.walk_scope_body(
                statements,
                0,
                statements.len(),
                Some((tail, TailDisposition::Discard)),
            )
        } else {
            let mark = self.pending_temporaries.len();
            let mut body = self.walk_list(statements);
            match self.program.entity_map.get(&tail) {
                Some(Expr::Void) | None => {}
                Some(_) => {
                    if let Some(node) = self.walk_entity(tail, &mut body)
                        && !matches!(node, js::Node::Void)
                    {
                        self.mark_tail(tail, &mut body);
                        body.push(node);
                    }
                }
            }
            self.seal_pending_temporaries(mark, &mut body);
            body
        }
    }

    /// Emit an `if`/`match` arm body (statements + value tail), with per-resource
    /// `try`/`finally` teardown when it owns resource locals (destruction.md §7).
    /// A value-producing arm assigns its result to the shared result temp inside
    /// the drop scope (so teardown precedes the branch value); a resource-free arm
    /// emits exactly as before.
    fn walk_branch_body(
        &mut self,
        statements: &[Id],
        tail: Id,
        result_name: &mut Option<String>,
    ) -> Vec<js::Node<'src>> {
        let has_value = !matches!(self.program.entity_map.get(&tail), None | Some(Expr::Void));
        if self.scope_needs_drops(statements) {
            if has_value {
                let name = result_name
                    .get_or_insert_with(|| self.ng.next_name())
                    .clone();
                self.walk_scope_body(
                    statements,
                    0,
                    statements.len(),
                    Some((tail, TailDisposition::ResultOrDivergence(name))),
                )
            } else {
                self.walk_scope_body(
                    statements,
                    0,
                    statements.len(),
                    Some((tail, TailDisposition::Discard)),
                )
            }
        } else {
            let mark = self.pending_temporaries.len();
            let mut body = self.walk_list(statements);
            if has_value {
                let value = self.walk_entity(tail, &mut body);
                // The result temp is named whether or not the tail yields one, so
                // the sibling arms and every later temp keep their names.
                let name = result_name
                    .get_or_insert_with(|| self.ng.next_name())
                    .clone();
                // A tail that emitted itself and reported no value (a block that
                // LEAVES — B152) has nothing to assign; the arm already diverged.
                if let Some(value) = value {
                    self.mark_tail(tail, &mut body);
                    self.push_result_or_divergence(&name, value, &mut body);
                }
            }
            self.seal_pending_temporaries(mark, &mut body);
            body
        }
    }

    /// Emit a restructured scope's tail into `out` per its disposition — the same
    /// handling the un-restructured paths use, so a scope that ends up wrapping
    /// nothing stays byte-identical.
    fn emit_scope_tail(
        &mut self,
        tail: Id,
        disposition: TailDisposition,
        out: &mut Vec<js::Node<'src>>,
    ) {
        // A temporary in TAIL position closes around the `return` / assignment
        // the tail becomes, not before it: the value must be computed before any
        // teardown runs (P11), which is exactly what `finally` gives.
        let mark = self.pending_temporaries.len();
        let base = out.len();
        let emitted = self.emit_scope_tail_node(tail, disposition, out);
        if emitted {
            self.close_temporaries(mark, base, out);
        }
    }

    fn emit_scope_tail_node(
        &mut self,
        tail: Id,
        disposition: TailDisposition,
        out: &mut Vec<js::Node<'src>>,
    ) -> bool {
        let Some(node) = self.walk_entity(tail, out) else {
            return false;
        };
        if matches!(node, js::Node::Void) {
            return true;
        }
        self.mark_tail(tail, out);
        // A tail that already leaves the scope (`ret` / `jump`) is emitted as the
        // statement it is under EVERY disposition — returning or assigning one
        // is B152's unparseable `return return 1;` / `t = return 1;`.
        if node.is_divergent() {
            out.push(node);
            return true;
        }
        match disposition {
            TailDisposition::Return => out.push(js::Node::Return(Box::new(node))),
            TailDisposition::Discard => out.push(node),
            TailDisposition::AssignTo(name) => out.push(js::Node::Assignment(
                Box::new(js::Node::Local(name)),
                Box::new(node),
            )),
            TailDisposition::ResultOrDivergence(name) => {
                self.push_result_or_divergence(&name, node, out)
            }
        }
        true
    }

    /// The net under [`Self::close_temporaries`]: seal a freshly built BODY, so
    /// a lifted `const` can never outlive the list it was declared in.
    ///
    /// Every statement list closes its own temporaries as it goes; this catches
    /// the ones lifted out of a TAIL expression, where there is no next
    /// statement to close them at. Sealing at the body's start gives the
    /// longest correct region — the value is held until the body's own value
    /// has been produced, which is what a tail-position temporary needs (P11)
    /// and what the `finally` around a `return` already does.
    fn seal_pending_temporaries(&mut self, mark: usize, body: &mut Vec<js::Node<'src>>) {
        self.close_temporaries(mark, 0, body);
    }

    /// Split a statement's own declaration in two when a temporary's `try` is
    /// about to close over it: `const n = f(t)` becomes `let n;` before the
    /// region and `n = f(t)` inside it.
    ///
    /// Without this, `let size = File::open(p).stat().size` puts `size` inside
    /// the block that destroys the handle and every later read of it is a
    /// `ReferenceError`. The declaration goes to the START of the statement's
    /// nodes — ahead of every lifted `const`, not just the innermost — so no
    /// enclosing region can swallow it either; the pending indices shift with
    /// it.
    fn hoist_declaration_out_of(
        &mut self,
        mark: usize,
        base: usize,
        block: &mut Vec<js::Node<'src>>,
    ) {
        let (name, value) = match block.last() {
            Some(js::Node::ConstVariable(variable) | js::Node::LetVariable(variable)) => {
                (variable.name.clone(), variable.value.clone())
            }
            _ => return,
        };
        block.pop();
        block.push(js::Node::Assignment(
            Box::new(js::Node::Local(name.clone())),
            value,
        ));
        block.insert(
            base,
            js::Node::LetVariable(js::Variable {
                name,
                value: Box::new(js::Node::Void),
            }),
        );
        for pending in &mut self.pending_temporaries[mark..] {
            pending.at += 1;
        }
    }

    /// The drop statement for a value of `type_id` (destruction.md §5/§7), or
    /// `None` when destruction is a no-op. A direct call to the type's `__drop`
    /// helper, which runs the impl's `drop` then destroys the fields.
    fn resource_drop_of(
        &mut self,
        type_id: TypeId,
        value: js::Node<'src>,
    ) -> Option<js::Node<'src>> {
        let helper = self.ensure_drop_helper(type_id)?;
        Some(js::Node::Call(
            Box::new(js::Node::Local(helper)),
            vec![value],
        ))
    }

    /// Whether an emitted expression can neither throw nor observe a
    /// destructor: a tree of literals and plain reads of already-declared
    /// locals. R2's overwrite drop may stay AHEAD of such a right-hand side
    /// (B151) — there is no window between the drop and the write for a throw
    /// to escape through, and nothing in the expression can read the value
    /// being destroyed — so both orders emit the same program and the shorter
    /// one is kept. Anything else (a call, a property read, an `await`) gets
    /// the temporary.
    fn node_is_inert(node: &js::Node<'src>) -> bool {
        match node {
            js::Node::Local(_)
            | js::Node::Number(_, _)
            | js::Node::String(_)
            | js::Node::Bool(_)
            | js::Node::Null
            | js::Node::Void => true,
            js::Node::Array(items) => items.iter().all(Self::node_is_inert),
            js::Node::Spread(inner) => Self::node_is_inert(inner),
            _ => false,
        }
    }

    /// The binding an expression NAMES, when it is a bare place: a local, a
    /// pattern capture, or a parameter (which reaches expression position as an
    /// `Expr::Local` of the parameter's id). `None` for a value expression,
    /// which owns no slot anyone else can read.
    fn place_binding_of(&self, expr_id: Id) -> Option<Id> {
        match self.program.entity_map.get(&expr_id) {
            Some(Expr::Local(binding) | Expr::Parameter(binding)) => Some(*binding),
            _ => None,
        }
    }

    /// Whether `binding`'s teardown is the GUARDED half of B150's pair: an
    /// explicit `drop(x)` reaches it, so the value may already be gone by the
    /// time the scope's `finally` runs. Every other binding keeps the bare,
    /// unconditional drop it always had, which is what keeps a program that
    /// never calls the sink byte-identical.
    fn slot_is_emptied_early(&self, binding: Id) -> bool {
        self.program.explicit_drop_bindings.contains(&binding)
            && self.program.dropped_bindings.contains(&binding)
    }

    /// The scope-end teardown statement for `binding`, reading `slot`.
    ///
    /// For an ordinary owner that is the bare destructor call. For a binding an
    /// explicit `drop(x)` may already have destroyed (B150) it is the same call
    /// under the emptiness test the sink's `slot = null` answers — the emitted
    /// discriminant test the enum drop glue already uses, applied to a whole
    /// slot rather than a payload. This is emission machinery, not a semantic
    /// drop flag: mR7 bans runtime flags for CONDITIONAL moves, and R7 rejects
    /// a conditional `drop(x)` outright, so the pair guards an UNCONDITIONAL
    /// early teardown against a path that never reached it.
    fn slot_drop_node(
        &mut self,
        binding: Id,
        type_id: TypeId,
        slot: js::Node<'src>,
    ) -> Option<js::Node<'src>> {
        let drop = self.resource_drop_of(type_id, slot.clone())?;
        if !self.slot_is_emptied_early(binding) {
            return Some(drop);
        }
        Some(js::Node::If(js::IfBranch::If(
            Box::new(js::Node::Binary(
                BinaryOp::NotEq,
                Box::new(slot),
                Box::new(js::Node::Null),
            )),
            vec![drop],
            None,
        )))
    }

    /// Emit (once) the per-type `__drop` helper for `type_id` and return its name,
    /// or `None` if the type destroys nothing. The helper runs the value's own
    /// `drop(&mut self)` first (so it cannot resurrect itself), then destroys each
    /// resource member in reverse order (destruction.md §5): struct/tuple/array
    /// slots directly, enum payloads under a tag test.
    fn ensure_drop_helper(&mut self, type_id: TypeId) -> Option<String> {
        let key = self.type_key(type_id);
        if let Some(existing) = self.drop_helpers.get(&key) {
            let existing = existing.clone();
            self.record_hit(|recorder| recorder.drops.get(&key).copied());
            return existing;
        }
        let Some(glue) = self.program.drop_glue.get(&type_id).cloned() else {
            self.drop_helpers.insert(key, None);
            return None;
        };
        if glue.drop_method.is_none() && glue.members.is_empty() {
            self.drop_helpers.insert(key, None);
            return None;
        }
        // Register the name BEFORE building the body, so a self-referential
        // resource (`struct Node { next: Option<Node> }`) terminates.
        let name = self.ng.next_name();
        self.drop_helpers.insert(key.clone(), Some(name.clone()));
        let emission = self.record_keyed(|recorder, id| {
            recorder.drops.insert(key, id);
        });
        let frame = self.record_enter();
        let value_name = self.ng.next_name();
        let value = || js::Node::Local(value_name.clone());
        let mut body: Vec<js::Node<'src>> = Vec::new();
        // 1. The value's own destructor, before its fields. The receiver is the
        //    only argument. LIMITATION (destruction.md §8 Turns): a `drop` body
        //    that requires an ambient context — writing a `Signal` threads the
        //    turn as a hidden context argument — needs that context forwarded
        //    here, which this generated helper does not do. Such a drop is
        //    unsupported in this slice; std's resource drops (Database close,
        //    OwnedNursery cancel) need no context, so nothing here hits it.
        if let Some(drop_method) = glue.drop_method {
            self.ensure_function_emitted(drop_method);
            body.push(js::Node::Call(
                Box::new(js::Node::Local(self.ng.name_for(drop_method))),
                vec![value()],
            ));
        }
        // 2. The resource members, in reverse declaration order.
        match &glue.members {
            crate::analyzer::DropMembers::Fields(fields) => {
                for (index, member_type) in fields.iter().rev() {
                    let slot = js::Node::PropertyIndex(
                        Box::new(value()),
                        Box::new(js::Node::Number(index.to_string(), None)),
                    );
                    if let Some(drop) = self.resource_drop_of(*member_type, slot) {
                        body.push(drop);
                    }
                }
            }
            crate::analyzer::DropMembers::Variants(variants) => {
                for (variant_index, slots) in variants {
                    let mut arm: Vec<js::Node<'src>> = Vec::new();
                    for (slot, member_type) in slots.iter().rev() {
                        let payload = js::Node::PropertyIndex(
                            Box::new(value()),
                            Box::new(js::Node::Number(slot.to_string(), None)),
                        );
                        if let Some(drop) = self.resource_drop_of(*member_type, payload) {
                            arm.push(drop);
                        }
                    }
                    if !arm.is_empty() {
                        let test = js::Node::Binary(
                            BinaryOp::Eq,
                            Box::new(js::Node::PropertyIndex(
                                Box::new(value()),
                                Box::new(js::Node::Number("0".to_string(), None)),
                            )),
                            Box::new(js::Node::Number(variant_index.to_string(), None)),
                        );
                        body.push(js::Node::If(js::IfBranch::If(Box::new(test), arm, None)));
                    }
                }
            }
        }
        self.monomorphized.push(js::Node::Function(js::Function {
            name: name.clone(),
            parameters: vec![js::Parameter { name: value_name }],
            body,
            is_async: false,
            origin: None,
        }));
        self.record_landed(emission);
        self.record_leave(frame, emission);
        Some(name)
    }

    /// The generic binding to monomorphize a call's callee with, drawn from
    /// whichever channel carries it — so the transformer reads a call's binding in
    /// one place and emits through the one [`Self::emit_instance`] path. In
    /// precedence order: a free generic call's positional type arguments
    /// (`id<i32>` -> `{T: i32}`); the receiver / own-generic substitution the
    /// analyzer recorded for a method or operator (`xs.sum()` on `List<i32>`); or,
    /// for a generic call nested in a monomorphized body whose arguments come only
    /// from the enclosing instantiation, the inherited slice of the active
    /// substitution. `None` means the callee is non-generic (or nothing binds it),
    /// so it is emitted as a plain function.
    ///
    /// B192: the written list is a PREFIX, not the whole binding. It binds the
    /// parameters it reaches and NOTHING about the ones it does not — those are
    /// inference's, exactly as they are when nothing is written at all. So the
    /// three channels are MERGED rather than raced: the written prefix is laid
    /// over the recorded substitution instead of replacing it. Racing them left
    /// every unwritten parameter abstract in the emitted instance, where a call
    /// through its bound resolved to the trait's bodyless requirement — an
    /// internal error at emission for a program the analyzer had fully typed.
    /// (The analyzer seeds its own context with the same written arguments, so
    /// the two agree wherever both speak; the overlay states the precedence
    /// rather than relying on that.)
    fn call_substitution(
        &self,
        call_id: Id,
        target_id: Id,
        generic_argument_ids: &[TypeId],
    ) -> Option<HashMap<TypeId, TypeId>> {
        let function = self.program.functions.get(&target_id);
        let is_generic = function.is_some_and(|f| !f.generic_parameter_constraint_ids.is_empty());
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
        (!substitution.is_empty()).then_some(substitution)
    }

    /// Emits (or reuses) a monomorphized instance of `function_id` specialized by
    /// `substitution` (generic constraint id -> concrete type). This is the single
    /// monomorphization path for *every* generic instantiation — free function,
    /// impl/trait method, operator, nested call — so a binding flows through one
    /// place regardless of how it was recorded. Keyed by (function, bound types)
    /// so each instantiation is emitted once. While walking the body,
    /// `current_substitution` is the binding, so `T::default()` and `T`-typed
    /// values resolve concretely.
    fn emit_instance(&mut self, function_id: Id, substitution: &HashMap<TypeId, TypeId>) -> String {
        self.emit_instance_with_bits(function_id, substitution, &[])
    }

    /// Emits one monomorphized instance: a type substitution plus the
    /// adapted-asyncness bits (async-polymorphism.md A.1 — which closure
    /// parameters are async in this instance). The bits join the memo key,
    /// so `map` over a sync closure and over an async one are distinct
    /// emissions; they are independent of the type substitution.
    fn emit_instance_with_bits(
        &mut self,
        function_id: Id,
        substitution: &HashMap<TypeId, TypeId>,
        bits: &[Id],
    ) -> String {
        // Resolve each bound type under the active substitution (so a nested
        // instantiation composes) and order by constraint id for a stable key.
        let mut entries: Vec<(TypeId, TypeId)> = substitution
            .iter()
            .map(|(constraint_id, type_id)| {
                (*constraint_id, self.resolve_binding_type_id(*type_id))
            })
            .collect();
        entries.sort_by_key(|(constraint_id, _)| constraint_id.0);
        let key = (
            function_id,
            entries
                .iter()
                .map(|(_, type_id)| self.type_key(*type_id))
                .collect::<Vec<_>>(),
            bits.to_vec(),
        );
        if let Some(name) = self.instances.get(&key) {
            let name = name.clone();
            self.record_hit(|recorder| recorder.instances.get(&key).copied());
            return name;
        }
        // COMPOSE with the substitution in force, rather than replacing it
        // (B244). `resolve_type_id` grounds a bound type only when it is a bare
        // `Generic`; a bound type that is CONSTRUCTOR-HEADED with a generic
        // inside — `Option<T>`, the element `List<Option<T>>`'s own conditional
        // impl binds — cannot be grounded here at all, because the transformer
        // reads an immutable `Program` and there is no `Option<i32>` to mint.
        // Replacing the outer bindings therefore stranded that inner `T`: the
        // nested dispatch bound it to a parameter with nothing behind it, and
        // the innermost call fell through to the trait's bodyless requirement
        // (the never-silent `internal:` error). Keeping the outer entries the
        // inner ones do not shadow leaves the chain walkable — `resolve_type_id`
        // already follows a binding to a binding — so `T` still reaches `i32`
        // however many constructors sit between them. Inner wins on a collision;
        // constraint ids are per-declaration, so the two sets are otherwise
        // disjoint.
        let mut substitution: HashMap<TypeId, TypeId> = self.current_substitution.clone();
        substitution.extend(entries);
        // The composition's high-water mark, which is what a deep chain costs
        // (tracker N62). Recorded here rather than at the install below because
        // this is the map that was BUILT — the install moves it.
        SUBSTITUTION_PEAK.with(|peak| peak.set(peak.get().max(substitution.len())));
        // One entry per distinct instance KEY (see [`INSTANCE_LOG`]): the memo
        // hit above returned, so reaching here is a mint.
        if let Some(function) = self.program.functions.get(&function_id) {
            let logged = function.name.to_string();
            INSTANCE_LOG.with(|log| log.borrow_mut().push(logged));
        }
        let source_name = self
            .program
            .functions
            .get(&function_id)
            .map(|function| function.name);
        let name = self.ng.instance_name(source_name);
        self.instances.insert(key.clone(), name.clone());
        if let Some(function) = self.program.functions.get(&function_id) {
            let emission = self.record_keyed(|recorder, id| {
                recorder.instances.insert(key.clone(), id);
            });
            let saved = std::mem::replace(&mut self.current_substitution, substitution);
            let saved_instance = self.enter_instance(function_id, bits.to_vec());
            let frame = self.record_enter();
            let landed_before = self.monomorphized.len();
            let js_function = self.function_with_name(function, name.clone());
            self.restore_instance(saved_instance);
            self.current_substitution = saved;
            let shared = self.push_or_share(
                SharedBodySubject::Instance(function_id),
                &name,
                js_function,
                emission,
                landed_before,
            );
            self.record_leave(frame, emission);
            if let Some(shared) = shared {
                // The minted name is never declared: it must not stay among
                // the renameable names, where an undeclared one is RESERVED
                // and would push every later `name` to `name2` (E259).
                self.ng.forget_instance_name(&name);
                return self.take_shared_body(key, shared);
            }
        }
        name
    }

    /// Redirects a keyed emission at the body it turned out to duplicate
    /// (backlog M16): the memo answers with the surviving name from here on,
    /// and the const pass's site accounting asks for the surviving emission
    /// rather than the one that was never pushed.
    ///
    /// Called after `record_leave`, so the requirement lands on the frame that
    /// ASKED for this instance — which is the frame that will call the shared
    /// name and therefore the one that must carry the body into its program.
    fn take_shared_body(&mut self, key: (Id, Vec<String>, Vec<Id>), shared: SharedBody) -> String {
        self.instances.insert(key.clone(), shared.name.clone());
        if let Some(recorder) = self.recorder.as_mut()
            && let Some(emission) = shared.emission
        {
            recorder.instances.insert(key, emission);
        }
        self.record_require(shared.emission);
        shared.name
    }

    /// Swap in the adapted-instance context for a body about to be emitted;
    /// returns the previous context for `restore_instance`. Also tracks the
    /// function's source name as the spawn origin for `__task` calls.
    fn enter_instance(&mut self, function_id: Id, bits: Vec<Id>) -> SavedInstance<'src> {
        let info = self
            .program
            .adapted_instances
            .get(&(function_id, bits.clone()))
            .cloned();
        let origin = self
            .program
            .functions
            .get(&function_id)
            .map(|function| function.name);
        // B318 S4 §3.5: the DECLARING file, taken from the function entity
        // itself, so an instantiation reached from anywhere resolves under the
        // set the body was written against.
        let file = self.program.admitting_file(function_id);
        SavedInstance {
            adapted: std::mem::replace(&mut self.current_adapted, bits),
            instance: std::mem::replace(&mut self.current_instance, info),
            origin: std::mem::replace(&mut self.current_origin, origin),
            admitting_file: std::mem::replace(&mut self.current_admitting_file, file),
        }
    }

    fn restore_instance(&mut self, saved: SavedInstance<'src>) {
        self.current_adapted = saved.adapted;
        self.current_instance = saved.instance;
        self.current_origin = saved.origin;
        self.current_admitting_file = saved.admitting_file;
    }

    /// The bindings the active substitution provides for the generics a callee's
    /// signature mentions — used to specialize a generic call whose type
    /// arguments come only from the enclosing monomorphization (so the analysis
    /// recorded no substitution of its own). Empty when nothing applies, so the
    /// caller falls back to a plain (generic) emission.
    fn inherited_substitution(&self, target_id: Id) -> HashMap<TypeId, TypeId> {
        if self.current_substitution.is_empty() {
            return HashMap::default();
        }
        crate::mono::signature_generics(self.program, target_id)
            .into_iter()
            .filter_map(|constraint_id| {
                self.current_substitution
                    .get(&constraint_id)
                    .map(|type_id| (constraint_id, *type_id))
            })
            .collect()
    }

    /// Resolves a type id to its concrete form under the active substitution,
    /// following generic parameters to the type they're currently bound to.
    /// The resolved type id of an expression, used for tuple flat-layout
    /// decisions. Falls back through a binding reference to the binding's type
    /// (a bare `Expr::Local`/`Parameter` use carries no type on its own id).
    ///
    /// B328: an `Expr::Local` naming a PARAMETER answers too. A reference to a
    /// parameter is spelled `Expr::Local(parameter_id)` — `Expr::Parameter` is
    /// the DECLARATION — so `variables.get` alone missed every one of them, and
    /// this read `None` for a form the program writes constantly. It was
    /// harmless only by accident: the tuple decision consults
    /// `tuple_element_types` second (B310) and that entry covers every element
    /// form, and `drop_argument_type_id` carried a private copy of this arm.
    /// Neither is a reason for the general answer to be wrong, and the next
    /// consumer to read a parameter's type through here would not have had one.
    fn expr_type_id(&self, expr_id: Id) -> Option<TypeId> {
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
                }),
            Expr::Parameter(binding) => self.program.parameters.get(binding).map(|p| p.type_id),
            _ => None,
        }
    }

    /// The type of a `drop(x)` argument, for the early-teardown rewrite. Like
    /// `expr_type_id`, plus a VALUE argument — a call result, which stores no
    /// type on its own id and names no binding — resolved through the
    /// analyzer's B68 recording (`drop_sink_value_types`, affine-moves.md
    /// §9.4).
    ///
    /// The parameter arm that used to live here is `expr_type_id`'s now (B328):
    /// a plain `drop(param)` reading as untyped and no-opping — which leaks the
    /// parameter — was this function's own bug report about the general one.
    fn drop_argument_type_id(&self, expr_id: Id) -> Option<TypeId> {
        self.expr_type_id(expr_id)
            .or_else(|| self.program.drop_sink_value_types.get(&expr_id).copied())
    }

    /// Whether an expression's (monomorphized) type is a tuple — its value is a
    /// flat array whose slots splice into a constructed tuple. A tuple literal is
    /// recognized structurally (its own id carries no stored type); anything else
    /// is decided by its resolved type.
    ///
    /// B70 (variadic-generics.md §T.8): the general cache answers only for the
    /// forms that *store* a type. An element written as a call, an `if`, a
    /// block, an `await`, a method call, a `*view` or a plain parameter is typed
    /// on demand and stored nowhere, so this read came back silent and the
    /// element nested instead of splicing — flat storage broken, every read past
    /// it `undefined`. `tuple_element_types` is the type the tuple rule computed
    /// for that very element and it covers every form; it is consulted second so
    /// an expression that already answered keeps its answer byte for byte.
    ///
    /// The element entry is RESOLVED, like the general one (B310). It used to be
    /// read as written, because the analyzer baked a `.n` read's flat offset
    /// into the AST from `tuple_flat_width`, which counts a still-generic
    /// element as one slot — so splicing one here moved every offset past it.
    /// Emission now recomputes those offsets from the analyzer's recorded path
    /// under the instance's substitution (`tuple_index_slot`), so both halves
    /// read the SAME layout: the instantiated one, which is also the layout the
    /// concrete caller builds and reads. Boxing a `(K, V)` inside `HashMap::insert`
    /// and reslicing it flat at `entries()` was the miscompile.
    fn is_tuple_typed(&self, expr_id: Id) -> bool {
        if matches!(self.program.entity_map.get(&expr_id), Some(Expr::Tuple(_))) {
            return true;
        }
        if let Some(type_id) = self.expr_type_id(expr_id) {
            return self
                .program
                .type_id_to_type_map
                .get(&self.resolve_type_id(type_id))
                .is_some_and(|type_| matches!(type_, Type::Tuple(_, _)));
        }
        self.program
            .tuple_element_types
            .get(&expr_id)
            .and_then(|type_id| {
                self.program
                    .type_id_to_type_map
                    .get(&self.resolve_type_id(*type_id))
            })
            .is_some_and(|type_| matches!(type_, Type::Tuple(_, _)))
    }

    /// Whether a `for x in ...` loop's iterable is the built-in `HashSet` — a vilan
    /// struct wrapping a `NativeMap` (I1). Its elements are the backing map's
    /// stored originals, so such a loop iterates `set[0].values()`.
    ///
    /// Keyed by the LOOP, not by the iterable expression: the analyzer recorded
    /// the type it inferred there (`for_each_iterable_types`), which is the only
    /// total answer. Re-deriving it here from the iterable's own expr id was
    /// what B85 was — silent for every form that stores no type of its own, so
    /// `for x in self` inside `HashSet`'s own impl, `for x in make_set()` and `for
    /// x in *view` all walked the struct's one-element field array instead.
    fn for_each_iterates_a_set(&self, for_each_id: Id) -> bool {
        self.program
            .for_each_iterable_types
            .get(&for_each_id)
            .map(|type_id| self.resolve_type_id(*type_id))
            .and_then(|type_id| self.program.type_id_to_type_map.get(&type_id))
            .is_some_and(|type_| match type_ {
                Type::Struct(id, _) => self
                    .program
                    .structs
                    .get(id)
                    .is_some_and(|struct_| struct_.name == "HashSet"),
                _ => false,
            })
    }

    /// [`Self::resolve_type_id`] for a type a call BINDS a callee's parameter
    /// to. Inside a trait default's instance the receiver's `Self` is typed as
    /// the bare trait (`Obs<T>`), the one place a trait type is a value's type;
    /// a call that hands `self` on (`observe_flow(self)`, B510) binds its `F`
    /// to that trait type, and the callee's `flow.start()` then dispatched on
    /// a type no impl provides — the trait's bodyless requirement, the
    /// never-silent internal error. The default's instance knows what `Self`
    /// is (`current_self_type`), and that is what the binding means.
    fn resolve_binding_type_id(&self, type_id: TypeId) -> TypeId {
        let resolved = self.resolve_type_id(type_id);
        match (
            self.program.type_id_to_type_map.get(&resolved),
            self.current_self_type,
        ) {
            (Some(Type::Trait(..)), Some(self_type)) => self_type,
            _ => resolved,
        }
    }

    /// The number an array length id holds in the instance being emitted
    /// (a length parameter reads through `current_substitution`).
    fn array_length(&self, length: TypeId) -> Option<usize> {
        self.program
            .type_id_to_type_map
            .array_length(self.resolve_type_id(length))
    }

    /// [`Self::array_length`], for a fold that has no JS fallback: an
    /// unresolved length is recorded against `expr_id` (the never-silent
    /// `unresolved_array_lengths`) and `0` stands in.
    fn array_length_or_report(&mut self, length: TypeId, expr_id: Id) -> usize {
        self.array_length(length).unwrap_or_else(|| {
            self.unresolved_array_lengths.push(expr_id);
            0
        })
    }

    fn resolve_type_id(&self, type_id: TypeId) -> TypeId {
        let Some(_guard) = crate::util::RecursionGuard::enter() else {
            return type_id;
        };
        match self.program.type_id_to_type_map.get(&type_id) {
            Some(Type::Generic(constraint_id)) => {
                match self.current_substitution.get(constraint_id) {
                    // Guard a self-mapping (`T -> T`): the substitution binds the
                    // generic to itself (which reconciling an impl's own parameter
                    // records), so following it would loop forever — leave it abstract.
                    Some(bound)
                        if !matches!(
                            self.program.type_id_to_type_map.get(bound),
                            Some(Type::Generic(c)) if c == constraint_id
                        ) =>
                    {
                        self.resolve_type_id(*bound)
                    }
                    _ => type_id,
                }
            }
            _ => type_id,
        }
    }

    /// A type whose `==`/`!=` compares by value in native JS — the scalar
    /// primitives (`i32`/…/`str`), `bool`, and BACKED enums, all lowered to JS
    /// numbers/strings/booleans. A generic `==` monomorphized to one of these
    /// stays native rather than dispatching to a `PartialEq` impl (which for a
    /// primitive is native `===` anyway), keeping codegen identical to a direct `==`.
    ///
    /// A string-backed enum qualifies for exactly the reason `str` itself does,
    /// listed two lines up: both sides are JS string primitives (§3.5).
    fn compares_natively(&self, type_id: TypeId) -> bool {
        match self.program.type_id_to_type_map.get(&type_id) {
            Some(Type::Struct(id, _)) => self.program.structs.get(id).is_some_and(|struct_| {
                matches!(struct_.name, "i32" | "u32" | "f64" | "BigInt" | "str")
            }),
            Some(Type::Enum(id, _)) => {
                enum_lowers_to_js_primitive(*id, self.program.bool_enum_id, &self.program.enums)
            }
            _ => false,
        }
    }

    /// Whether the operator method at this site must be EMITTED AS AN
    /// INSTANCE against `substitution`, or may share the generic emission
    /// (B135). A non-native binding always specializes — the body's element
    /// comparisons must dispatch to the bound type's own impls. An all-native
    /// binding shares the generic emission (its operators on `T` lower to
    /// native JS — the std `Option`/`Result`/`List` idiom, and the shape the
    /// corpus goldens pin) UNLESS the body transitively contains a call that
    /// needs the substitution to resolve at all — an explicit `.eq()` on a
    /// `T`-typed value, which absent a substitution falls through to the
    /// trait's bodyless requirement and trips the never-silent check.
    fn operator_instance_required(
        &mut self,
        method_id: Id,
        substitution: &HashMap<TypeId, TypeId>,
    ) -> bool {
        for &bound in substitution.values() {
            let resolved = self.resolve_type_id(bound);
            if !self.compares_natively(resolved) {
                return true;
            }
        }
        self.reaches_bare_requirement(method_id)
    }

    /// Whether `function_id`'s body — transitively, through the calls and
    /// lexical closures the program's call graph records — contains a
    /// dispatch that, emitted WITHOUT a substitution, falls through to a
    /// BODYLESS trait requirement (`assemble`'s never-silent ICE, B135).
    /// The walk follows resolved calls into their bodies, descends into
    /// every lexical closure (a hidden `.eq()` in a closure invoked through
    /// a variable still counts — its call edge is `Indirect`), treats a
    /// dispatch falling back to a trait DEFAULT body as a walk into that
    /// body, and stops at externs and variant constructors. Operator uses of
    /// `T` contribute nothing here — a binary expression records no call
    /// edge, which is exactly what lets an operator-only body keep the
    /// generic emission. Memoized per queried root; the per-query visited
    /// set keeps cycles finite without poisoning other roots' answers.
    fn reaches_bare_requirement(&mut self, function_id: Id) -> bool {
        if let Some(&known) = self.bare_requirement_memo.get(&function_id) {
            return known;
        }
        let program = self.program;
        let graph = program.call_graph();
        let mut visited: HashSet<Id> = HashSet::default();
        let mut stack = vec![function_id];
        let mut reaches = false;
        'walk: while let Some(node) = stack.pop() {
            if !visited.insert(node) {
                continue;
            }
            if let Some(children) = graph.closure_children_of(node) {
                stack.extend(children.iter().copied());
            }
            for call in graph.calls_of(node) {
                match call.target {
                    CallTarget::Function(callee) | CallTarget::Closure(callee) => {
                        stack.push(callee);
                    }
                    CallTarget::External(_) | CallTarget::Variant(_) => {}
                    // A call through a function/closure VALUE resolves to
                    // whatever the value holds — never to a requirement.
                    CallTarget::Indirect(IndirectReason::Value) => {}
                    CallTarget::Indirect(
                        IndirectReason::GenericMember | IndirectReason::TraitDispatch,
                    ) => {
                        let Some(fallback) = self.dispatch_fallback(call.call_id) else {
                            continue;
                        };
                        if program
                            .functions
                            .get(&fallback)
                            .is_some_and(|function| !function.has_body)
                        {
                            reaches = true;
                            break 'walk;
                        }
                        stack.push(fallback);
                    }
                }
            }
        }
        self.bare_requirement_memo.insert(function_id, reaches);
        reaches
    }

    /// The function a dispatch-carrying call site emits when NO substitution
    /// resolves it: a `for` loop's recorded `next`, or the `Expr::Local`
    /// target its subject names — for `x.eq(y)` on a `T`-bounded receiver,
    /// the trait's requirement itself.
    fn dispatch_fallback(&self, call_id: Id) -> Option<Id> {
        if let Some(&next_id) = self.program.for_each_next.get(&call_id) {
            return Some(next_id);
        }
        let function_call = self.program.function_calls.get(&call_id)?;
        match self.program.entity_map.get(&function_call.subject_id) {
            Some(Expr::Local(target_id)) => Some(*target_id),
            _ => None,
        }
    }

    /// A stable key identifying a concrete type, used to deduplicate instances.
    ///
    /// STRUCTURAL, not id-keyed (B95). The obvious spelling — `format!("{:?}",
    /// type_)` — looks structural and is not: every nominal `Type` carries its
    /// arguments as raw [`TypeId`]s, so `Struct(list, [TypeId(42)])` and
    /// `Struct(list, [TypeId(99)])` key differently even when 42 and 99 both
    /// denote `i32`. Type ids are minted in inference order, so the same program
    /// can mint two ids for one type merely because an argument was re-inferred
    /// earlier — and the instance memo would then emit the SAME body twice under
    /// two names (a duplicate `Signal::new` was observed that way). Spelling the
    /// whole shape out makes the key depend on what the type IS.
    ///
    /// The recursion is strictly coarsening: equal `Debug` output implies equal
    /// `Type` values implies an equal structural key, so this can only ever MERGE
    /// what the old key separated — never split.
    ///
    /// Two positions stay id-keyed, deliberately: a `Generic` binder (distinct
    /// binders are distinct abstract types — following the id would be a lookup
    /// into itself) and a type id absent from the map (nothing to spell).
    fn type_key(&self, type_id: TypeId) -> String {
        let mut key = String::new();
        self.write_type_key(type_id, &mut key);
        key
    }

    /// Appends [`Self::type_key`]'s spelling of `type_id` to `out`. Every arm
    /// opens with a distinct sigil and closes its argument list, so the encoding
    /// stays injective over shapes.
    fn write_type_key(&self, type_id: TypeId, out: &mut String) {
        use std::fmt::Write;
        // Guards a type-argument cycle; the depth is shared with the rest of the
        // compiler's recursive walks, and reaching it means the key is truncated
        // (still sound — a truncated key only merges further).
        let Some(_guard) = crate::util::RecursionGuard::enter() else {
            out.push_str("...");
            return;
        };
        let Some(type_) = self.program.type_id_to_type_map.get(&type_id) else {
            let _ = write!(out, "?{}", type_id.0);
            return;
        };
        match type_ {
            Type::Struct(id, arguments) => {
                let _ = write!(out, "S{}", id.0);
                self.write_type_key_arguments(arguments, out);
            }
            Type::Enum(id, arguments) => {
                let _ = write!(out, "E{}", id.0);
                self.write_type_key_arguments(arguments, out);
            }
            Type::Trait(id, arguments) => {
                let _ = write!(out, "T{}", id.0);
                self.write_type_key_arguments(arguments, out);
            }
            // B437: an object's key is its trait APPLICATION, spelled
            // structurally like every nominal above — the `Debug` fallthrough
            // carried its arguments as raw ids, so two `dyn Read<i32>`
            // positions minted from different ids keyed apart.
            Type::Dyn(id, arguments) => {
                let _ = write!(out, "D{}", id.0);
                self.write_type_key_arguments(arguments, out);
            }
            Type::Tuple(elements, _) => {
                out.push_str("Tup");
                self.write_type_key_arguments(elements, out);
            }
            // B309: the clause is NOT part of the monomorphization key — by
            // the time the transformer runs, `context::thread_contexts` has
            // already rewritten every threading site into ordinary parameters
            // and arguments, so two instantiations differing only in a clause
            // emit the same code.
            Type::Closure(parameters, return_type_id, _, _) => {
                out.push_str("Fn");
                self.write_type_key_arguments(parameters, out);
                out.push_str("->");
                self.write_type_key(*return_type_id, out);
            }
            // The length keys through the same walk as the element, so a
            // length parameter the substitution binds writes the number it
            // stands for and `Arr[i32;3]` stays the spelling of every
            // `[i32; 3]` (array-lengths.md §8.1).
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
            Type::Mapped(binder_id, source_type_id, template_type_id) => {
                let _ = write!(out, "Map(G{},", binder_id.0);
                self.write_type_key(*source_type_id, out);
                out.push(',');
                self.write_type_key(*template_type_id, out);
                out.push(')');
            }
            Type::Generic(constraint_id) => {
                // A generic the active substitution binds spells as what it
                // STANDS FOR (B244). The top-level bound types are resolved
                // before they reach here, but a generic NESTED inside a bound
                // type is not — and spelling `List<Option<T>>`'s element as
                // `G(T)` gave every instantiation of the outer function the
                // same instance key, merging `Option<i32>` with `Option<str>`.
                // Following the binding is the same walk `resolve_type_id`
                // performs and stops at an unbound (or self-bound) parameter,
                // which stays id-keyed as before.
                let resolved = self.resolve_type_id(type_id);
                if resolved != type_id {
                    self.write_type_key(resolved, out);
                    return;
                }
                let _ = write!(out, "G{}", constraint_id.0);
            }
            // No nested type ids to spell — `Any`, `Never`, `Function(Id)`,
            // `Module(Id)`, `Unknown`, `Unresolved`, `Void`. The `#` keeps their
            // `Debug` spelling from colliding with an arm above.
            other => {
                let _ = write!(out, "#{other:?}");
            }
        }
    }

    fn write_type_key_arguments(&self, arguments: &[TypeId], out: &mut String) {
        out.push('(');
        for (index, argument) in arguments.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            self.write_type_key(*argument, out);
        }
        out.push(')');
    }

    /// Finds the function implementing `member` for a concrete type, searching
    /// the implementations whose subject matches that type.
    /// Resolves `member` on a concrete type to its impl method, returning the
    /// member id *and the impl's subject* (in the impl's own generic terms, e.g.
    /// `List<Generic(T)>`) so the caller can bind the impl's generics from the
    /// concrete type's arguments.
    fn resolve_member_on_type(&self, type_id: TypeId, member: &str) -> Option<(Id, TypeId)> {
        // Nominal receivers, and the two STRUCTURAL shapes a user may write an
        // impl for — a tuple and an array (the check below is on the receiver's
        // type; impl subjects of every shape, blankets included, are admitted
        // past it by select_member). A re-dispatch with no trait to steer by
        // is the fallback path, so the receiver set is widened only where a
        // bound asks — and B210 asked for tuples, B220 for arrays. A tuple or
        // an array is an impl subject like any other (spec §5.7), and once
        // method resolution admits one as a receiver, a call inside a trait
        // DEFAULT specialized for it has to find the impl that provides it:
        // `impl (i32, i32) with Tagged` reached the default `label`, whose body
        // calls `self.tag()`, and this guard sent that inner call past the impl
        // to the trait's bodyless requirement — which the emitter's never-silent
        // check caught rather than shipping an empty function. `impl [i32; 2]
        // with PartialOrd` had the identical shape one level up, through the
        // inherited `lt` that `a < b` dispatches to.
        if !matches!(
            self.program.type_id_to_type_map.get(&type_id),
            Some(Type::Struct(..) | Type::Enum(..) | Type::Tuple(..) | Type::Array(..))
        ) {
            return None;
        }
        let selected = self.select_member_here(type_id, member, None)?;
        Some((selected.member_id, selected.impl_subject))
    }

    /// [`impl_select::select_member`] under the file the emitting body was
    /// DECLARED in (B318 S4, `visibility.md` §3.5), recording an ADMISSION MISS
    /// when the same lookup succeeds with no file scope.
    ///
    /// The re-ask costs a second selection ONLY on the failing path, and only
    /// while some file in the program restricts something — a lookup that found
    /// its member never asks, and a program with no `only` and no selector has
    /// `current_admitting_file` at `None` and never reaches the branch. What it
    /// buys is the difference between "internal: … please report this program"
    /// and a refusal naming the import that caused it.
    fn select_member_here(
        &self,
        type_id: TypeId,
        member: &str,
        wanted: Option<impl_select::WantedTrait>,
    ) -> Option<impl_select::SelectedMember> {
        let selected = impl_select::select_member(
            self.program,
            self.current_admitting_file,
            type_id,
            member,
            wanted,
        );
        if selected.is_some() {
            return selected;
        }
        let importer = self.current_admitting_file?;
        if self.admission_miss.borrow().is_some() {
            return None;
        }
        let unscoped = impl_select::select_member(self.program, None, type_id, member, wanted)?;
        let declared_in = self
            .program
            .implementations
            .iter()
            .find(|implementation| {
                implementation
                    .declarations
                    .values()
                    .any(|id| *id == unscoped.member_id)
            })
            .map(|implementation| implementation.source)?;
        *self.admission_miss.borrow_mut() = Some(AdmissionMiss {
            member: member.to_string(),
            importer,
            importing_body: self.emitting_stack.last().copied(),
            declared_in,
        });
        None
    }
}

#[derive(Clone)]
struct Formatter {
    line_break: &'static str,
    indentation: &'static str,
    space: &'static str,
    array_surround: &'static str,
    // object_surround: &'static str,
    /// E257 S5: the source-map marks this printing wrote, one record per
    /// [`MARK`] character and in TEXTUAL order — `Some` only for the
    /// printing [`transform_with_source_map`] does. Every printer records a
    /// mark immediately before it renders what follows the mark, which is
    /// what keeps the records in the order the characters land in.
    marks: Option<std::cell::RefCell<Vec<SourceMark>>>,
}

impl Formatter {
    /// Builds the whitespace style from the two formatting options: `indent` gives
    /// line breaks + leading indentation, `spaces` gives inter-token padding. They
    /// are independent — `indent && !spaces` is multi-line but tight, for example.
    fn from_options(indent: bool, spaces: bool) -> Self {
        Self {
            line_break: if indent { "\n" } else { "" },
            indentation: if indent { "\t" } else { "" },
            space: if spaces { " " } else { "" },
            array_surround: if spaces { " " } else { "" },
            marks: None,
        }
    }

    /// This printer, recording source-map marks (E257 S5).
    fn with_marks(mut self) -> Self {
        self.marks = Some(std::cell::RefCell::new(Vec::new()));
        self
    }

    /// The marks recorded so far, leaving none behind.
    fn take_marks(&self) -> Vec<SourceMark> {
        self.marks
            .as_ref()
            .map(|marks| std::mem::take(&mut *marks.borrow_mut()))
            .unwrap_or_default()
    }

    /// Records one mark and answers the character that stands for it — or
    /// nothing, for a printer that records none.
    fn mark(&self, kind: MarkKind, id: Id) -> &'static str {
        match &self.marks {
            Some(marks) => {
                marks.borrow_mut().push(SourceMark { kind, id });
                MARK_TEXT
            }
            None => "",
        }
    }

    /// Renders a list's items, each statement mark carried onto the item
    /// after it rather than taking a place of its own. A mark is never a
    /// list's last item (`drop_bare_mark`), and one that were would print
    /// nothing and record nothing.
    fn marked_items(
        &self,
        list: &[js::Node],
        prefix: &str,
        mut render: impl FnMut(&js::Node) -> String,
    ) -> Vec<String> {
        let mut rendered = Vec::with_capacity(list.len());
        // The run of marks waiting for the item after them, as a range of
        // `list`: recorded only when that item is, so a mark with nothing
        // after it records nothing.
        let mut waiting = 0..0;
        for (index, node) in list.iter().enumerate() {
            if let js::Node::Mark(_) = node {
                if waiting.is_empty() {
                    waiting = index..index;
                }
                waiting.end = index + 1;
                continue;
            }
            // Recorded before the item renders (its own marks follow these
            // in the text), and the line built once, at its final size.
            for waiting_mark in &list[waiting.clone()] {
                if let js::Node::Mark(id) = waiting_mark {
                    self.mark(MarkKind::Statement, *id);
                }
            }
            let item = render(node);
            let mut text =
                String::with_capacity(prefix.len() + waiting.len() * MARK_TEXT.len() + item.len());
            text.push_str(prefix);
            for _ in waiting {
                text.push_str(MARK_TEXT);
            }
            waiting = 0..0;
            text.push_str(&item);
            rendered.push(text);
        }
        rendered
    }

    fn file(&self, list: &Vec<js::Node>) -> String {
        self.sequence(list, ";", 0)
    }

    /// The separator two adjacent output fragments need. Normally that is just
    /// `space`, but dropping the padding is only sound while it leaves the TOKEN
    /// STREAM alone, and at an operator junction it does not always: `3 - -(2)`
    /// printed tight is `3--(2)`, which JavaScript lexes as one postfix `--` and
    /// rejects. A pair of characters that would fuse into a longer token keeps a
    /// single space whatever the padding option says — the minimum separation,
    /// not the configured one.
    fn between(&self, left: &str, right: &str) -> &'static str {
        if !self.space.is_empty() {
            return self.space;
        }
        // A source-map mark is no character of the output: the fusing
        // question is asked of the characters on either side of it.
        match (
            left.chars().rev().find(|character| *character != MARK),
            right.chars().find(|character| *character != MARK),
        ) {
            // `+ +…` and `- -…` lex as the increment and decrement operators.
            (Some('+'), Some('+')) | (Some('-'), Some('-')) => " ",
            // `/ /…` opens a line comment and `/ *…` a block comment.
            (Some('/'), Some('/' | '*')) => " ",
            _ => "",
        }
    }

    /// Renders a sequence of statements, one per line, each indented to `level`.
    /// The per-statement indent lives here (not in `node`) so `node` can render a
    /// sub-expression inline — without a leading indent — while still passing the
    /// current `level` down, so a block nested inside an expression (a closure
    /// argument, a function-valued binding) indents to its true depth.
    fn sequence(&self, list: &[js::Node], terminator: &'static str, level: usize) -> String {
        let indent = self.indentation.repeat(level);
        // The marks' own printing only when this printer records them: every
        // other printing walks the list as it always did.
        if self.marks.is_none() {
            return list
                .iter()
                .map(|node| format!("{}{}", indent, self.node(node, terminator, level)))
                .collect::<Vec<_>>()
                .join(self.line_break);
        }
        self.marked_items(list, &indent, |node| self.node(node, terminator, level))
            .join(self.line_break)
    }

    /// A binary operator's JavaScript binding precedence (higher binds tighter),
    /// used to parenthesize operands. Note this is JS's C-style order — distinct
    /// from vilan's source precedence (bitwise binds tighter than comparison in
    /// vilan, looser in JS), which is exactly why emission must parenthesize by
    /// THIS table, not the parser's.
    fn js_binary_precedence(op: BinaryOp) -> u8 {
        match op {
            BinaryOp::Or => 0,
            BinaryOp::And => 1,
            // JS's C-style order: the bitwise ops bind LOOSER than comparison —
            // the opposite of vilan's source precedence, so a vilan
            // `(a & b) == c` tree emits with parentheses.
            BinaryOp::BitOr => 2,
            BinaryOp::BitXor => 3,
            BinaryOp::BitAnd => 4,
            BinaryOp::Eq | BinaryOp::NotEq => 5,
            BinaryOp::Lt | BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::GtEq => 6,
            BinaryOp::Shl | BinaryOp::Shr | BinaryOp::UShr => 7,
            BinaryOp::Add | BinaryOp::Sub => 8,
            BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => 9,
        }
    }

    /// Renders a binary node's operand, parenthesizing when its own binding is
    /// too loose to survive unwrapped: a nested binary whose precedence fails
    /// `keeps(child)`, or an assignment (which JS parses greedily as an
    /// expression). Atoms, calls, and property accesses bind tighter than any
    /// binary operator and pass through bare.
    fn operand(&self, node: &js::Node, level: usize, keeps: impl Fn(u8) -> bool) -> String {
        let rendered = self.node(node, "", level);
        let wrap = match node.unmarked() {
            js::Node::Binary(op, _, _) => !keeps(Self::js_binary_precedence(*op)),
            js::Node::Assignment(_, _) => true,
            _ => false,
        };
        if wrap {
            format!("({rendered})")
        } else {
            rendered
        }
    }

    /// Renders the SUBJECT of a postfix — a call's callee, a `.member`, an
    /// `[index]` — parenthesizing when the subject binds looser than the postfix
    /// does. Member access and call are JS's tightest-binding forms, so a
    /// subject that is not an atom, a literal or another postfix gets its
    /// operand stolen unless it is wrapped: `await (f()).x` parses as
    /// `await ((f()).x)`, reading the member off the PROMISE rather than the
    /// value, which is a silent wrong answer (B141).
    ///
    /// This is `operand`'s counterpart on the other side of the precedence
    /// question. `operand` asks whether a child survives unwrapped in
    /// BINARY-OPERAND position, where the danger is a child that binds too
    /// loosely to hold together; this asks whether it survives in
    /// POSTFIX-SUBJECT position, where the danger is the same but the threshold
    /// is the highest one JS has, so the test is a flat "is this a postfix or an
    /// atom" rather than a numeric comparison.
    fn postfix_subject(&self, node: &js::Node, level: usize) -> String {
        let rendered = self.node(node, "", level);
        let wrap = matches!(
            node.unmarked(),
            // `await` is a unary prefix: every postfix binds tighter than it.
            js::Node::Await(_)
                | js::Node::Unary(_, _)
                | js::Node::Binary(_, _, _)
                // JS parses an assignment greedily, as `operand` also notes.
                | js::Node::Assignment(_, _)
                // A closure called directly must be parenthesised: `(() => …)()`.
                | js::Node::Closure(_)
        );
        if wrap {
            format!("({rendered})")
        } else {
            rendered
        }
    }

    /// A call, `prefix` (a call mark, or nothing) ahead of it.
    fn call(
        &self,
        prefix: &str,
        subject: &js::Node,
        args: &[js::Node],
        terminator: &'static str,
        level: usize,
    ) -> String {
        let s_subject = self.postfix_subject(subject, level);
        let s_args = args
            .iter()
            .map(|x| self.node(x, "", level))
            .collect::<Vec<_>>()
            .join(format!(",{}", self.space).as_str());
        format!("{}{}({}){}", prefix, s_subject, s_args, terminator)
    }

    /// Renders one JavaScript node at block-nesting `level` (used to indent the
    /// bodies of any nested blocks). It emits no leading indent of its own — a
    /// statement's indent is added by `sequence`, an expression is rendered inline
    /// — and passes `level` down to its sub-expressions, so a block nested inside
    /// an expression indents to its true depth.
    fn node(&self, node: &js::Node, terminator: &'static str, level: usize) -> String {
        match node {
            js::Node::Void => format!("undefined{}", terminator),
            js::Node::Null => format!("null{}", terminator),
            js::Node::String(x) => format!("\"{}\"{}", x.escape_default(), terminator),
            js::Node::Number(whole, fraction) => format!(
                "{}{}{}",
                whole,
                fraction
                    .clone()
                    .map(|x| format!(".{x}"))
                    .unwrap_or("".to_string()),
                terminator
            ),
            js::Node::Bool(x) => format!("{}{}", x, terminator),
            js::Node::Array(items) => {
                let s_items = items
                    .iter()
                    .map(|x| self.node(x, "", level))
                    .collect::<Vec<_>>()
                    .join(format!(",{}", self.space).as_str());
                format!(
                    "[{}{}{}]{}",
                    self.array_surround, s_items, self.array_surround, terminator
                )
            }
            js::Node::Vtable(entries) => {
                let s_entries = entries
                    .iter()
                    .map(|(name, value)| {
                        format!("{}:{}{}", name, self.space, self.node(value, "", level))
                    })
                    .collect::<Vec<_>>()
                    .join(format!(",{}", self.space).as_str());
                format!("Object.create({{{}}}){}", s_entries, terminator)
            }
            // `(a, b, c)` (B224). Always parenthesized: the comma binds looser
            // than every operator, so an unwrapped sequence would be re-parsed
            // by whatever encloses it — and looser than assignment too, so an
            // assignment item keeps the parentheses `operand` gives it while
            // everything else passes through bare.
            js::Node::Sequence(items) => {
                // A sequence is a statement list run in expression position
                // (B224), so its items carry the statements' marks.
                let render = |item: &js::Node| self.operand(item, level, |_| true);
                let s_items = match &self.marks {
                    None => items.iter().map(render).collect::<Vec<_>>(),
                    Some(_) => self.marked_items(items, "", render),
                }
                .join(format!(",{}", self.space).as_str());
                format!("({}){}", s_items, terminator)
            }
            js::Node::Spread(operand) => {
                format!("...{}{}", self.node(operand, "", level), terminator)
            }
            js::Node::Function(function) => {
                let head = match (&self.marks, function.origin_id()) {
                    (Some(_), Some(origin)) => self.mark(MarkKind::Function, origin),
                    _ => "",
                };
                let name = function.name.as_str();
                let parameters = function
                    .parameters
                    .iter()
                    .map(|x| x.name.as_str())
                    .collect::<Vec<_>>()
                    .join(format!(",{}", self.space).as_str());
                let body = self.sequence(&function.body, ";", level + 1);
                format!(
                    "{}{}function {}({}){}{{{}{}{}{}}}{}",
                    head,
                    if function.is_async { "async " } else { "" },
                    name,
                    parameters,
                    self.space,
                    self.line_break,
                    body,
                    self.line_break,
                    self.indentation.repeat(level),
                    match terminator {
                        ";" => "",
                        x => x,
                    }
                )
            }
            js::Node::Local(name) => format!("{}{}", name, terminator),
            js::Node::Assignment(subject, value) => format!(
                "{}{}={}{}{}",
                self.node(subject, "", level),
                self.space,
                self.space,
                self.node(value, "", level),
                terminator
            ),
            js::Node::Return(value) => match &**value {
                js::Node::Void => format!("return{}", terminator),
                x => format!("return {}{}", self.node(x, "", level), terminator),
            },
            js::Node::Throw(value) => {
                format!("throw {}{}", self.node(value, "", level), terminator)
            }
            js::Node::Call(subject, args) => self.call("", subject, args, terminator, level),
            js::Node::Binary(op, lhs, rhs) => {
                let s_op = match op {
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
                };
                // Operands are parenthesized by JS precedence, or grouping is
                // lost — `(1 + 2) * 3` must not print as `1 + 2 * 3`. The left
                // operand needs parens when it binds looser than this node; the
                // right also at EQUAL precedence (`-`/`/` are non-associative,
                // and `+` mixes strings and numbers, so `1 + (2 + "x")` differs
                // from `1 + 2 + "x"`).
                let parent = Self::js_binary_precedence(*op);
                let s_lhs = self.operand(lhs, level, |child| child >= parent);
                let s_rhs = self.operand(rhs, level, |child| child > parent);
                // The one junction in the printer where two arbitrary fragments
                // meet across punctuation, so the one that needs `between`.
                format!(
                    "{}{}{}{}{}{}",
                    s_lhs,
                    self.between(&s_lhs, s_op),
                    s_op,
                    self.between(s_op, &s_rhs),
                    s_rhs,
                    terminator
                )
            }
            js::Node::Unary(operator, operand) => {
                // Parenthesise the operand so precedence is preserved — e.g.
                // `!(a < b)` must not render as `!a < b`.
                format!(
                    "{}({}){}",
                    operator,
                    self.node(operand, "", level),
                    terminator
                )
            }
            js::Node::LetVariable(variable) => {
                let value = self.node(&variable.value, "", level);
                format!(
                    "let {}{}={}{}{}",
                    variable.name, self.space, self.space, value, terminator
                )
            }
            js::Node::ConstVariable(variable) => {
                let value = self.node(&variable.value, "", level);
                format!(
                    "const {}{}={}{}{}",
                    variable.name, self.space, self.space, value, terminator
                )
            }
            js::Node::Property(subject, member) => {
                let s_subject = self.postfix_subject(subject, level);
                format!("{}.{}{}", s_subject, member, terminator)
            }
            js::Node::PropertyIndex(subject, member) => {
                let s_subject = self.postfix_subject(subject, level);
                let s_member = self.node(member, "", level);
                format!("{}[{}]{}", s_subject, s_member, terminator)
            }
            js::Node::If(branch) => {
                fn walk_branch(
                    f: &Formatter,
                    branch: &js::IfBranch,
                    level: usize,
                    else_depth: u32,
                ) -> String {
                    match branch {
                        js::IfBranch::If(condition, body, else_) => {
                            let s_prefix = if else_depth > 0 { "else " } else { "" };
                            let s_condition = f.node(condition, "", level);
                            let s_body = f.sequence(body, ";", level + 1);
                            let s_else = else_
                                .as_ref()
                                .map(|x| {
                                    format!(
                                        "{}{}",
                                        f.space,
                                        walk_branch(f, x, level, else_depth + 1)
                                    )
                                })
                                .unwrap_or("".to_string());
                            format!(
                                "{}if{}({}){}{{{}{}{}{}}}{}",
                                s_prefix,
                                f.space,
                                s_condition,
                                f.space,
                                f.line_break,
                                s_body,
                                f.line_break,
                                f.indentation.repeat(level),
                                s_else
                            )
                        }
                        js::IfBranch::Else(body) => {
                            let s_body = f.sequence(body, ";", level + 1);
                            format!(
                                "else{}{{{}{}{}{}}}",
                                f.space,
                                f.line_break,
                                s_body,
                                f.line_break,
                                f.indentation.repeat(level)
                            )
                        }
                    }
                }
                walk_branch(self, branch, level, 0)
            }
            js::Node::While(condition, body) => {
                let s_condition = self.node(condition, "", level);
                let s_body = self.sequence(body, ";", level + 1);
                format!(
                    "while{}({}){}{{{}{}{}{}}}",
                    self.space,
                    s_condition,
                    self.space,
                    self.line_break,
                    s_body,
                    self.line_break,
                    self.indentation.repeat(level),
                )
            }
            js::Node::ForOf(binding, iterable, body) => {
                let s_iterable = self.node(iterable, "", level);
                let s_body = self.sequence(body, ";", level + 1);
                format!(
                    "for{}(const {} of {}){}{{{}{}{}{}}}",
                    self.space,
                    binding,
                    s_iterable,
                    self.space,
                    self.line_break,
                    s_body,
                    self.line_break,
                    self.indentation.repeat(level),
                )
            }
            js::Node::Try(body, finally) => {
                let s_body = self.sequence(body, ";", level + 1);
                let s_finally = self.sequence(finally, ";", level + 1);
                format!(
                    "try{}{{{}{}{}{}}}{}finally{}{{{}{}{}{}}}",
                    self.space,
                    self.line_break,
                    s_body,
                    self.line_break,
                    self.indentation.repeat(level),
                    self.space,
                    self.space,
                    self.line_break,
                    s_finally,
                    self.line_break,
                    self.indentation.repeat(level),
                )
            }
            js::Node::Break => format!("break{}", terminator),
            // `<label>: { <body> }` / `break <label>;` (B214). The label is
            // emitted verbatim — `rename_for_scopes` leaves it alone, since a JS
            // label lives in its own namespace and cannot collide with a local.
            js::Node::Labeled(label, body) => {
                let s_body = self.sequence(body, ";", level + 1);
                format!(
                    "{}:{}{{{}{}{}{}}}",
                    label,
                    self.space,
                    self.line_break,
                    s_body,
                    self.line_break,
                    self.indentation.repeat(level),
                )
            }
            js::Node::BreakLabel(label) => format!("break {}{}", label, terminator),
            js::Node::Continue => format!("continue{}", terminator),
            js::Node::Closure(closure) => {
                let head = match (&self.marks, closure.origin) {
                    (Some(_), Some(origin)) => self.mark(MarkKind::Closure, origin),
                    _ => "",
                };
                let s_parameters = closure
                    .parameters
                    .iter()
                    .map(|x| x.name.as_str())
                    .collect::<Vec<_>>()
                    .join(format!(",{}", self.space).as_str());
                let s_body = self.sequence(&closure.body, ";", level + 1);
                format!(
                    "{}{}({}){}=>{}{{{}{}{}{}}}{}",
                    head,
                    if closure.is_async { "async " } else { "" },
                    s_parameters,
                    self.space,
                    self.space,
                    self.line_break,
                    s_body,
                    self.line_break,
                    self.indentation.repeat(level),
                    terminator
                )
            }
            js::Node::Await(operand) => {
                // Parenthesise so `await` doesn't bind too loosely (e.g.
                // `await (a + b)`), mirroring the unary `!` rendering.
                format!("await ({}){}", self.node(operand, "", level), terminator)
            }
            // E257 S5. A statement mark prints through its list
            // (`marked_items`); one met anywhere else is inert.
            js::Node::Mark(_) => String::new(),
            js::Node::At(id, operand) => {
                let mark = self.mark(MarkKind::Call, *id);
                match &**operand {
                    // The mark goes in the call's own text, not around a copy
                    // of it.
                    js::Node::Call(subject, args) => {
                        self.call(mark, subject, args, terminator, level)
                    }
                    operand => format!("{}{}", mark, self.node(operand, terminator, level)),
                }
            }
        }
    }
}

/// Serializes a const result in place of its expression (const-eval.md §1),
/// producing the same runtime shapes emitted code builds itself: structs and
/// enums are already positional arrays at this level, so `ConstValue::Array`
/// covers them.
fn const_value_to_js<'src>(value: &ConstValue) -> js::Node<'src> {
    match value {
        ConstValue::Undefined => js::Node::Void,
        ConstValue::Null => js::Node::Null,
        ConstValue::Bool(value) => js::Node::Bool(*value),
        ConstValue::Number(n) => {
            if n.is_nan() {
                js::Node::Local("NaN".to_string())
            } else if n.is_infinite() {
                js::Node::Local(if *n > 0.0 { "Infinity" } else { "-Infinity" }.to_string())
            } else if *n == 0.0 && n.is_sign_negative() {
                // `js_number_to_string` collapses -0 to "0" (string coercion
                // semantics); the LITERAL must keep the sign.
                js::Node::Number("-0".to_string(), None)
            } else {
                js::Node::Number(crate::interpreter::js_number_to_string(*n), None)
            }
        }
        ConstValue::BigInt(n) => js::Node::Number(format!("{n}n"), None),
        ConstValue::Str(s) => js::Node::String(Cow::Owned(s.clone())),
        ConstValue::Array(items) => js::Node::Array(items.iter().map(const_value_to_js).collect()),
        ConstValue::Set(items) => js::Node::Call(
            Box::new(js::Node::Local("new Set".to_string())),
            vec![js::Node::Array(
                items.iter().map(const_value_to_js).collect(),
            )],
        ),
        ConstValue::Map(entries) => js::Node::Call(
            Box::new(js::Node::Local("new Map".to_string())),
            vec![js::Node::Array(
                entries
                    .iter()
                    .map(|(key, value)| {
                        js::Node::Array(vec![const_value_to_js(key), const_value_to_js(value)])
                    })
                    .collect(),
            )],
        ),
        // G24's snapshot is not serialized: it is the closure's own body,
        // WALKED, with the captures substituted for its free bindings — which
        // needs the emitter and so lives on [`Transformer::const_value_node`].
        // Every caller goes through that method; this arm exists because the
        // match must be total, and emitting `void 0` for a value nothing can
        // reach here keeps a compiler bug a wrong answer rather than a panic.
        ConstValue::Callable { .. } => js::Node::Void,
    }
}

/// Everything a const site's assembly needs that does NOT vary with the
/// expression being assembled: the [`NameSeed`] the world's transformer starts
/// from, and the module-level bindings each site's prelude is filtered against.
/// Both are functions of `(program, options)` alone — and both were rebuilt per
/// const site, which on the website's server entry meant 210 rebuilds of a
/// 4,184-entry source-name map and 210 walks of the module tree
/// (`const-eval.md` §10). The [`ConstWorld`] builds one of these per analysis.
struct ConstProgramSeed {
    names: Rc<NameSeed>,
    /// Module-level bindings as a set: the ids a site's prelude may have to
    /// declare. `module_level_bindings()` returns them in emission order, which
    /// this build does not need — the prelude sorts its own batches by entity
    /// id (`b33-emission-order.md` §4).
    module_level_bindings: HashSet<Id>,
}

impl ConstProgramSeed {
    fn build(program: &Program, options: &BuildOptions) -> Self {
        Self {
            names: Rc::new(NameSeed::build(program, options)),
            module_level_bindings: program.module_level_bindings().into_iter().collect(),
        }
    }
}

/// The shared const world (`const-eval.md` §10.6): ONE lowering per const pass
/// that every site is evaluated against, in place of the whole-closure
/// mini-program each site used to build for itself.
///
/// A site's expression is walked the first time the pass reaches it, and the
/// functions that walk requires are lowered into this world's single
/// [`Transformer`] — so a function every style chain enters through is emitted
/// once for the pass instead of once per site. (The website's client entry:
/// 3,873 function emissions across 188 sites, **106** of them distinct.)
///
/// **What is shared is the LOWERING, never the evaluation.** Each site still
/// gets its own prelude — the module-level bindings it reads, declared afresh —
/// and its own interpreter scope, so no site can observe another site's state.
/// And each site still carries its OWN reached set (functions, module-level
/// bindings, runtime helpers, host imports), reconstructed from the
/// [`EmissionRecord`]s the lowering left behind rather than from a re-walk, so
/// its prelude, its `unresolved` diagnostics and what `check_capabilities`
/// refuses on are exactly what a per-site mini-program produced.
pub struct ConstWorld<'src> {
    transformer: Transformer<'src>,
    seed: ConstProgramSeed,
    sites: HashMap<Id, SiteWalk<'src>>,
    /// The END-OF-EVALUATION finalisers (G23), by the emitted name of the
    /// function each one calls. A finaliser is not an expression in the
    /// program — nothing in the source spells `flush()` — so it gets a
    /// SYNTHETIC body of its own (`const __const_result = flush();`), seeded
    /// with the emission record of the site that scheduled it, which is the
    /// site that reached the function and therefore already carries its whole
    /// transitive requirement set.
    finalisers: HashMap<String, SiteWalk<'src>>,
    /// M147 (3): each requirement's transitive reach, once every emission it
    /// reaches is recorded ([`ConstWorld::closure_of`]). Sites share large
    /// sub-closures (kolt's style chain), and re-walking `requires` per site
    /// was 17.5 M instructions of a warm client pass.
    reach_memo: std::cell::RefCell<HashMap<EmissionId, Rc<ReachClosure>>>,
    /// M147 (3): the union of a SET of requirements' closures, by the set —
    /// sites whose own walks required the same things share one union, and the
    /// per-site work is then a copy of it plus the site's own few rows.
    union_memo: std::cell::RefCell<HashMap<Vec<EmissionId>, Rc<ReachClosure>>>,
}

/// M147 (3): what one requirement reaches, transitively — the part of a
/// [`SiteReach`] a site's own walk does not add.
#[derive(Default)]
struct ReachClosure {
    functions: Vec<Id>,
    slots: Vec<usize>,
    globals: HashSet<Id>,
    helpers: BTreeSet<&'static str>,
    imports: BTreeMap<String, BTreeSet<String>>,
}

/// One site's own lowering, cached: the statements its expression emitted (the
/// last of them `const __const_result = …`), and what that walk required — the
/// seed of the site's reached set. Cached because the dependency-order retry
/// loop re-derives only the PRELUDE; the expression and the world it reaches do
/// not change when a dependency folds.
struct SiteWalk<'src> {
    body: Vec<js::Node<'src>>,
    record: EmissionRecord,
}

/// What one site reaches in the world — the per-site half of what used to be a
/// per-site mini-program.
pub struct SiteReach {
    /// The union of the site's requirements' closures (M147 (3)): the concrete
    /// functions it reaches in entity-id order (the order a mini-program
    /// declared them in), the `monomorphized` slots in emission order, and the
    /// module-level bindings they read. SHARED with every site whose walk
    /// required the same set (M161) — kolt's style chain, the same union at
    /// almost every site — and never copied per site.
    union: Rc<ReachClosure>,
    /// The module-level bindings the site's OWN walk read, beside the union's
    /// — with them, the prelude's input, and what anything not
    /// compile-time-known is reported from.
    own_globals: Vec<Id>,
    helpers: Vec<&'static str>,
    imports: Vec<String>,
}

/// One const site's program, evaluated against the pass's shared world.
pub struct ConstSite<'a> {
    /// The world declarations this site reaches, borrowed from the one lowering
    /// the pass made — hoisted into the site's own fresh scope.
    pub world: Vec<&'a js::Node<'a>>,
    /// The host imports and runtime helpers THIS site reaches, never the
    /// world's union: what the interpreter refuses on is a per-site fact.
    pub imports: Vec<String>,
    pub helpers: Vec<&'static str>,
    /// The module-level bindings this site reads, declared for this site alone.
    pub prelude: Vec<js::Node<'a>>,
    /// The site's expression, lowered once, ending in `const __const_result`.
    pub body: &'a [js::Node<'a>],
}

impl<'src> ConstWorld<'src> {
    /// G24: every name this world's emitter has handed an entity, inverted.
    ///
    /// A snapshot's captures arrive keyed by THIS world's generated names —
    /// the interpreter sees names, not entities — and the real emission's
    /// names are its own. This is the one table that joins them, handed to the
    /// program beside the results so the emitter can turn "the value bound to
    /// `$c` here" into "the value bound to this binding", which it can then
    /// substitute under its own naming.
    pub fn emitted_binding_names(&self) -> HashMap<String, Id> {
        self.transformer
            .ng
            .names
            .iter()
            .map(|(id, name)| (name.clone(), *id))
            .collect()
    }

    pub fn new(program: &'src Program<'src>, options: &BuildOptions) -> Self {
        let seed = ConstProgramSeed::build(program, options);
        let mut transformer = Transformer::with_name_seed(program, options, seed.names.clone());
        transformer.recorder = Some(EmissionRecorder::default());
        Self {
            transformer,
            seed,
            sites: HashMap::default(),
            finalisers: HashMap::default(),
            reach_memo: std::cell::RefCell::default(),
            union_memo: std::cell::RefCell::default(),
        }
    }

    /// Lowers `expr_id`'s expression into the world if it is not there yet, then
    /// builds this site's prelude: declarations for the module-level bindings it
    /// reads — already-computed `const` values as literals, literal initializers
    /// walked. Returns the site's reach, its prelude, and the bindings that are
    /// NOT compile-time-known, which the caller turns into diagnostics or
    /// resolves and asks again.
    pub fn prepare(
        &mut self,
        expr_id: Id,
        external_bindings: &HashSet<Id>,
        const_values: &HashMap<Id, crate::interpreter::ConstValue>,
    ) -> (SiteReach, Vec<js::Node<'src>>, Vec<Id>) {
        self.walk_site(expr_id);
        let mut reach = self.reach_of(expr_id);

        let ConstWorld {
            transformer, seed, ..
        } = self;
        let program = transformer.program;
        // The bindings that may need a prelude declaration: the expression's own
        // free locals (checked by the caller) and module-level bindings reached
        // through called functions. Everything else referenced is declared inside
        // the emitted code itself (function-body and block locals). Asked as a
        // predicate over the two sets rather than built as their union, so the
        // module-level half stays the seed's one copy.
        let is_external =
            |id: &Id| seed.module_level_bindings.contains(id) || external_bindings.contains(id);

        // The fixpoint runs against the SITE's reached bindings, in a frame of
        // its own — emitting a binding's initializer can reference more bindings
        // (and, in principle, require more code), and both belong to this site.
        // M161: the frame starts from the site's OWN rows; the shared union's
        // bindings join the first round's batch straight from the union, so
        // neither is copied into a per-site set.
        let frame = transformer.record_enter();
        transformer.referenced_globals = reach.own_globals.iter().copied().collect();
        let mut declared: HashSet<Id> = HashSet::default();
        let mut unresolved: Vec<Id> = Vec::new();
        let mut prelude: Vec<js::Node<'src>> = Vec::new();
        let mut shared: Option<&HashSet<Id>> = Some(&reach.union.globals);
        loop {
            // `referenced_globals` is a `HashSet`, so sort each round's batch by
            // entity id — the canonical key — or the prelude's declaration order
            // (and any diagnostic order derived from it) would vary run to run
            // (`b33-emission-order.md` §4).
            let mut pending: Vec<Id> = shared
                .take()
                .into_iter()
                .flatten()
                .chain(transformer.referenced_globals.iter())
                .copied()
                .filter(|id| is_external(id) && !declared.contains(id))
                .collect();
            if pending.is_empty() {
                break;
            }
            pending.sort_by_key(|id| id.0);
            pending.dedup();
            for binding in pending {
                declared.insert(binding);
                // Non-variable references (functions, struct names) emit through
                // their own channels; only value bindings need declarations.
                let Some(variable) = program.variables.get(&binding) else {
                    continue;
                };
                let name = transformer.ng.name_for(binding);
                // A const-initialized binding's computed value, keyed by its
                // INITIAL expression id (how `const_eval` stores results).
                if let Some(value) = variable
                    .initial
                    .and_then(|initial| const_values.get(&initial))
                    .cloned()
                {
                    // G24: a snapshot in the prelude is written out the same
                    // way it is written into the program — the closure's body
                    // with its captures baked — so a later `const` expression
                    // can CALL a `const let` closure.
                    let mut scratch = Vec::new();
                    let node = transformer.const_value_node(&value, &mut scratch);
                    prelude.extend(scratch);
                    prelude.push(js::Node::ConstVariable(js::Variable {
                        name,
                        value: Box::new(node),
                    }));
                    continue;
                }
                let initial = variable.initial;
                let literal_initial = initial
                    .and_then(|initial| program.entity_map.get(&initial))
                    .map(|entity| {
                        matches!(
                            entity,
                            Expr::String(_)
                                | Expr::MultilineString(_)
                                | Expr::Number(..)
                                | Expr::Bool(_)
                                | Expr::Null
                        )
                    })
                    .unwrap_or(false);
                if literal_initial && !variable.mutable {
                    let value = transformer
                        .walk_entity(initial.unwrap(), &mut prelude)
                        .unwrap_or(js::Node::Void);
                    prelude.push(js::Node::ConstVariable(js::Variable {
                        name,
                        value: Box::new(value),
                    }));
                } else {
                    unresolved.push(binding);
                }
            }
        }
        let closed = transformer.record_leave(frame, None).unwrap_or_default();
        // Whatever the prelude's own walks added belongs to this site too.
        if closed.requires.is_empty() {
            reach.own_globals = closed.globals.into_iter().collect();
        } else {
            // B?2 (incr-54a's find): the prelude's requirements JOIN the site's
            // own. The frame opened empty, so `closed` alone is the prelude's
            // reach — a G24 snapshot written into it (`const let add = |n|
            // helper(n)`) requires `helper` — and taken alone it dropped every
            // function the site's expression reached: `const twice(add(1))`
            // failed with "unknown host call `twice`".
            let mut seed = self
                .sites
                .get(&expr_id)
                .map(|site| site.record.clone())
                .unwrap_or_default();
            seed.requires.extend(closed.requires);
            seed.globals.extend(closed.globals);
            seed.helpers.extend(closed.helpers);
            for (module, symbols) in closed.imports {
                seed.imports.entry(module).or_default().extend(symbols);
            }
            reach = self.reach_from(&seed);
        }
        (reach, prelude, unresolved)
    }

    /// The site's program: the world declarations it reaches (borrowed), its own
    /// imports and helpers, its prelude, and its cached body.
    pub fn site<'world>(
        &'world self,
        expr_id: Id,
        reach: &SiteReach,
        prelude: Vec<js::Node<'src>>,
    ) -> ConstSite<'world> {
        let mut site = self.site_shell(reach, prelude);
        site.body = self
            .sites
            .get(&expr_id)
            .map(|site| site.body.as_slice())
            .unwrap_or_default();
        site
    }

    /// Everything a site's program is except its BODY — the reached world
    /// declarations, this site's own imports and helpers, its prelude. Shared
    /// by the expression sites and by G23's finaliser sites, which differ from
    /// them in the body and in nothing else.
    fn site_shell<'world>(
        &'world self,
        reach: &SiteReach,
        prelude: Vec<js::Node<'src>>,
    ) -> ConstSite<'world> {
        let mut world: Vec<&'world js::Node<'world>> =
            Vec::with_capacity(reach.union.functions.len() + reach.union.slots.len());
        for function_id in &reach.union.functions {
            if let Some(node) = self.transformer.required_functions.get(function_id) {
                world.push(node);
            }
        }
        for slot in &reach.union.slots {
            if let Some(node) = self.transformer.monomorphized.get(*slot) {
                world.push(node);
            }
        }
        ConstSite {
            world,
            imports: reach.imports.clone(),
            helpers: reach.helpers.clone(),
            prelude,
            body: &[],
        }
    }

    /// Registers an end-of-evaluation finaliser's synthetic body (G23), once
    /// per finaliser: `const __const_result = <name>();`, where `<name>` is
    /// the EMITTED name of the scheduled function.
    ///
    /// `scheduler` is the const site whose evaluation asked for the finaliser.
    /// Its emission record is the seed, and that is the whole trick: the site
    /// referenced the function (it passed it to `schedule_at_end`), so the
    /// record already requires it, and [`ConstWorld::reach_from`] closes over
    /// `requires` to reach everything the function itself calls. No second
    /// walk, and no way for a finaliser to reach code its scheduling site
    /// could not.
    pub fn stage_finaliser(&mut self, name: &str, scheduler: Id) {
        if self.finalisers.contains_key(name) {
            return;
        }
        let record = self
            .sites
            .get(&scheduler)
            .map(|site| site.record.clone())
            .unwrap_or_default();
        let body = vec![js::Node::ConstVariable(js::Variable {
            name: "__const_result".to_string(),
            value: Box::new(js::Node::Call(
                Box::new(js::Node::Local(name.to_string())),
                Vec::new(),
            )),
        })];
        self.finalisers
            .insert(name.to_string(), SiteWalk { body, record });
    }

    /// A staged finaliser's program: [`ConstWorld::site`]'s body swapped for
    /// the synthetic call [`ConstWorld::stage_finaliser`] registered.
    pub fn finaliser_site<'world>(
        &'world self,
        name: &str,
        reach: &SiteReach,
        prelude: Vec<js::Node<'src>>,
    ) -> ConstSite<'world> {
        let mut site = self.site_shell(reach, prelude);
        site.body = self
            .finalisers
            .get(name)
            .map(|staged| staged.body.as_slice())
            .unwrap_or_default();
        site
    }

    /// Lowers one site's expression into the world, once per pass. The three
    /// per-walk scratch maps are cleared first, so the shared transformer starts
    /// each site's walk from exactly the state a fresh one gave it.
    fn walk_site(&mut self, expr_id: Id) {
        if self.sites.contains_key(&expr_id) {
            return;
        }
        self.transformer.is_bindings.clear();
        self.transformer.hoisted_values.clear();
        self.transformer.is_binding_reads = None;
        let frame = self.transformer.record_enter();
        let mut body = Vec::new();
        let result = self
            .transformer
            .walk_entity(expr_id, &mut body)
            .unwrap_or(js::Node::Void);
        body.push(js::Node::ConstVariable(js::Variable {
            name: "__const_result".to_string(),
            value: Box::new(result),
        }));
        let record = self
            .transformer
            .record_leave(frame, None)
            .unwrap_or_default();
        self.sites.insert(expr_id, SiteWalk { body, record });
    }

    /// Resolves an interpreter frame trace back to the FUNCTIONS whose emission
    /// minted those names (`const-eval.md` §10.6).
    ///
    /// The trace carries emitted names, and an emitted name is a generated
    /// artifact: one generator serves the whole pass, so two reached functions
    /// that share a source name cannot both be called by it — the second is
    /// `helper2`. Matching a frame by IDENTITY, which the generator's own map
    /// answers, is what keeps §8.2's attribution reading the source rather than
    /// the mint. It also drops the frames §8.2 never wanted at a user: an
    /// instance or a drop helper is named from the anonymous sequence and was
    /// never minted for an entity at all, so it resolves to `None`.
    pub fn resolve_trace(&self, trace: &[String]) -> Vec<Option<Id>> {
        let functions = &self.transformer.program.functions;
        let by_name: HashMap<&str, Id> = self
            .transformer
            .ng
            .names
            .iter()
            .filter(|(id, _)| functions.contains_key(*id))
            .map(|(id, name)| (name.as_str(), *id))
            .collect();
        trace
            .iter()
            .map(|frame| by_name.get(frame.as_str()).copied())
            .collect()
    }

    fn reach_of(&self, expr_id: Id) -> SiteReach {
        match self.sites.get(&expr_id) {
            Some(site) => self.reach_from(&site.record),
            None => self.reach_from(&EmissionRecord::default()),
        }
    }

    /// Closes over `requires` from one walk's record: the set a per-site
    /// re-walk of the whole closure would have produced, read off the records
    /// the single lowering left instead — the union of the requirements'
    /// closures from the memos ([`ConstWorld::union_of`],
    /// [`ConstWorld::closure_of`]), so a closure two sites share is walked once
    /// and a requirement set two sites share is united once.
    fn reach_from(&self, seed: &EmissionRecord) -> SiteReach {
        let union = match self.transformer.recorder.as_ref() {
            Some(recorder) => self.union_of(&seed.requires, recorder),
            None => Rc::new(ReachClosure::default()),
        };
        // The shared union is the large half: held behind its `Rc` (M161),
        // the site's own few rows beside it.
        let own_globals: Vec<Id> = seed
            .globals
            .iter()
            .copied()
            .filter(|global| !union.globals.contains(global))
            .collect();
        let mut helpers = union.helpers.clone();
        helpers.extend(seed.helpers.iter().copied());
        let mut imports = union.imports.clone();
        for (module, symbols) in &seed.imports {
            imports
                .entry(module.clone())
                .or_default()
                .extend(symbols.iter().cloned());
        }
        SiteReach {
            union,
            own_globals,
            helpers: helpers.into_iter().collect(),
            imports: imports
                .iter()
                .map(|(module, symbols)| {
                    let names = symbols.iter().cloned().collect::<Vec<_>>().join(", ");
                    format!("import {{ {} }} from \"{}\";", names, module)
                })
                .collect(),
        }
    }

    /// M147 (3): the union of `requires`' closures, its functions in
    /// entity-id order and its slots in emission order — memoized by the set,
    /// on [`ConstWorld::closure_of`]'s rule.
    fn union_of(&self, requires: &[EmissionId], recorder: &EmissionRecorder) -> Rc<ReachClosure> {
        let mut roots: Vec<EmissionId> = requires.to_vec();
        roots.sort_unstable_by_key(|root| match root {
            EmissionId::Function(function_id) => (0, function_id.0 as usize),
            EmissionId::Keyed(index) => (1, *index),
        });
        roots.dedup();
        if let Some(union) = self.union_memo.borrow().get(&roots) {
            return union.clone();
        }
        let mut union = ReachClosure::default();
        for root in &roots {
            let closure = self.closure_of(*root, recorder);
            union.functions.extend(closure.functions.iter().copied());
            union.slots.extend(closure.slots.iter().copied());
            union.globals.extend(closure.globals.iter().copied());
            union.helpers.extend(closure.helpers.iter().copied());
            for (module, symbols) in &closure.imports {
                union
                    .imports
                    .entry(module.clone())
                    .or_default()
                    .extend(symbols.iter().cloned());
            }
        }
        union.functions.sort_by_key(|function_id| function_id.0);
        union.functions.dedup();
        union.slots.sort_unstable();
        union.slots.dedup();
        let union = Rc::new(union);
        if recorder.frames.is_empty() {
            self.union_memo.borrow_mut().insert(roots, union.clone());
        }
        union
    }

    /// M147 (3): `root`'s transitive reach — the functions and slots it and
    /// everything it requires emitted, and their globals, helpers and imports.
    /// The walk is a plain worklist, so a recursive or mutually recursive
    /// requirement terminates on `visited`. Memoized when no emission is in
    /// flight (no recorder frame open — the state every site's reach is taken
    /// in): an emission writes its record when it finishes, its requirements
    /// were emitted inside it, and a record never changes after, so nothing the
    /// rest of the pass emits can add to a closure taken then. A requirement
    /// with no record (an external, a body emitted through another channel)
    /// has none forever, as the per-site walk found.
    fn closure_of(&self, root: EmissionId, recorder: &EmissionRecorder) -> Rc<ReachClosure> {
        if let Some(closure) = self.reach_memo.borrow().get(&root) {
            return closure.clone();
        }
        CONST_REACH_WALKS.with(|count| count.set(count.get() + 1));
        let mut closure = ReachClosure::default();
        let mut visited: HashSet<EmissionId> = HashSet::default();
        let mut worklist: Vec<EmissionId> = vec![root];
        while let Some(key) = worklist.pop() {
            if !visited.insert(key) {
                continue;
            }
            match key {
                EmissionId::Function(function_id) => {
                    if self
                        .transformer
                        .required_functions
                        .contains_key(&function_id)
                    {
                        closure.functions.push(function_id);
                    }
                }
                EmissionId::Keyed(index) => {
                    if let Some(Some(slot)) = recorder.keyed_slots.get(index) {
                        closure.slots.push(*slot);
                    }
                }
            }
            let Some(record) = recorder.records.get(&key) else {
                continue;
            };
            closure.globals.extend(record.globals.iter().copied());
            closure.helpers.extend(record.helpers.iter().copied());
            for (module, symbols) in &record.imports {
                closure
                    .imports
                    .entry(module.clone())
                    .or_default()
                    .extend(symbols.iter().cloned());
            }
            worklist.extend(record.requires.iter().copied());
        }
        let closure = Rc::new(closure);
        if recorder.frames.is_empty() {
            self.reach_memo.borrow_mut().insert(root, closure.clone());
        }
        closure
    }
}

mod argument_order;
mod dbg;
mod debug_info;

pub mod js {
    use crate::node::BinaryOp;
    use std::borrow::Cow;

    #[derive(Clone, Debug)]
    pub enum Node<'src> {
        Array(Vec<Self>),
        // `...<operand>` — array spread, used to splice a tuple-typed element's
        // (already flat) slots into a constructed tuple.
        Spread(Box<Self>),
        Assignment(Box<Self>, Box<Self>),
        // `await <operand>`.
        Await(Box<Self>),
        Binary(BinaryOp, Box<Self>, Box<Self>),
        Unary(char, Box<Self>),
        Bool(bool),
        Break,
        // `break <label>;` — leaves the enclosing [`Node::Labeled`] block. Only
        // B214's `main` wrapper emits one, and only into the block it wrapped.
        BreakLabel(String),
        Call(Box<Self>, Vec<Self>),
        Closure(Closure<'src>),
        ConstVariable(Variable<'src>),
        Continue,
        Function(Function<'src>),
        If(IfBranch<'src>),
        While(Box<Self>, Vec<Self>),
        // `for (const <binding> of <iterable>) { <body> }`. The binding name is
        // `_` for a discarded element.
        ForOf(String, Box<Self>, Vec<Self>),
        // `<label>: { <body> }` — a labeled block (B214). `main` is INLINED at
        // module scope, where `return` is a `SyntaxError` that refuses the whole
        // module at parse time, so a `main` containing an early `ret` has its
        // body wrapped in one of these and each of those `ret`s lowered to
        // `break <label>`. A `main` without one is wrapped in nothing, which is
        // what keeps every other program's emission byte-identical.
        Labeled(String, Vec<Self>),
        LetVariable(Variable<'src>),
        Local(String),
        Null,
        // `Object.create({ name: <value>, … })` — A124 R3's vtable
        // (`emit_vtable`), the one producer: a trait object's table maps a
        // member's name to the emitted function for that `(type, trait)` pair,
        // and the name is what makes the emitted bundle readable —
        // `x[1].get(x[0])` says which member is being dispatched, where a
        // positional `x[1][0](x[0])` would not. Keys are emitted verbatim and
        // are always vilan identifiers, so no quoting rule is needed.
        //
        // The slots sit on the table's PROTOTYPE, not on the table, and that is
        // measured rather than stylistic: every table written as a bare literal
        // shares one hidden class, so `x[1].get` at a call site that sees two
        // concrete types loads a field whose value varies and calls through it
        // blind — 5.3-7.0x a direct call in node 24 at two and three types. A
        // table whose slots live on its own prototype has a class of its own,
        // the load caches per class with a constant target, and the same site
        // costs 2.0-2.9x (1.4-1.9x monomorphic, where the literal is 1.6-1.8x).
        // The interpreter reads it as the plain object it is.
        Vtable(Vec<(String, Self)>),
        Number(String, Option<String>),
        // Object(Vec<(&'src str, Self)>),
        Property(Box<Self>, String),
        PropertyIndex(Box<Self>, Box<Self>),
        Return(Box<Self>),
        // `(<a>, <b>, …)` — a parenthesized comma sequence (B224). The one JS
        // form that runs a STATEMENT in expression position, and so the one
        // that gives a short-circuit operator's right operand a statement slot
        // on its own side of the test: `$a[0] === 0 && (($b = $a[1][0]), $b[0]
        // === 0)`. The parentheses are part of the rendering — the comma binds
        // looser than every operator, so a bare sequence would be re-parsed by
        // whatever encloses it.
        //
        // **Invariant: no item is divergent** ([`Node::is_divergent`]) and none
        // is a block form. `emit_short_circuit` builds every one of these and
        // checks both (`node_is_expressible`), falling back to a real statement
        // slot otherwise — which is what lets the post-walk statement rewrites
        // (`returns_at_module_scope`, `lower_returns_to_break`) keep ignoring
        // this node: there is no `return` inside one for them to find.
        Sequence(Vec<Self>),
        String(Cow<'src, str>),
        Throw(Box<Self>),
        // `try { <body> } finally { <finally> }` — scope-end destruction
        // (destruction.md §7): the `finally` drops the scope's still-owned
        // resources, so `ret` / `break` / `continue` / a thrown panic all run it
        // on the way out. A resource declaration stays OUTSIDE its own `try`, so a
        // panic mid-acquisition never drops an unacquired value.
        Try(Vec<Self>, Vec<Self>),
        Void,
        // E257 S5 (debugging.md §5.1): a STATEMENT mark — the source place of
        // the statement that follows it in its list. Emitted only by
        // `transform_with_source_map`; it prints as nothing but the mark
        // character `source_map::strip_marks` removes, and every walk treats
        // it as the inert leaf it is. Never the last item of a list: the
        // emitter drops a mark its statement emitted nothing after.
        Mark(crate::id::Id),
        // E257 S5: a CALL mark around a lowered call — the call expression
        // whose callee the map points at. Transparent: it prints its operand,
        // and every walk sees through it. Only a `Call` is ever wrapped.
        At(crate::id::Id, Box<Self>),
    }

    impl Node<'_> {
        /// The node a call mark wraps, or this node: what every question
        /// about a node's SHAPE is asked of (E257 S5).
        pub fn unmarked(&self) -> &Self {
            match self {
                Self::At(_, operand) => operand.unmarked(),
                node => node,
            }
        }

        /// Whether this node is a JS *statement* that leaves its enclosing block
        /// rather than an expression with a value — `return` / `break` /
        /// `continue`. vilan's `ret` and `jump` are expressions (of the never
        /// type) that may sit in a tail position, so a walk can hand one of these
        /// back where a value was expected; every seam that would wrap or assign
        /// a tail must emit a divergent node AS-IS instead. Wrapping one produced
        /// B152's `return return 1;` — a bundle that does not parse.
        ///
        /// The set is every variant the emitter renders as a bare statement:
        /// `Throw` is in it for the same reason, though no walk hands one back
        /// today (the only `Throw` is built directly into a generated closure
        /// body) — a future one must not be wrapped either. `BreakLabel` joins
        /// them as what B214 rewrites a divergent `Return` INTO: the rewrite
        /// runs after the walk, so a `ret` that reached a tail seam as a
        /// divergent node must still be one afterwards.
        pub fn is_divergent(&self) -> bool {
            matches!(
                self,
                Self::Return(_)
                    | Self::Break
                    | Self::BreakLabel(_)
                    | Self::Continue
                    | Self::Throw(_)
            )
        }
    }

    #[derive(Clone, Debug)]
    pub enum IfBranch<'src> {
        If(Box<Node<'src>>, Vec<Node<'src>>, Option<Box<Self>>),
        Else(Vec<Node<'src>>),
    }

    #[derive(Clone, Debug)]
    pub struct Function<'src> {
        pub name: String,
        pub parameters: Vec<Parameter>,
        pub body: Vec<Node<'src>>,
        pub is_async: bool,
        /// E257 S5: the vilan FUNCTION this was emitted from, when it was —
        /// the head a source map points at and the name it carries in
        /// `names`. `None` for every function the emitter synthesizes (a
        /// printer, a drop helper, a chunk forwarder). Packed (the id plus
        /// one, [`Function::origin_of`]) so the field costs four bytes: a
        /// `js::Node` is as large as this struct, and the eight an
        /// `Option<Id>` takes made every node of every build 10% larger.
        pub origin: Option<std::num::NonZeroU32>,
    }

    impl Function<'_> {
        /// `id`, packed for [`Function::origin`].
        pub fn origin_of(id: crate::id::Id) -> Option<std::num::NonZeroU32> {
            std::num::NonZeroU32::new(id.0.wrapping_add(1))
        }

        /// The vilan function this was emitted from, if any.
        pub fn origin_id(&self) -> Option<crate::id::Id> {
            self.origin.map(|packed| crate::id::Id(packed.get() - 1))
        }
    }

    #[derive(Clone, Debug)]
    pub struct Parameter {
        pub name: String,
    }

    #[derive(Clone, Debug)]
    pub struct Variable<'src> {
        pub name: String,
        pub value: Box<Node<'src>>,
    }

    #[derive(Clone, Debug)]
    pub struct Closure<'src> {
        pub parameters: Vec<Parameter>,
        pub body: Vec<Node<'src>>,
        pub is_async: bool,
        /// G24: the CLOSURE ENTITY this arrow was emitted from, when it was
        /// emitted from one. A const evaluation that yields a closure yields
        /// the const world's lowering of it, whose generated names are that
        /// world's and not the real emission's — so the snapshot stored for
        /// the transformer is this id plus the captured values, and the real
        /// emitter walks the entity itself. `None` for every arrow the
        /// emitter synthesizes (a getter, a thunk, a `__task` body), none of
        /// which any program can hold as a `const` result.
        pub origin: Option<crate::id::Id>,
    }
}

/// JavaScript reserved words, the globals the runtime/codegen reference, and the
/// `__`-prefixed runtime helpers — names a readable identifier must avoid. Per-
/// program `[extern]` symbols are added on top (see `collect_reserved_names`).
const RESERVED_NAMES: &[&str] = &[
    // Reserved words (a binding can't use these).
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "null",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
    "let",
    "static",
    "enum",
    "await",
    "async",
    "implements",
    "interface",
    "package",
    "private",
    "protected",
    "public",
    // Strict mode forbids BINDING these two, and an ES module is always strict
    // — so emitting `const arguments = …` is a `SyntaxError` at load, before a
    // line of the program runs. Found shipping B178's `process::args()` pin:
    // `let arguments = args()` is the obvious spelling and it compiled to a
    // module node refused to parse ("Unexpected eval or arguments in strict
    // mode"). They are not reserved WORDS, which is why they were missing here.
    "arguments",
    "eval",
    // Globals the runtime helpers / codegen reference as free identifiers.
    "console",
    "process",
    "Math",
    "JSON",
    "Number",
    "BigInt",
    "Boolean",
    "String",
    "Array",
    "Object",
    "Set",
    "Map",
    "Promise",
    "Symbol",
    "Date",
    "Error",
    "RegExp",
    "undefined",
    "NaN",
    "Infinity",
    "globalThis",
    "require",
    "module",
    "exports",
    "structuredClone",
    "setTimeout",
    "setInterval",
    "fetch",
    "document",
    "window",
    "Response",
    "Request",
    // Runtime helpers (emitted as `function __clone(..)`, etc.).
    "__clone",
    "__panic",
    "__dbg",
    "__dbg_value",
    "__dbg_values",
    "__dbg_group",
    "__dbg_list",
    "__dbg_str",
    "__dbg_float",
    "__dbg_width",
    "__dbg_flat",
    "__dbg_layout",
    "__dbg_seen",
    "__dbg_shared",
    "__dbg_members",
    "__dbg_map",
    "__dbg_set",
    "__dbg_stack",
    "__vilan_stdin",
    "__stdin_start",
    "__stdin_pump",
    "__stdin_wait",
    "__stdin_line",
    "__stdin_bytes",
    "__vilan_keys",
    "__term_enter",
    "__term_leave",
    "__stdout_write",
    "__parse_i32",
    "__parse_f64",
    "__random_int",
    "__random_float",
    "__args",
    "__env",
    "__shared_new",
    "__shared_identity",
    "__list_get",
    "__list_pop",
    "__list_sort_by",
    "__list_to_array",
    "__str_split",
    "__str_replace",
    "__code_point_floor",
    "__option_take",
    "__option_replace",
    "__map_get",
    "__map_keys",
    "__map_values",
    "__nmap_settle",
    "__nmap_insert",
    "__nmap_get",
    "__nmap_key",
    "__nmap_lend",
    "__nmap_slot",
    "__nmap_has",
    "__nmap_remove",
    "__nmap_len",
    "__nmap_hashes",
    "__nmap_keys",
    "__nmap_values",
    "__task",
    "__Task",
    "__nursery_new",
    "__nursery_new_detached",
    "__nursery_has_spawned",
    "__nursery_run",
    "__nursery_of",
    "__nursery_is_cancel",
    "__Nursery",
    "__sleep",
    "__timer",
    "__Timer",
    "__hmr_active",
    // Route chunks (`bundle-splitting.md` §3): the registry handle a split
    // bundle and its chunks meet at, and the helpers behind the gate.
    "__vilan_chunks",
    "__chunk_registry",
    "__chunk_arm",
    "__chunk_ready",
    "__chunk_load",
];

/// The free identifiers a program's `[extern]`s introduce — an imported symbol
/// (`createServer`) or a global root (`console` from `console.log`) — which a
/// readable name must not shadow.
fn collect_reserved_names(program: &Program) -> HashSet<String> {
    let mut reserved: HashSet<String> =
        RESERVED_NAMES.iter().map(|name| name.to_string()).collect();
    for external in program.external_functions.values() {
        if let Some(ExternBinding::Function { symbol, .. }) = &external.extern_binding
            && let Some(root) = symbol.split('.').next()
        {
            reserved.insert(root.to_string());
        }
    }
    reserved
}

/// Turns a source name into a valid JS identifier — Vilan identifiers already are
/// (besides reserved words, handled at disambiguation), so this only guards the
/// degenerate cases.
fn sanitize_identifier(name: &str) -> String {
    let mut result: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if result.is_empty() || result.starts_with(|c: char| c.is_ascii_digit()) {
        result.insert(0, '_');
    }
    result
}

thread_local! {
    /// How many candidate names [`NameGenerator::unique_readable`] has tested
    /// on this thread since [`reset_readable_name_probes`] (M107).
    static READABLE_NAME_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of candidate names readable naming has tested on this thread
/// since the last [`reset_readable_name_probes`]: one per name, plus one per
/// namesake skipped. Before M107 every readable name re-tested every earlier
/// namesake's suffix, so a base shared by `n` locals cost `n²/2` probes; the
/// emitted names are the same either way, so only this count can see it.
pub fn readable_name_probes() -> usize {
    READABLE_NAME_PROBES.with(std::cell::Cell::get)
}

/// Zeroes this thread's [`readable_name_probes`].
pub fn reset_readable_name_probes() {
    READABLE_NAME_PROBES.with(|count| count.set(0));
}

/// How generated identifiers are named.
enum NameStyle {
    /// After the source (`greet`), disambiguated on collision — most debuggable.
    Readable,
    /// Obfuscated short name with a source annotation (`a/*greet*/`).
    Annotated,
    /// Obfuscated short name only (`a`).
    Plain,
}

/// What a [`NameGenerator`] starts from, and the only part of it that is a fact
/// about the PROGRAM rather than about one transform: the source names the
/// readable styles name identifiers after, the reserved set no style may hand
/// out, and which style is in force. All three are functions of
/// `(program, options)` alone, so a caller that transforms one program many
/// times — the `const` pass, which used to lower a world per site — builds this
/// once and shares it (`const-eval.md` §10). Behind an `Rc` because sharing it
/// is the point.
struct NameSeed {
    style: NameStyle,
    /// Source names by id (functions, variables, parameters) — empty for `Plain`.
    source_names: HashMap<Id, String>,
    /// Keywords, referenced globals, `__`-helpers and `[extern]` symbols: names
    /// no generated identifier may collide with. Seeded in EVERY style, not just
    /// the readable one — the obfuscated sequence walks `a, b, …, aa, ab, …` and
    /// so eventually spells `if`, `in`, `do`.
    reserved: HashSet<String>,
}

thread_local! {
    /// How many [`NameSeed`]s this thread has built since
    /// [`reset_name_seed_build_count`]. A test instrument for the
    /// one-seed-per-const-pass invariant (`const-eval.md` §10), on the same
    /// argument as `call_graph`'s build counter: a seed rebuilt per const site
    /// and a seed built once produce IDENTICAL output — the sharing is
    /// behaviour-neutral by construction — so only a counter can tell them
    /// apart, and only a counter can catch the rebuild creeping back.
    ///
    /// Thread-local for the same reason as that one: the suite runs analyses
    /// concurrently under plain `cargo test`, and an analysis is
    /// single-threaded. One `Cell` bump against a build that walks every
    /// variable, function and parameter in the program — unmeasurable.
    static NAME_SEED_BUILD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of [`NameSeed`] builds on this thread since the last
/// [`reset_name_seed_build_count`]. See [`NAME_SEED_BUILD_COUNT`].
pub fn name_seed_build_count() -> usize {
    NAME_SEED_BUILD_COUNT.with(std::cell::Cell::get)
}

/// Zeroes this thread's [`name_seed_build_count`].
pub fn reset_name_seed_build_count() {
    NAME_SEED_BUILD_COUNT.with(|count| count.set(0));
}

impl NameSeed {
    fn build(program: &Program, options: &BuildOptions) -> Self {
        NAME_SEED_BUILD_COUNT.with(|count| count.set(count.get() + 1));
        let style = if options.readable_names {
            NameStyle::Readable
        } else if options.debug_names {
            NameStyle::Annotated
        } else {
            NameStyle::Plain
        };
        // `Plain` names after nothing, so it needs no source names.
        let source_names = if matches!(style, NameStyle::Plain) {
            HashMap::default()
        } else {
            program
                .variables
                .iter()
                .map(|(id, variable)| (*id, variable.name.to_string()))
                .chain(
                    program
                        .functions
                        .iter()
                        .map(|(id, function)| (*id, function.name.to_string())),
                )
                .chain(
                    program
                        .parameters
                        .iter()
                        .map(|(id, parameter)| (*id, parameter.name.to_string())),
                )
                .collect::<HashMap<Id, String>>()
        };
        Self {
            style,
            source_names,
            reserved: collect_reserved_names(program),
        }
    }
}

struct NameGenerator {
    chars: Vec<char>,
    counter: u64,
    names: HashMap<Id, String>,
    /// The program-wide seed — see [`NameSeed`].
    seed: Rc<NameSeed>,
    /// Every name this generator has MINTED — the ones handed to an `Id` by
    /// `name_for` and the ones handed to an anonymous temp by `next_name` alike.
    /// `names` covers only the former, which is what made B69 possible: the
    /// scope re-allocator needs the CLOSED set, because a minted name it does
    /// not know about is one it will happily mint again out of its own
    /// identical alphabet. See `rename_for_scopes`.
    ///
    /// With the seed's reserved set it is also the generator's uniqueness
    /// invariant: [`NameGenerator::is_taken`] is the union of the two, and every
    /// mint consults it, so a generated name is never a reserved word and never
    /// repeats.
    minted: HashSet<String>,
    /// Per readable base, the first suffix [`NameGenerator::unique_readable`]
    /// has not yet found taken (M107). `minted` only grows and the reserved
    /// set is fixed, so every suffix below it is still taken, and the probe
    /// may start here instead of at `2`: the name it lands on is the same, and
    /// a base shared by thousands of locals (`item`, `found`, `i`) costs one
    /// probe a name instead of one per earlier namesake.
    next_suffix: HashMap<String, u64>,
    /// E259: each readable monomorphized-instance name and the source name it
    /// was minted from — renameable alongside the entities' own.
    instance_sources: Vec<(String, String)>,
}

impl NameGenerator {
    fn new(seed: Rc<NameSeed>) -> Self {
        Self {
            chars: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
                .chars()
                .collect(),
            counter: 0,
            names: HashMap::default(),
            seed,
            minted: HashSet::default(),
            next_suffix: HashMap::default(),
            instance_sources: Vec::new(),
        }
    }

    /// Reserved, or already handed out by this generator — the two halves of
    /// "unavailable".
    fn is_taken(&self, name: &str) -> bool {
        self.seed.reserved.contains(name) || self.minted.contains(name)
    }

    /// The entity this generator handed `name` to, if any — the inverse of
    /// [`NameGenerator::name_for`], for G24's snapshot captures (which arrive
    /// keyed by name and must be substituted by entity). Linear in the names
    /// minted, and asked once per capture of one snapshot.
    fn binding_named(&self, name: &str) -> Option<Id> {
        self.names
            .iter()
            .find(|(_, minted)| minted.as_str() == name)
            .map(|(id, _)| *id)
    }

    fn name_for(&mut self, id: Id) -> String {
        if let Some(name) = self.names.get(&id) {
            return name.clone();
        }
        let name = match self.seed.style {
            // Name after the source; an entity with no source name (an anonymous
            // temp) gets a `$`-prefixed fresh name, which no source name can be.
            NameStyle::Readable => match self.seed.source_names.get(&id).cloned() {
                Some(source) => self.unique_readable(&source),
                None => self.next_name(),
            },
            NameStyle::Annotated => match self.seed.source_names.get(&id).cloned() {
                Some(source) => format!("{}/*{}*/", self.next_name(), source),
                None => self.next_name(),
            },
            NameStyle::Plain => self.next_name(),
        };
        self.names.insert(id, name.clone());
        name
    }

    /// The name of one monomorphized instance of the function called `source`
    /// (E259): in the readable build its source name, suffixed past the
    /// first (`first`, `first2`), so a stack trace and a debugger read the
    /// function they are in instead of `$a`; annotated as an entity is in the
    /// annotated build; a plain generated name in release.
    fn instance_name(&mut self, source: Option<&str>) -> String {
        match (&self.seed.style, source) {
            (NameStyle::Readable, Some(source)) => {
                let name = self.unique_readable(source);
                // Renameable like the entity it is named after: the scope
                // re-allocation must not hand the same name to another
                // declaration (E259).
                self.instance_sources
                    .push((name.clone(), source.to_string()));
                name
            }
            (NameStyle::Annotated, Some(source)) => {
                format!("{}/*{}*/", self.next_name(), source)
            }
            _ => self.next_name(),
        }
    }

    /// Drops an instance name whose body was shared with an earlier one (and
    /// so is never declared) from the renameable set.
    fn forget_instance_name(&mut self, name: &str) {
        self.instance_sources.retain(|(minted, _)| minted != name);
    }

    /// A readable identifier from `source`, suffixed (`greet2`, `greet3`, ...) until
    /// it collides with neither a reserved name nor a previously assigned one.
    fn unique_readable(&mut self, source: &str) -> String {
        let base = sanitize_identifier(source);
        let probe = |generator: &Self, candidate: &str| {
            READABLE_NAME_PROBES.with(|count| count.set(count.get() + 1));
            generator.is_taken(candidate)
        };
        if !probe(self, &base) {
            return self.mint(base);
        }
        let mut suffix = self.next_suffix.get(&base).copied().unwrap_or(2);
        let mut candidate = format!("{base}{suffix}");
        while probe(self, &candidate) {
            suffix += 1;
            candidate = format!("{base}{suffix}");
        }
        self.next_suffix.insert(base, suffix + 1);
        self.mint(candidate)
    }

    fn next_idx(&mut self) -> u64 {
        let c = self.counter;
        self.counter += 1;
        c
    }

    /// The next unused generated name. The obfuscated sequence walks the same
    /// `[a-zA-Z]` alphabet the scope re-allocator draws from, so it eventually
    /// spells reserved words (`if`, `in`, `do`, …) — [`NameGenerator::is_taken`]
    /// is consulted so it never hands one out.
    fn next_name(&mut self) -> String {
        loop {
            let index = self.next_idx();
            let short = self.name_from_idx(index);
            // In readable mode, temps are `$`-prefixed so they can't collide with a
            // readable (source-derived) name, which never contains `$`.
            let candidate = match self.seed.style {
                NameStyle::Readable => format!("${short}"),
                _ => short,
            };
            if !self.is_taken(&candidate) {
                return self.mint(candidate);
            }
        }
    }

    /// Records a name as handed out: unavailable for a later mint, and a member
    /// of the closed set `rename_for_scopes` re-allocates over.
    fn mint(&mut self, name: String) -> String {
        self.minted.insert(name.clone());
        name
    }

    fn name_from_idx(&self, n: u64) -> String {
        let mut s = String::new();
        let mut num = n;
        let base = self.chars.len() as u64;

        loop {
            let remainder = (num % base) as usize;
            s.push(self.chars[remainder]);
            num /= base;
            if num < 1 {
                break;
            }
            num -= 1;
        }

        s.chars().rev().collect()
    }
}

// --- Scope-aware name allocation --------------------------------------------
//
// The transform assigns each binding a globally-unique name. That's correct but
// not optimal: two locals named `value` in sibling functions become `value` and
// `value2`, and obfuscated names never reuse a letter across functions. This
// post-pass re-allocates names over the *JavaScript* scope tree so disjoint
// scopes share names: in readable mode both `value`s stay `value`; in release a
// short name is reused in every function.
//
// It runs on the assembled node tree, where the real lexical scopes are visible,
// so it's decoupled from any Vilan/JS scope mismatch. Scopes are function-grained
// (a block's `let`s belong to the enclosing function — safe, just less reuse).
// The collect walk may be incomplete (a missed binding just keeps its unique
// name); the rename walk must be exhaustive, so every node variant is handled.

/// The bindings declared directly in one JS function scope, plus its child
/// scopes (nested functions/closures). Names are the binding's current (unique)
/// output name, the key for the rename.
struct JsScope {
    declarations: Vec<String>,
    children: Vec<JsScope>,
}

/// `idx`th obfuscated short name (`a`, `b`, …, `aa`, …) — the release sequence.
fn short_name_from_idx(idx: u64) -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let base = CHARS.len() as u64;
    let mut bytes = Vec::new();
    let mut num = idx;
    loop {
        bytes.push(CHARS[(num % base) as usize]);
        num /= base;
        if num < 1 {
            break;
        }
        num -= 1;
    }
    bytes.reverse();
    String::from_utf8(bytes).unwrap()
}

/// The shortest obfuscated name not already in `used` (release allocation).
fn shortest_available(used: &HashSet<String>) -> String {
    let mut idx = 0;
    loop {
        let name = short_name_from_idx(idx);
        if !used.contains(&name) {
            return name;
        }
        idx += 1;
    }
}

/// `base`, or `base2`/`base3`/… if taken (readable allocation).
fn disambiguated(base: &str, used: &HashSet<String>) -> String {
    let base = sanitize_identifier(base);
    if !used.contains(&base) {
        return base;
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base}{suffix}");
        if !used.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// The scope rooted at a function/closure: its parameters, then everything its
/// body declares.
fn function_scope(
    parameters: &[js::Parameter],
    body: &[js::Node],
    renameable: &HashSet<String>,
) -> JsScope {
    let mut declarations: Vec<String> = parameters
        .iter()
        .filter(|parameter| renameable.contains(&parameter.name))
        .map(|parameter| parameter.name.clone())
        .collect();
    let mut children = Vec::new();
    collect_declarations(body, renameable, &mut declarations, &mut children);
    JsScope {
        declarations,
        children,
    }
}

/// Collects, from a run of statements at one function level, the bindings
/// declared directly here (into `declarations`) and the nested function/closure
/// scopes (into `children`). Block bodies (`if`/`while`/`for`) are part of this
/// scope; functions and closures start child scopes.
fn collect_declarations(
    nodes: &[js::Node],
    renameable: &HashSet<String>,
    declarations: &mut Vec<String>,
    children: &mut Vec<JsScope>,
) {
    for node in nodes {
        collect_node(node, renameable, declarations, children);
    }
}

fn collect_node(
    node: &js::Node,
    renameable: &HashSet<String>,
    declarations: &mut Vec<String>,
    children: &mut Vec<JsScope>,
) {
    match node {
        js::Node::Vtable(entries) => {
            for (_, value) in entries {
                collect_node(value, renameable, declarations, children);
            }
        }
        js::Node::Function(function) => {
            if renameable.contains(&function.name) {
                declarations.push(function.name.clone());
            }
            children.push(function_scope(
                &function.parameters,
                &function.body,
                renameable,
            ));
        }
        js::Node::Closure(closure) => {
            children.push(function_scope(
                &closure.parameters,
                &closure.body,
                renameable,
            ));
        }
        js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
            if renameable.contains(&variable.name) {
                declarations.push(variable.name.clone());
            }
            collect_node(&variable.value, renameable, declarations, children);
        }
        js::Node::ForOf(binding, iterable, body) => {
            if renameable.contains(binding) {
                declarations.push(binding.clone());
            }
            collect_node(iterable, renameable, declarations, children);
            collect_declarations(body, renameable, declarations, children);
        }
        js::Node::While(condition, body) => {
            collect_node(condition, renameable, declarations, children);
            collect_declarations(body, renameable, declarations, children);
        }
        // A labeled block declares nothing of its own — a JS label lives in its
        // own namespace and is never renamed with the locals.
        js::Node::Labeled(_, body) => {
            collect_declarations(body, renameable, declarations, children)
        }
        js::Node::If(branch) => collect_if(branch, renameable, declarations, children),
        js::Node::Try(body, finally) => {
            collect_declarations(body, renameable, declarations, children);
            collect_declarations(finally, renameable, declarations, children);
        }
        js::Node::Call(subject, arguments) => {
            collect_node(subject, renameable, declarations, children);
            collect_declarations(arguments, renameable, declarations, children);
        }
        js::Node::Assignment(left, right)
        | js::Node::Binary(_, left, right)
        | js::Node::PropertyIndex(left, right) => {
            collect_node(left, renameable, declarations, children);
            collect_node(right, renameable, declarations, children);
        }
        js::Node::Await(inner)
        // E257 S5: a call mark is its call.
        | js::Node::At(_, inner)
        | js::Node::Unary(_, inner)
        | js::Node::Return(inner)
        | js::Node::Throw(inner)
        | js::Node::Spread(inner)
        | js::Node::Property(inner, _) => collect_node(inner, renameable, declarations, children),
        // A `Sequence` declares nothing of its own: B224 hoists the right
        // operand's declarations to the ENCLOSING block and leaves assignments
        // here, so this only has to reach the values.
        js::Node::Array(items) | js::Node::Sequence(items) => {
            collect_declarations(items, renameable, declarations, children)
        }
        js::Node::Local(_)
        | js::Node::String(_)
        | js::Node::Number(_, _)
        | js::Node::Bool(_)
        | js::Node::Null
        | js::Node::Void
        | js::Node::Break
        | js::Node::BreakLabel(_)
        | js::Node::Continue
        // E257 S5: a statement mark names nothing and declares nothing.
        | js::Node::Mark(_) => {}
    }
}

fn collect_if(
    branch: &js::IfBranch,
    renameable: &HashSet<String>,
    declarations: &mut Vec<String>,
    children: &mut Vec<JsScope>,
) {
    match branch {
        js::IfBranch::If(condition, body, else_branch) => {
            collect_node(condition, renameable, declarations, children);
            collect_declarations(body, renameable, declarations, children);
            if let Some(else_branch) = else_branch {
                collect_if(else_branch, renameable, declarations, children);
            }
        }
        js::IfBranch::Else(body) => collect_declarations(body, renameable, declarations, children),
    }
}

/// Allocates names over the scope tree, top-down. A scope's bindings get names
/// not used by an ancestor (no shadowing) or a same-scope sibling; disjoint
/// scopes (passed the same inherited set) reuse freely. `release` picks the
/// shortest obfuscated name; otherwise the binding's source name, disambiguated.
///
/// `holder` says which BINDING each name in `used` belongs to, for the names
/// this pass allocated (a reserved name belongs to nobody and is absent). It is
/// what separates a binding legitimately meeting itself from two bindings
/// meeting — see the duplicate-emission branch below.
fn allocate_scope(
    scope: &JsScope,
    inherited: &HashSet<String>,
    holder: &HashMap<String, String>,
    release: bool,
    source_of: &HashMap<String, String>,
    rename: &mut HashMap<String, String>,
) {
    let mut used = inherited.clone();
    let mut holder = holder.clone();
    for old in &scope.declarations {
        // One generated name is one binding, even where the emitter writes that
        // binding out more than once: every instance of a monomorphized generic
        // repeats its body's names. The rename map is keyed by NAME, so all of a
        // binding's emission sites must land on one answer: take the allocation
        // already made rather than minting a second, disagreeing one, which
        // would rewrite the earlier site to a name chosen against a scope it is
        // not in. (This branch also covered a nested free `fun`, which was
        // emitted both nested and at module level until B71 stopped the item
        // walk visiting it twice. The generic instances keep it live.)
        if let Some(allocated) = rename.get(old).cloned() {
            // Meeting the name again is expected when the binding meets ITSELF —
            // two instances of one generic body are the same bindings written
            // twice. Two DIFFERENT bindings under one name is the collision this
            // pass exists to prevent, and there is no name a name-keyed rename
            // could give them both.
            debug_assert!(
                !used.contains(&allocated)
                    || holder.get(&allocated).map(String::as_str) == Some(old.as_str()),
                "`{old}` is declared in a scope where `{allocated}`, the name allocated for it \
                 elsewhere, already belongs to a different binding"
            );
            used.insert(allocated.clone());
            holder.insert(allocated, old.clone());
            continue;
        }
        let new = if release {
            shortest_available(&used)
        } else {
            // Readable: `renameable` only holds source-named bindings, so this is
            // always present.
            disambiguated(source_of.get(old).unwrap_or(old), &used)
        };
        rename.insert(old.clone(), new.clone());
        used.insert(new.clone());
        holder.insert(new, old.clone());
    }
    for child in &scope.children {
        allocate_scope(child, &used, &holder, release, source_of, rename);
    }
}

/// Applies the rename map to every binding and reference in the tree. Property
/// names and untouched identifiers (externs, helpers — never in the map) are left
/// as-is. Must be exhaustive: a missed reference would dangle.
fn rename_nodes(nodes: &mut [js::Node], rename: &HashMap<String, String>) {
    for node in nodes {
        rename_node(node, rename);
    }
}

fn rename_one(name: &mut String, rename: &HashMap<String, String>) {
    if let Some(new) = rename.get(name) {
        *name = new.clone();
    }
}

fn rename_node(node: &mut js::Node, rename: &HashMap<String, String>) {
    match node {
        js::Node::Vtable(entries) => {
            for (_, value) in entries {
                rename_node(value, rename);
            }
        }
        js::Node::Local(name) => rename_one(name, rename),
        js::Node::Function(function) => {
            rename_one(&mut function.name, rename);
            for parameter in &mut function.parameters {
                rename_one(&mut parameter.name, rename);
            }
            rename_nodes(&mut function.body, rename);
        }
        js::Node::Closure(closure) => {
            for parameter in &mut closure.parameters {
                rename_one(&mut parameter.name, rename);
            }
            rename_nodes(&mut closure.body, rename);
        }
        js::Node::ConstVariable(variable) | js::Node::LetVariable(variable) => {
            rename_one(&mut variable.name, rename);
            rename_node(&mut variable.value, rename);
        }
        js::Node::ForOf(binding, iterable, body) => {
            rename_one(binding, rename);
            rename_node(iterable, rename);
            rename_nodes(body, rename);
        }
        js::Node::While(condition, body) => {
            rename_node(condition, rename);
            rename_nodes(body, rename);
        }
        // The LABEL is deliberately not renamed: a JS label resolves in its own
        // namespace, so it neither collides with a local nor needs to follow one.
        js::Node::Labeled(_, body) => rename_nodes(body, rename),
        js::Node::If(branch) => rename_if(branch, rename),
        js::Node::Try(body, finally) => {
            rename_nodes(body, rename);
            rename_nodes(finally, rename);
        }
        js::Node::Call(subject, arguments) => {
            rename_node(subject, rename);
            rename_nodes(arguments, rename);
        }
        js::Node::Assignment(left, right)
        | js::Node::Binary(_, left, right)
        | js::Node::PropertyIndex(left, right) => {
            rename_node(left, rename);
            rename_node(right, rename);
        }
        js::Node::Await(inner)
        // E257 S5: a call mark is its call.
        | js::Node::At(_, inner)
        | js::Node::Unary(_, inner)
        | js::Node::Return(inner)
        | js::Node::Throw(inner)
        | js::Node::Spread(inner)
        // `Property`'s member is a property name, not a binding — recurse only the subject.
        | js::Node::Property(inner, _) => rename_node(inner, rename),
        js::Node::Array(items) | js::Node::Sequence(items) => rename_nodes(items, rename),
        js::Node::String(_)
        | js::Node::Number(_, _)
        | js::Node::Bool(_)
        | js::Node::Null
        | js::Node::Void
        | js::Node::Break
        | js::Node::BreakLabel(_)
        | js::Node::Continue
        // E257 S5: a statement mark names nothing and declares nothing.
        | js::Node::Mark(_) => {}
    }
}

fn rename_if(branch: &mut js::IfBranch, rename: &HashMap<String, String>) {
    match branch {
        js::IfBranch::If(condition, body, else_branch) => {
            rename_node(condition, rename);
            rename_nodes(body, rename);
            if let Some(else_branch) = else_branch {
                rename_if(else_branch, rename);
            }
        }
        js::IfBranch::Else(body) => rename_nodes(body, rename),
    }
}

/// Re-allocates the program's binding names over its JS scope tree (see the
/// machinery above) and rewrites the node tree. A no-op for the annotated style
/// (its names carry `/*source*/` comments the rename can't cleanly reuse).
///
/// **The uniqueness invariant (B69).** This pass hands out names from a pool —
/// `a, b, c, …` under release, source names under readable — while leaving
/// alone every name it was not asked to re-allocate. That is sound if and only
/// if the two sets cannot meet, and there are exactly two ways for a generated
/// name to end up in the left-alone set: it is not `renameable`, or the collect
/// walk never reached its declaration. Both are closed here — the first by
/// re-allocating the generator's whole minted set under release, the second by
/// RESERVING whatever the walk did not reach. Every generated name is therefore
/// either re-allocated against a scope's `used` set or reserved in every scope,
/// and a binding the walk misses can only come out over-long, never colliding.
fn rename_for_scopes(
    ng: &NameGenerator,
    program: &Program,
    nodes: &mut Vec<js::Node>,
) -> HashMap<String, String> {
    let release = match ng.seed.style {
        NameStyle::Annotated => return HashMap::default(),
        NameStyle::Readable => false,
        NameStyle::Plain => true,
    };
    // Each renameable binding's current (unique) name -> its source name.
    let mut source_of: HashMap<String, String> = HashMap::default();
    for (id, name) in &ng.names {
        if let Some(source) = ng.seed.source_names.get(id) {
            source_of.insert(name.clone(), source.clone());
        }
    }
    for (name, source) in &ng.instance_sources {
        source_of.insert(name.clone(), source.clone());
    }
    // Release re-allocates EVERY name the generator minted — including the
    // anonymous temps (`ng.names` holds only the id-keyed ones), whose names come
    // out of the very `a, b, c, …` alphabet `shortest_available` draws from.
    // Readable re-allocates only the source-named bindings, and can leave the
    // temps alone safely because those are `$`-prefixed and no source-derived
    // name ever contains a `$`.
    let renameable: HashSet<String> = if release {
        ng.minted.clone()
    } else {
        source_of.keys().cloned().collect()
    };
    if renameable.is_empty() {
        return HashMap::default();
    }
    // The reserved set (keywords, referenced globals, `__`-helpers, the program's
    // `[extern]` symbols) counts as used in every scope, so nothing collides.
    let mut reserved = collect_reserved_names(program);
    let mut declarations = Vec::new();
    let mut children = Vec::new();
    collect_declarations(nodes, &renameable, &mut declarations, &mut children);
    let global = JsScope {
        declarations,
        children,
    };
    // The second half of the invariant. The collect walk is a hand-written walk
    // over the node tree and may be incomplete; a declaration it misses keeps
    // the name the generator minted, which is a name this pass can otherwise
    // mint again. Reserving the unreached names makes the allocator's output
    // disjoint from the kept names whatever the walk did or did not see.
    let mut reached = HashSet::default();
    collect_reached_names(&global, &mut reached);
    reserved.extend(
        renameable
            .iter()
            .filter(|name| !reached.contains(*name))
            .cloned(),
    );
    let mut rename = HashMap::default();
    allocate_scope(
        &global,
        &reserved,
        &HashMap::default(),
        release,
        &source_of,
        &mut rename,
    );
    debug_assert!(
        renameable
            .iter()
            .all(|name| rename.contains_key(name) || reserved.contains(name)),
        "a generated name was neither re-allocated nor reserved — it can collide"
    );
    rename_nodes(nodes, &rename);
    rename
}

/// Every binding name the scope tree accounts for — the walk's reach, which is
/// what `rename_for_scopes` reserves the complement of.
fn collect_reached_names(scope: &JsScope, reached: &mut HashSet<String>) {
    reached.extend(scope.declarations.iter().cloned());
    for child in &scope.children {
        collect_reached_names(child, reached);
    }
}

/// E190 — the sentence the never-silent body-less refusal (B55) adds naming
/// the frame that asked for the requirement, and where that frame is written.
///
/// A free function because the refusal's live trigger is a compiler defect: the
/// one on record is B351's reproduction, which is another lane's to rebuild, and
/// the construction still has to be held to the tree. The rest of the message is
/// the ledger's row 330.
fn bodyless_refusal_frame(requester: Option<(&str, Option<&str>)>) -> String {
    match requester {
        Some((frame, Some(path))) => {
            format!(". It was first reached while emitting `{frame}` ({path})")
        }
        Some((frame, None)) => format!(". It was first reached while emitting `{frame}`"),
        None => String::new(),
    }
}

impl<'src> Transformer<'src> {
    /// Whether `main`'s tail answers no exit code: none written (a block whose
    /// last statement carried its `;`), or an expression whose TYPE is void
    /// (std-54's B?1: decided by the type, not by the tail's syntax).
    fn main_tail_is_void(&self, tail: Id) -> bool {
        let is_void = |type_id: TypeId| {
            self.program
                .type_id_to_type_map
                .get(&self.resolve_type_id(type_id))
                .is_some_and(|type_| matches!(type_, Type::Void))
        };
        match self.program.entity_map.get(&tail) {
            Some(Expr::Void) | None => true,
            // A call records no type of its own: its callee's return answers
            // — declared, inferred, or an external's.
            Some(Expr::Call(call_id)) => self
                .program
                .function_calls
                .get(call_id)
                .and_then(|call| match self.program.entity_map.get(&call.subject_id) {
                    Some(Expr::Local(target)) => Some(*target),
                    _ => None,
                })
                .and_then(|target| {
                    self.program
                        .functions
                        .get(&target)
                        .and_then(|function| {
                            function.return_type_id.or_else(|| {
                                self.program.inferred_return_types.get(&target).copied()
                            })
                        })
                        .or_else(|| {
                            self.program
                                .external_functions
                                .get(&target)
                                .map(|external| external.return_type_id)
                        })
                })
                .is_some_and(is_void),
            Some(_) => self.expr_type_id(tail).is_some_and(is_void),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Formatter, HashMap, HashSet, NameGenerator, NameSeed, NameStyle, bodyless_refusal_frame,
        canonical_instance_body, js, readable_name_probes, reset_readable_name_probes,
    };
    use crate::id::Id;

    /// Readable names for `sources` (one entity each, in order), and the
    /// candidate probes they cost.
    fn readable_names(sources: &[&str], reserved: &[&str]) -> (Vec<String>, usize) {
        let seed = NameSeed {
            style: NameStyle::Readable,
            source_names: sources
                .iter()
                .enumerate()
                .map(|(index, source)| (Id(index as u32), (*source).to_string()))
                .collect::<HashMap<Id, String>>(),
            reserved: reserved.iter().map(|name| (*name).to_string()).collect(),
        };
        let mut generator = NameGenerator::new(std::rc::Rc::new(seed));
        reset_readable_name_probes();
        let names = (0..sources.len())
            .map(|index| generator.name_for(Id(index as u32)))
            .collect();
        (names, readable_name_probes())
    }

    /// **M107** — readable naming is linear in a shared base's namesakes, and
    /// names exactly as before: each takes the SMALLEST free suffix from `2`.
    ///
    /// `unique_readable` started every probe at suffix `2`, so the `n`th local
    /// named `item` re-tested the `n - 1` names before it: quadratic in a base
    /// that every function of a package repeats (`item`, `found`, `i`), and
    /// the emission walk's ×4.6 per doubling on generated code. The probe now
    /// starts at the first suffix not yet found taken — every one below it is
    /// still taken, since minted names are never released — so a name costs
    /// the base's probe and its own.
    #[test]
    fn readable_naming_is_linear_in_a_bases_namesakes_and_names_as_before() {
        let (names, _) = readable_names(
            &["item", "item", "item3", "item", "item", "found"],
            &["item2_reserved_never"],
        );
        assert_eq!(
            names,
            ["item", "item2", "item3", "item4", "item5", "found"],
            "the smallest free suffix from 2, skipping a namesake a source spelled itself"
        );
        let (names, _) = readable_names(&["item", "item", "item"], &["item2"]);
        assert_eq!(
            names,
            ["item", "item3", "item4"],
            "a reserved suffix is skipped"
        );

        let small: Vec<&str> = vec!["item"; 500];
        let large: Vec<&str> = vec!["item"; 1000];
        let (_, small_probes) = readable_names(&small, &[]);
        let (_, large_probes) = readable_names(&large, &[]);
        assert_eq!(
            (small_probes, large_probes),
            (2 * 500 - 1, 2 * 1000 - 1),
            "one probe for the base and one for its own suffix per name: 500 \
             namesakes cost {small_probes} probes and 1,000 cost {large_probes} — \
             the restart at suffix 2 made it n²/2 (M107)"
        );
    }

    /// One emitted instance: `function <name>(self) { const <temp> = self;
    /// return <temp>; }` — the smallest body that BINDS a generated
    /// temporary, which is what M80 is about.
    fn instance(name: &str, temporary: &str) -> js::Node<'static> {
        js::Node::Function(js::Function {
            name: name.to_string(),
            parameters: vec![js::Parameter {
                name: "self".to_string(),
            }],
            body: vec![
                js::Node::ConstVariable(js::Variable {
                    name: temporary.to_string(),
                    value: Box::new(js::Node::Local("self".to_string())),
                }),
                js::Node::Return(Box::new(js::Node::Local(temporary.to_string()))),
            ],
            is_async: false,
            origin: None,
        })
    }

    /// **M80** — two monomorphizations whose bodies differ only in the NUMBER
    /// the generator gave a local temporary share one body.
    ///
    /// `canonical_instance_body` normalized the instance's own name and
    /// nothing else, so two instances of one generic function stopped sharing
    /// the moment their bodies bound a compiler-minted local: the names come
    /// out of one monotonic counter, so the second instance's are simply
    /// later. C14 S3 gave `std::reactive`'s `observe` two temporaries and it
    /// was emitted TWICE in `reactive-flatten.mjs` and
    /// `reactive-on-change.mjs` where it had been emitted once.
    #[test]
    fn two_bodies_differing_only_in_a_generated_temporary_share_one_key() {
        let minted: HashSet<String> = ["$D", "$H", "$E", "$I"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let first = canonical_instance_body(&instance("$D", "$E"), "$D", &minted);
        let second = canonical_instance_body(&instance("$H", "$I"), "$H", &minted);
        assert_eq!(
            first, second,
            "the key must be about the CODE, not about the counter"
        );
    }

    /// The controls, and they are what keep the wider equivalence exact.
    ///
    /// A name the generator did NOT mint is left alone: a source name can
    /// shadow, so renaming it through a scope-blind walk could make two
    /// different bodies look alike. And a body that calls a DIFFERENT function
    /// is a different body — the call target is a free reference, not a
    /// binding, so nothing normalizes it.
    #[test]
    fn a_source_name_and_a_different_call_target_keep_two_bodies_apart() {
        let minted: HashSet<String> = ["$D", "$H"].into_iter().map(str::to_string).collect();
        // `total` and `spent` are not in `minted`, so they are not normalized.
        let first = canonical_instance_body(&instance("$D", "total"), "$D", &minted);
        let second = canonical_instance_body(&instance("$H", "spent"), "$H", &minted);
        assert_ne!(
            first, second,
            "a name the generator did not mint must not be normalized: it can \
             shadow, and one generated name is one binding program-wide only \
             for the minted ones"
        );

        let calling = |target: &str| {
            js::Node::Function(js::Function {
                name: "$D".to_string(),
                parameters: Vec::new(),
                body: vec![js::Node::Return(Box::new(js::Node::Call(
                    Box::new(js::Node::Local(target.to_string())),
                    Vec::new(),
                )))],
                is_async: false,
                origin: None,
            })
        };
        let minted: HashSet<String> = ["$D", "$E", "$F"].into_iter().map(str::to_string).collect();
        assert_ne!(
            canonical_instance_body(&calling("$E"), "$D", &minted),
            canonical_instance_body(&calling("$F"), "$D", &minted),
            "a body calling a different function is a different body — the \
             target is a free reference and the body binds nothing"
        );
    }

    /// E190 — the body-less refusal names the frame that asked and its file.
    /// kolt's report was one bare `Error:` line with no file, no line and no
    /// hint which of nineteen files to look in; the integrator had to
    /// instrument `ensure_function_emitted` by hand to learn that `app_shell`
    /// was the frame. That answer is in the message now.
    #[test]
    fn the_bodyless_refusal_names_the_frame_that_asked() {
        assert_eq!(
            bodyless_refusal_frame(Some(("app_shell", Some("src/views.vl")))),
            ". It was first reached while emitting `app_shell` (src/views.vl)"
        );
        // A frame whose file the program cannot name still names the frame —
        // half an answer beats the bare `Error:` line this replaces.
        assert_eq!(
            bodyless_refusal_frame(Some(("app_shell", None))),
            ". It was first reached while emitting `app_shell`"
        );
        // And a requirement reached from no frame at all (an emission root)
        // adds nothing rather than an empty parenthesis.
        assert_eq!(bodyless_refusal_frame(None), "");
    }

    /// The junctions where dropping the padding would change the token stream.
    /// Only `- -` is reachable from Vilan source today (`-` is the only
    /// arithmetic unary the language has), so the rest of the rule is stated
    /// here or nowhere: the day a `+` unary or a regex literal arrives, the
    /// printer must already be right rather than newly wrong.
    #[test]
    fn tight_printing_separates_only_the_pairs_that_would_fuse() {
        let tight = Formatter::from_options(false, false);
        // `3 - -(2)` must not become `3--(2)`, a postfix decrement.
        assert_eq!(tight.between("3", "-"), "");
        assert_eq!(tight.between("-", "-(2)"), " ");
        // The same for the increment operator, and for both comment openers.
        assert_eq!(tight.between("+", "+(2)"), " ");
        assert_eq!(tight.between("/", "/(2)"), " ");
        assert_eq!(tight.between("/", "*(2)"), " ");
        // Everything else stays tight — a rule that always padded would be
        // correct and would also stop minifying.
        assert_eq!(tight.between("7", "-"), "");
        assert_eq!(tight.between("-", "9"), "");
        assert_eq!(tight.between("*", "-(2)"), "");
        assert_eq!(tight.between("-", "(2)"), "");
        assert_eq!(tight.between("===", "-(2)"), "");
        // An empty side has no last/first character to fuse with.
        assert_eq!(tight.between("", "-"), "");
        assert_eq!(tight.between("-", ""), "");
    }

    /// Padded output already separates every junction, so the rule costs it
    /// nothing and must not double a space.
    #[test]
    fn padded_printing_is_unchanged_by_the_fusing_rule() {
        let padded = Formatter::from_options(true, true);
        assert_eq!(padded.between("-", "-(2)"), " ");
        assert_eq!(padded.between("7", "-"), " ");
        assert_eq!(padded.between("", ""), " ");
    }
}

/// B711 S4: a type as the JS emitter walks a key shape (`crate::key_shape`):
/// a type id, and where its type parameters are bound — the instance being
/// emitted, or the declaration whose field or payload slot it is. This
/// emitter mints no types, so a declaration's parameters travel beside the
/// id rather than substituted into it.
#[derive(Clone)]
struct JsShapeType {
    type_id: TypeId,
    context: std::rc::Rc<JsShapeContext>,
}

enum JsShapeContext {
    /// The instance's own substitution.
    Instance,
    /// A declaration's parameters, bound to these types.
    Declared(Vec<TypeId>, Vec<JsShapeType>),
}

struct JsShapeTypes<'a, 'src> {
    transformer: &'a Transformer<'src>,
}

impl JsShapeTypes<'_, '_> {
    /// `handle` with every type parameter at its head followed to what binds
    /// it: the type id that names its type, and the context its arguments
    /// read under.
    fn settle(&self, handle: &JsShapeType) -> JsShapeType {
        let mut current = handle.clone();
        for _ in 0..64 {
            let types = &self.transformer.program.type_id_to_type_map;
            match current.context.as_ref() {
                JsShapeContext::Declared(generics, arguments) => {
                    // A declaration's parameter arrives as the constraint id
                    // itself (an enum payload) or as a `Generic` over it (a
                    // struct field).
                    let parameter = match types.get(&current.type_id) {
                        Some(Type::Generic(constraint_id)) => *constraint_id,
                        _ => current.type_id,
                    };
                    match generics.iter().position(|generic| *generic == parameter) {
                        Some(position) => current = arguments[position].clone(),
                        None => return current,
                    }
                }
                JsShapeContext::Instance => {
                    let direct = self.transformer.current_substitution.get(&current.type_id);
                    let resolved = match direct {
                        Some(bound) if *bound != current.type_id => *bound,
                        _ => self.transformer.resolve_type_id(current.type_id),
                    };
                    if resolved == current.type_id {
                        return current;
                    }
                    current.type_id = resolved;
                }
            }
        }
        current
    }

    fn write_key(&mut self, handle: &JsShapeType, out: &mut String) {
        use std::fmt::Write as _;
        let Some(_guard) = crate::util::RecursionGuard::enter() else {
            out.push_str("...");
            return;
        };
        let settled = self.settle(handle);
        let arguments = |out: &mut String, this: &mut Self, arguments: &[TypeId]| {
            out.push('<');
            for argument in arguments {
                this.write_key(
                    &JsShapeType {
                        type_id: *argument,
                        context: settled.context.clone(),
                    },
                    out,
                );
                out.push(',');
            }
            out.push('>');
        };
        match self
            .transformer
            .program
            .type_id_to_type_map
            .get(&settled.type_id)
        {
            Some(Type::Struct(id, list)) => {
                let list = list.clone();
                let _ = write!(out, "S{}", id.0);
                arguments(out, self, &list);
            }
            Some(Type::Enum(id, list)) => {
                let list = list.clone();
                let _ = write!(out, "E{}", id.0);
                arguments(out, self, &list);
            }
            Some(Type::Tuple(list, _)) => {
                let list = list.clone();
                out.push('T');
                arguments(out, self, &list);
            }
            Some(Type::Array(element, length)) => {
                let (element, length) = (*element, *length);
                out.push('A');
                arguments(out, self, &[element]);
                match self.length(&JsShapeType {
                    type_id: length,
                    context: settled.context.clone(),
                }) {
                    Some(length) => {
                        let _ = write!(out, "{length}");
                    }
                    None => out.push('?'),
                }
            }
            _ => {
                let _ = write!(out, "?{}", settled.type_id.0);
            }
        }
    }

    /// An array length, read through its context.
    fn length(&self, handle: &JsShapeType) -> Option<usize> {
        let settled = self.settle(handle);
        self.transformer
            .program
            .type_id_to_type_map
            .array_length(self.transformer.resolve_type_id(settled.type_id))
    }
}

impl crate::key_shape::ShapeTypes for JsShapeTypes<'_, '_> {
    type Handle = JsShapeType;

    fn head(&mut self, handle: &JsShapeType) -> crate::key_shape::Head<JsShapeType> {
        use crate::key_shape::Head;
        let settled = self.settle(handle);
        let wrap = |type_id: TypeId| JsShapeType {
            type_id,
            context: settled.context.clone(),
        };
        match self
            .transformer
            .program
            .type_id_to_type_map
            .get(&settled.type_id)
        {
            Some(Type::Struct(id, arguments)) => Head::Struct(
                *id,
                arguments.iter().map(|argument| wrap(*argument)).collect(),
            ),
            Some(Type::Enum(id, arguments)) => Head::Enum(
                *id,
                arguments.iter().map(|argument| wrap(*argument)).collect(),
            ),
            Some(Type::Array(element, length)) => {
                let length = self.length(&wrap(*length));
                Head::Array(wrap(*element), length)
            }
            Some(Type::Tuple(..)) => Head::Tuple,
            _ => Head::Other,
        }
    }

    fn declared(
        &mut self,
        generics: &[TypeId],
        arguments: &[JsShapeType],
        declared: TypeId,
    ) -> JsShapeType {
        JsShapeType {
            type_id: declared,
            context: std::rc::Rc::new(JsShapeContext::Declared(
                generics.to_vec(),
                arguments.to_vec(),
            )),
        }
    }

    fn key(&mut self, handle: &JsShapeType) -> String {
        let mut out = String::new();
        self.write_key(handle, &mut out);
        out
    }
}
