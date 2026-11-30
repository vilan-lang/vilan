//! A static call graph over the analyzed program: which functions and closures
//! each function/closure calls. Built from the resolved [`Program`] after type
//! checking, it is the foundation for interprocedural effect analyses — the
//! `context` value-threading pass, and later async inference. Both ask the same
//! question, "which functions transitively reach a leaf site?", which is just
//! backward reachability over these edges.
//!
//! Edges are only as precise as call resolution allows. A call through a value
//! (a closure or function held in a variable, parameter, or field), a generic
//! `T::member()` dispatch, or a trait-method re-dispatch can't be pinned to a
//! single callee statically; those are recorded as [`CallTarget::Indirect`] so a
//! consuming pass can refuse to thread through them rather than silently miss
//! them.
//!
//! Granularity is deliberately pre-monomorphization: a generic function is one
//! node, not one per instantiation. An effect is a property of the function, not
//! of a particular type substitution, so every instance inherits whatever the
//! pass decides for the single node.

use crate::analyzer::{Expr, ExprIfBranch, ExprPattern, GenericDispatch, Program};
use crate::fx::{FxHashMap as HashMap, FxHashSet as HashSet};
use crate::id::Id;

/// What a single call site resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallTarget {
    /// A Vilan function with a body — effects propagate through it.
    Function(Id),
    /// An `external`/`[extern]` function: a leaf with no Vilan body. Async
    /// inference treats promise-returning externs as its effect sources.
    External(Id),
    /// An immediately-applied closure literal, `(|| ..)()`.
    Closure(Id),
    /// An enum variant constructor, `Some(x)` — builds a value, calls no body.
    /// Not an effect-bearing edge, but recorded so the graph stays faithful.
    Variant(Id),
    /// A call whose callee isn't statically known.
    Indirect(IndirectReason),
}

/// Why a call site couldn't be resolved to a concrete callee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndirectReason {
    /// Calling a function/closure value held in a variable, parameter, or field.
    Value,
    /// `T::member()` — the concrete member is chosen per monomorphized instance.
    GenericMember,
    /// A trait method re-dispatched to the receiver's concrete type at codegen.
    TraitDispatch,
}

/// A resolved call site within a function or closure body.
#[derive(Clone, Copy, Debug)]
pub struct Call {
    /// The `Expr::Call` entity id (also the key into [`Program::function_calls`]),
    /// or — for a call the source does not spell as one — the expression that
    /// makes it: a `for .. in` loop over an iterator (its `next`), an
    /// overloaded binary operator (B690). Those have no `function_calls` entry;
    /// their dispatch record and substitution are keyed by the same id.
    pub call_id: Id,
    pub target: CallTarget,
}

/// A code-bearing graph node: a function or a closure. The distinction is only
/// for reporting — entity ids are globally unique either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Node {
    Function(Id),
    Closure(Id),
}

impl Node {
    pub fn id(self) -> Id {
        match self {
            Node::Function(id) | Node::Closure(id) => id,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CallGraph {
    /// Forward edges: the calls each node makes, in source order.
    calls: HashMap<Id, Vec<Call>>,
    /// Reverse edges: for each function/closure, the nodes that call it. Only
    /// resolved `Function`/`Closure` targets appear; `External`, `Variant`, and
    /// `Indirect` targets have no caller-side entry.
    callers: HashMap<Id, Vec<Node>>,
    /// The lexical parent of each closure (the function/closure it was defined
    /// in), for the capture analysis the `context` pass needs. A closure created
    /// in a global initializer has no entry.
    closure_parent: HashMap<Id, Id>,
    /// The inverse of `closure_parent`, children in build order (deterministic
    /// — successor order feeds shortest-chain witness selection).
    closure_children: HashMap<Id, Vec<Id>>,
    /// Nodes whose own body directly contains an `await` (not inside a nested
    /// closure or `async` block). A seed for async inference.
    awaits: HashSet<Id>,
    /// Every node, in build order (functions, then closures).
    nodes: Vec<Node>,
    /// The module-level bindings each node (function, closure, or another
    /// binding's initializer) REFERENCES, as `(reference expression, binding)`
    /// pairs. A reference is what makes a binding's initializer run (F6: a
    /// dropped binding's initializer does not run), so these are the edges
    /// platform coloring and emission travel to reach initializer code.
    global_references: HashMap<Id, Vec<(Id, Id)>>,
    /// The FUNCTIONS each node references as a value (fn-to-closure
    /// coercion): `(reference expression, function)` pairs. A coerced
    /// function has no creation event for the creator rule, so the
    /// reference site carries the charge.
    function_references: HashMap<Id, Vec<(Id, Id)>>,
    /// The calls inside each module-level binding's initializer. Initializers
    /// are deliberately NOT `nodes()` — async inference doesn't visit them —
    /// so their calls live here instead of `calls`. A `const`-marked
    /// initializer runs in the compile-time interpreter, never on the build
    /// platform, and is skipped entirely.
    initializer_calls: HashMap<Id, Vec<Call>>,
    /// The closures created inside each module-level binding's initializer.
    /// Their `closure_parent_of` stays empty (as it always has); the binding
    /// itself is their creator for coloring purposes.
    initializer_closures: HashMap<Id, Vec<Id>>,
    /// The `await` expressions inside each module-level binding's initializer,
    /// in source order — the initializer's OWN awaits, not those of a closure
    /// it merely creates (the collector does not descend into a closure body,
    /// which is what makes module-level spawn legal). Module initialization is
    /// synchronous, so any entry here is a refusal; `async_infer` reports it.
    initializer_awaits: HashMap<Id, Vec<Id>>,
    /// E124: the edges out of a `const`-marked module binding's initializer,
    /// collected BESIDE the emission graph rather than into it — the four maps
    /// above, for exactly the bindings the loop below skips.
    ///
    /// The skip is load-bearing for emission and must not be disturbed: a
    /// `const` initializer is evaluated by the compile-time interpreter and
    /// serialized as a value, so at runtime it is data, and following its calls
    /// would drag (say) a `node:` import into a browser bundle. It is wrong for
    /// PAINT, though, and measurably so — `dead-code-paint.md` §1.6 traces 27 of
    /// kolt's 1,859 grays to two `const` initializers in one file, every one of
    /// them a function whose deletion breaks the build. So the edges are kept,
    /// unused by every consumer but [`crate::dead_items`], which asks the
    /// traversal to follow them.
    const_initializer_calls: HashMap<Id, Vec<Call>>,
    const_initializer_closures: HashMap<Id, Vec<Id>>,
    const_global_references: HashMap<Id, Vec<(Id, Id)>>,
    const_function_references: HashMap<Id, Vec<(Id, Id)>>,
    /// B269: every `const` REGION of the program, as a key into the four maps
    /// above — the paint's roots beside `main`.
    ///
    /// E124 collected the const edges of a module BINDING's initializer and
    /// left it at that, so a callee stayed reachable only through whatever
    /// reached the binding. Three shapes have no such thing:
    ///
    ///  - `let _page_defaults = const page_defaults();` — the `_` exempts the
    ///    BINDING from the paint and nothing references it, so the walk never
    ///    arrives and never follows its const edges;
    ///  - `const page_defaults();` at module level — a bare statement, not a
    ///    binding, so `CallGraph::build`'s binding loop never sees it;
    ///  - `const { bundle(..); style::preflight(); };` — the same, with a
    ///    block, which is what kolt now writes.
    ///
    /// All three run: `const_eval::evaluate` walks `Program::const_exprs`
    /// unconditionally — not a reachable subset — so a function a `const`
    /// region calls is used at BUILD time whatever the runtime walk says, and
    /// deleting it breaks the build. That is the whole of B269: a `const` call
    /// is a use.
    ///
    /// Paint-only, exactly as the four maps are. Emission and admission ask
    /// what RUNS on the target, and their answer about a const region — data,
    /// not code — is right.
    const_regions: Vec<Id>,
}

thread_local! {
    /// How many graphs this thread has built since [`reset_build_count`]. A
    /// test instrument for the one-build-per-analysis invariant (E35): the
    /// tail of an analysis shares a single graph, and nothing but a counter
    /// can prove a rebuild did not creep back in — the outputs of a stale
    /// rebuild and a shared build are identical whenever the sharing is
    /// correct, so behaviour tests cannot see the difference.
    ///
    /// Thread-local, not a global atomic, because the suite runs analyses
    /// concurrently under plain `cargo test` (nextest gives each test its own
    /// process, but the plain runner does not) and an analysis is
    /// single-threaded. One relaxed cell bump per build, against a build that
    /// walks the whole program — unmeasurable.
    static BUILD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of [`CallGraph::build`] calls on this thread since the last
/// [`reset_build_count`]. See [`BUILD_COUNT`].
pub fn build_count() -> usize {
    BUILD_COUNT.with(std::cell::Cell::get)
}

/// Zeroes this thread's [`build_count`].
pub fn reset_build_count() {
    BUILD_COUNT.with(|count| count.set(0));
}

impl CallGraph {
    /// Builds the call graph for a fully analyzed program.
    pub fn build(program: &Program) -> CallGraph {
        BUILD_COUNT.with(|count| count.set(count.get() + 1));
        let mut graph = CallGraph::default();
        graph.add_all(program, |_| true);
        graph.build_reverse_edges();
        graph
    }

    /// M110 S3 (Order 50): the subgraph over the nodes, module bindings and
    /// const regions `keep` admits — the cold half of a graph, recorded with
    /// the world ([`crate::analyzer::PostRecord`]). A kept closure's parent is
    /// kept with it (a closure is cold exactly when its enclosing body is), so
    /// the parent links survive the cut; the reverse edges are rebuilt over
    /// what remains.
    pub fn restricted(&self, keep: impl Fn(Id) -> bool) -> CallGraph {
        let filter_calls = |map: &HashMap<Id, Vec<Call>>| -> HashMap<Id, Vec<Call>> {
            map.iter()
                .filter(|(id, _)| keep(**id))
                .map(|(id, calls)| (*id, calls.clone()))
                .collect()
        };
        let filter_ids = |map: &HashMap<Id, Vec<Id>>| -> HashMap<Id, Vec<Id>> {
            map.iter()
                .filter(|(id, _)| keep(**id))
                .map(|(id, ids)| (*id, ids.clone()))
                .collect()
        };
        let filter_pairs = |map: &HashMap<Id, Vec<(Id, Id)>>| -> HashMap<Id, Vec<(Id, Id)>> {
            map.iter()
                .filter(|(id, _)| keep(**id))
                .map(|(id, pairs)| (*id, pairs.clone()))
                .collect()
        };
        let mut graph = CallGraph {
            calls: filter_calls(&self.calls),
            callers: HashMap::default(),
            closure_parent: self
                .closure_parent
                .iter()
                .filter(|(closure, _)| keep(**closure))
                .map(|(closure, parent)| (*closure, *parent))
                .collect(),
            closure_children: filter_ids(&self.closure_children),
            awaits: self.awaits.iter().copied().filter(|id| keep(*id)).collect(),
            nodes: self
                .nodes
                .iter()
                .copied()
                .filter(|node| keep(node.id()))
                .collect(),
            global_references: filter_pairs(&self.global_references),
            function_references: filter_pairs(&self.function_references),
            initializer_calls: filter_calls(&self.initializer_calls),
            initializer_closures: filter_ids(&self.initializer_closures),
            initializer_awaits: filter_ids(&self.initializer_awaits),
            const_initializer_calls: filter_calls(&self.const_initializer_calls),
            const_initializer_closures: filter_ids(&self.const_initializer_closures),
            const_global_references: filter_pairs(&self.const_global_references),
            const_function_references: filter_pairs(&self.const_function_references),
            const_regions: self
                .const_regions
                .iter()
                .copied()
                .filter(|region| keep(*region))
                .collect(),
        };
        graph.build_reverse_edges();
        graph
    }

    /// M110 S3: adds the nodes, module bindings and const regions `fresh`
    /// admits — the hot set and the entry over a recorded cold graph — walked
    /// from `program` exactly as [`Self::build`] walks them, then rebuilds the
    /// reverse edges and restores the order a clean build lays the nodes and
    /// regions out in, so nothing downstream can tell the two apart.
    pub fn extend(&mut self, program: &Program, fresh: impl Fn(Id) -> bool) {
        BUILD_COUNT.with(|count| count.set(count.get() + 1));
        self.add_all(program, fresh);
        self.build_reverse_edges();
        self.nodes = program
            .functions
            .keys()
            .copied()
            .filter(|id| self.calls.contains_key(id))
            .map(Node::Function)
            .chain(
                program
                    .closures
                    .keys()
                    .copied()
                    .filter(|id| self.calls.contains_key(id))
                    .map(Node::Closure),
            )
            .collect();
        let in_regions: HashSet<Id> = self.const_regions.iter().copied().collect();
        let mut regions: Vec<Id> = Vec::with_capacity(in_regions.len());
        for binding in program.module_level_bindings() {
            if in_regions.contains(&binding) {
                regions.push(binding);
            }
        }
        for region in &program.const_exprs {
            if in_regions.contains(region) && !regions.contains(region) {
                regions.push(*region);
            }
        }
        self.const_regions = regions;
    }

    /// M110 S3: whether a node's or a region's calls name an entity in
    /// `[from, to)` — the ids between the stored world's and the rewrite's
    /// base, which are this analysis's own and no cold node should name.
    pub fn names_entities_in(&self, from: u32, to: u32) -> bool {
        let names = |calls: &HashMap<Id, Vec<Call>>| {
            calls
                .values()
                .flatten()
                .any(|call| call.call_id.0 >= from && call.call_id.0 < to)
        };
        names(&self.calls) || names(&self.initializer_calls) || names(&self.const_initializer_calls)
    }

    /// B635: how many `(node, call)` rows of this graph and `other` the two do
    /// not share — every call list (body, initializer, const initializer)
    /// compared by the node it sits in and the call's id.
    pub fn call_rows_not_shared(&self, other: &CallGraph) -> u64 {
        fn rows(graph: &CallGraph) -> HashSet<(u8, Id, Id)> {
            let mut rows = HashSet::default();
            for (list, calls) in [
                &graph.calls,
                &graph.initializer_calls,
                &graph.const_initializer_calls,
            ]
            .into_iter()
            .enumerate()
            {
                for (node, node_calls) in calls {
                    for call in node_calls {
                        rows.insert((list as u8, *node, call.call_id));
                    }
                }
            }
            rows
        }
        let (ours, theirs) = (rows(self), rows(other));
        (ours.symmetric_difference(&theirs).count()) as u64
    }

    /// M110 S3: renumbers the call entities the recorded rewrite minted —
    /// every call id at or past `from` — onto this analysis's base `to`.
    pub fn remap_minted(&mut self, from: u32, to: u32) {
        if from == to {
            return;
        }
        let remap = |calls: &mut HashMap<Id, Vec<Call>>| {
            for call in calls.values_mut().flatten() {
                if call.call_id.0 >= from {
                    call.call_id = Id(call.call_id.0 - from + to);
                }
            }
        };
        remap(&mut self.calls);
        remap(&mut self.initializer_calls);
        remap(&mut self.const_initializer_calls);
    }

    /// What the graph retains, in bytes — the record's currency (M46).
    pub fn bytes(&self) -> usize {
        let calls: usize = self
            .calls
            .values()
            .chain(self.initializer_calls.values())
            .chain(self.const_initializer_calls.values())
            .map(|calls| {
                std::mem::size_of::<(Id, Vec<Call>)>() + calls.len() * std::mem::size_of::<Call>()
            })
            .sum();
        let callers: usize = self
            .callers
            .values()
            .map(|nodes| {
                std::mem::size_of::<(Id, Vec<Node>)>() + nodes.len() * std::mem::size_of::<Node>()
            })
            .sum();
        let ids: usize = self
            .closure_children
            .values()
            .chain(self.initializer_closures.values())
            .chain(self.initializer_awaits.values())
            .chain(self.const_initializer_closures.values())
            .map(|ids| std::mem::size_of::<(Id, Vec<Id>)>() + ids.len() * std::mem::size_of::<Id>())
            .sum();
        let pairs: usize = self
            .global_references
            .values()
            .chain(self.function_references.values())
            .chain(self.const_global_references.values())
            .chain(self.const_function_references.values())
            .map(|pairs| {
                std::mem::size_of::<(Id, Vec<(Id, Id)>)>()
                    + pairs.len() * std::mem::size_of::<(Id, Id)>()
            })
            .sum();
        let singles = self.nodes.len()
            + self.const_regions.len()
            + self.closure_parent.len() * 2
            + self.awaits.len();
        calls + callers + ids + pairs + singles * std::mem::size_of::<Id>()
    }

    /// The walk [`Self::build`] is made of, over the functions, closures,
    /// module bindings and const regions `admit` names.
    fn add_all(&mut self, program: &Program, admit: impl Fn(Id) -> bool) {
        let graph = self;
        // Built once and reused below — the vector is not free to rebuild
        // (`b33-emission-order.md` §4). Every binding, so a hot node's
        // reference to a cold global is still a global reference.
        let all_bindings = program.module_level_bindings();
        let module_bindings: HashSet<Id> = all_bindings.iter().copied().collect();
        let bindings: Vec<Id> = all_bindings
            .iter()
            .copied()
            .filter(|binding| admit(*binding))
            .collect();
        let const_exprs: HashSet<Id> = program.const_exprs.iter().copied().collect();
        // E189: the shape of the calls that never wired, so the walk below can
        // descend into them exactly as it descends into the ones that did.
        // Empty on a program with no resolution error, which is every program
        // the emitting pipeline ever reaches.
        let unwired: HashMap<Id, (Id, &[Id])> = program
            .unwired_calls
            .iter()
            .map(|(call_id, subject_id, arguments)| (*call_id, (*subject_id, arguments.as_slice())))
            .collect();

        for (id, function) in &program.functions {
            // A signature-only trait method has no body to walk.
            if !function.has_body || !admit(*id) {
                continue;
            }
            graph.add_node(
                Node::Function(*id),
                program,
                &module_bindings,
                &unwired,
                |collector| {
                    collector.walk_all(&function.body.0);
                    collector.walk(function.body.1);
                },
            );
        }

        // Every closure is collected during analysis, so they can be walked as
        // roots directly; the walk of their defining body only records the
        // lexical parent link (it does not descend into the closure).
        for (id, closure) in &program.closures {
            if !admit(*id) {
                continue;
            }
            graph.add_node(
                Node::Closure(*id),
                program,
                &module_bindings,
                &unwired,
                |collector| {
                    collector.walk(closure.return_);
                },
            );
        }

        // Module-level bindings: their initializers are code too — they run
        // (in order) when something reachable references the binding. Collect
        // each initializer's calls, created closures, and references to other
        // bindings, WITHOUT making the binding a `nodes()` entry (async
        // inference keeps its exact node set). A `const`-marked initializer is
        // evaluated by the compile-time interpreter and serialized as a value,
        // so at runtime it is data, not code — skipped.
        for &binding in &bindings {
            let Some(initial) = program
                .variables
                .get(&binding)
                .and_then(|variable| variable.initial)
            else {
                continue;
            };
            let is_const = const_exprs.contains(&initial);
            let mut collector = Collector {
                program,
                globals: &module_bindings,
                calls: Vec::new(),
                nested_closures: Vec::new(),
                global_references: Vec::new(),
                function_references: Vec::new(),
                await_sites: Vec::new(),
                unwired: &unwired,
                visited: HashSet::default(),
            };
            collector.walk(initial);
            // A `const` initializer's edges go to the paint-only maps and
            // NOWHERE else: not `initializer_awaits` (module init is
            // synchronous and a const initializer does not run at run time at
            // all, so an entry there would be a refusal about code that never
            // executes), and not the reverse edges below.
            if is_const {
                graph
                    .const_initializer_calls
                    .insert(binding, collector.calls);
                graph
                    .const_initializer_closures
                    .insert(binding, collector.nested_closures);
                graph
                    .const_global_references
                    .insert(binding, collector.global_references);
                graph
                    .const_function_references
                    .insert(binding, collector.function_references);
                continue;
            }
            graph.initializer_calls.insert(binding, collector.calls);
            graph
                .initializer_awaits
                .insert(binding, collector.await_sites);
            graph
                .initializer_closures
                .insert(binding, collector.nested_closures);
            graph
                .global_references
                .insert(binding, collector.global_references);
            graph
                .function_references
                .insert(binding, collector.function_references);
        }

        // B269: the const REGIONS, which are the paint's roots beside `main`.
        // A module binding's initializer already has its edges above, so the
        // binding itself is the key; every other `const` expression is
        // collected here under its own id. `const_exprs` holds the marked
        // expression ids in the order the walk found them (innermost first for
        // a nest), and re-walking an outer region that contains an inner one
        // costs a second visit of a subtree the const interpreter evaluates
        // twice over anyway.
        let const_initializers: HashSet<Id> = all_bindings
            .iter()
            .filter_map(|binding| {
                let initial = program.variables.get(binding)?.initial?;
                const_exprs.contains(&initial).then_some(initial)
            })
            .collect();
        for &binding in &bindings {
            if graph.const_initializer_calls.contains_key(&binding) {
                graph.const_regions.push(binding);
            }
        }
        for &region in &program.const_exprs {
            if !admit(region)
                || const_initializers.contains(&region)
                || graph.const_regions.contains(&region)
            {
                continue;
            }
            let mut collector = Collector {
                program,
                globals: &module_bindings,
                calls: Vec::new(),
                nested_closures: Vec::new(),
                global_references: Vec::new(),
                function_references: Vec::new(),
                await_sites: Vec::new(),
                unwired: &unwired,
                visited: HashSet::default(),
            };
            collector.walk(region);
            graph
                .const_initializer_calls
                .insert(region, collector.calls);
            graph
                .const_initializer_closures
                .insert(region, collector.nested_closures);
            graph
                .const_global_references
                .insert(region, collector.global_references);
            graph
                .const_function_references
                .insert(region, collector.function_references);
            graph.const_regions.push(region);
        }
    }

    /// Walks one node's body with a fresh collector, recording its forward
    /// edges and the parent link of any closure defined directly inside it.
    fn add_node<'a>(
        &mut self,
        node: Node,
        program: &'a Program,
        module_bindings: &'a HashSet<Id>,
        unwired: &'a HashMap<Id, (Id, &'a [Id])>,
        walk: impl FnOnce(&mut Collector),
    ) {
        self.nodes.push(node);
        let mut collector = Collector {
            program,
            globals: module_bindings,
            calls: Vec::new(),
            nested_closures: Vec::new(),
            global_references: Vec::new(),
            function_references: Vec::new(),
            await_sites: Vec::new(),
            unwired,
            visited: HashSet::default(),
        };
        walk(&mut collector);
        for closure_id in collector.nested_closures {
            self.closure_parent.insert(closure_id, node.id());
            self.closure_children
                .entry(node.id())
                .or_default()
                .push(closure_id);
        }
        if !collector.await_sites.is_empty() {
            self.awaits.insert(node.id());
        }
        self.calls.insert(node.id(), collector.calls);
        self.global_references
            .insert(node.id(), collector.global_references);
        self.function_references
            .insert(node.id(), collector.function_references);
    }

    fn build_reverse_edges(&mut self) {
        let mut callers: HashMap<Id, Vec<Node>> = HashMap::default();
        for node in &self.nodes {
            for call in &self.calls[&node.id()] {
                let callee = match call.target {
                    CallTarget::Function(id) | CallTarget::Closure(id) => id,
                    _ => continue,
                };
                callers.entry(callee).or_default().push(*node);
            }
        }
        self.callers = callers;
    }

    /// The calls a function or closure makes, in source order.
    pub fn calls_of(&self, id: Id) -> &[Call] {
        self.calls.get(&id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The functions and closures that call the given function or closure.
    pub fn callers_of(&self, id: Id) -> &[Node] {
        self.callers.get(&id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The function or closure a closure was lexically defined in, if any.
    pub fn closure_parent_of(&self, closure_id: Id) -> Option<Id> {
        self.closure_parent.get(&closure_id).copied()
    }

    /// The module-level bindings the given node references, as `(reference
    /// expression, binding)` pairs. Keyed by functions, closures, and other
    /// bindings' initializers alike.
    pub fn global_references_of(&self, id: Id) -> &[(Id, Id)] {
        self.global_references
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The functions the given node references as values (coercion sites),
    /// as `(reference expression, function)` pairs.
    pub fn function_references_of(&self, id: Id) -> &[(Id, Id)] {
        self.function_references
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The calls inside a module-level binding's (non-`const`) initializer.
    pub fn initializer_calls_of(&self, id: Id) -> &[Call] {
        self.initializer_calls
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// E124: the calls inside a module-level binding's `const` initializer —
    /// the edges [`initializer_calls_of`](Self::initializer_calls_of)
    /// deliberately does not carry. Only the dead-item paint reads these; see
    /// the field's own note for why they are kept apart.
    pub fn const_initializer_calls_of(&self, id: Id) -> &[Call] {
        self.const_initializer_calls
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// E124: the closures created inside a module-level binding's `const`
    /// initializer.
    pub fn const_initializer_closures_of(&self, id: Id) -> &[Id] {
        self.const_initializer_closures
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// B269: every `const` region of the program — the paint's roots beside
    /// `main`. See [`CallGraph::const_regions`].
    pub fn const_regions(&self) -> &[Id] {
        &self.const_regions
    }

    /// E124: the module-level bindings a `const` initializer references.
    pub fn const_global_references_of(&self, id: Id) -> &[(Id, Id)] {
        self.const_global_references
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// E124: the functions a `const` initializer references as values.
    pub fn const_function_references_of(&self, id: Id) -> &[(Id, Id)] {
        self.const_function_references
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The closures a node creates directly in its body, in build order.
    pub fn closure_children_of(&self, id: Id) -> Option<&[Id]> {
        self.closure_children.get(&id).map(Vec::as_slice)
    }

    /// The closures created inside a module-level binding's (non-`const`)
    /// initializer.
    pub fn initializer_closures_of(&self, id: Id) -> &[Id] {
        self.initializer_closures
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The `await` expressions inside a module-level binding's (non-`const`)
    /// initializer, in source order. An `await` inside a closure the
    /// initializer merely *creates* is not here: the closure is its own unit,
    /// and creating it suspends nothing at load.
    pub fn initializer_awaits_of(&self, id: Id) -> &[Id] {
        self.initializer_awaits
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Everything `node` charges with its execution, as `(successor, site)`
    /// pairs — `site` is the call or reference expression that reaches the
    /// successor (`None` for a closure the node merely creates). One edge
    /// vocabulary: resolved callees and externs, every dispatch candidate of
    /// a trait/generic-bounded call (`async_infer`'s over-approximation), the
    /// module-level bindings the node references (F6 — referencing is what
    /// makes an initializer run), and the closures it creates. Platform
    /// coloring's admission walk and emission's binding reachability both
    /// consume THIS, so "what runs" has a single definition. A call through a
    /// closure *value* charges nothing here — the closure's body was charged
    /// to its creator.
    pub fn successors(&self, program: &Program, node: Id) -> Vec<(Id, Option<Id>)> {
        let mut successors = Vec::new();
        for call in self
            .calls_of(node)
            .iter()
            .chain(self.initializer_calls_of(node))
        {
            match call.target {
                CallTarget::Function(callee)
                | CallTarget::Closure(callee)
                | CallTarget::External(callee) => {
                    successors.push((callee, Some(call.call_id)));
                }
                CallTarget::Variant(_) => {}
                CallTarget::Indirect(IndirectReason::Value) => {}
                CallTarget::Indirect(_) => {
                    for candidate in crate::async_infer::dispatch_candidates(program, call.call_id)
                    {
                        successors.push((candidate, Some(call.call_id)));
                    }
                }
            }
        }
        for (reference, global) in self.global_references_of(node) {
            successors.push((*global, Some(*reference)));
        }
        for (reference, function) in self.function_references_of(node) {
            successors.push((*function, Some(*reference)));
        }
        if let Some(children) = self.closure_children.get(&node) {
            for closure in children {
                successors.push((*closure, None));
            }
        }
        for closure in self.initializer_closures_of(node) {
            successors.push((*closure, None));
        }
        // Synthetic destruction edges (destruction.md §8): a node whose scope
        // drops a resource reaches that resource's `drop` impl(s). The teardown is
        // inserted by the transformer, so reachability can't see it otherwise;
        // this makes a `@process`-needing drop color its owning scopes. The site
        // is the CONSTRUCTION the teardown answers to — the scope exit has no
        // spelling of its own (E98).
        if let Some(drop_methods) = program.drop_call_edges.get(&node) {
            for &(drop_method, site) in drop_methods {
                successors.push((drop_method, site));
            }
        }
        successors
    }

    // (Binding reachability moved to `platform_color::reachable_bindings`,
    // which threads per-instantiation substitutions — admission, emission,
    // and the async-initializer gate all consume that one definition.)

    /// Every code-bearing node, in build order.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// A human-readable listing of the whole graph, for the `-d` debug dump.
    pub fn debug_dump(&self, program: &Program) -> String {
        let mut output = String::new();
        for node in &self.nodes {
            output.push_str(&self.describe_node(*node, program));
            output.push('\n');
            for call in &self.calls[&node.id()] {
                output.push_str("    -> ");
                output.push_str(&self.describe_target(call, program));
                output.push('\n');
            }
            let callers = self.callers_of(node.id());
            if !callers.is_empty() {
                let names = callers
                    .iter()
                    .map(|caller| self.node_label(*caller, program))
                    .collect::<Vec<_>>()
                    .join(", ");
                output.push_str(&format!("    (called by: {names})\n"));
            }
        }
        output
    }

    fn describe_node(&self, node: Node, program: &Program) -> String {
        match node {
            Node::Function(id) => {
                let name = program.functions.get(&id).map(|f| f.name).unwrap_or("?");
                format!("fun {name} (#{})", id.0)
            }
            Node::Closure(id) => match self.closure_parent.get(&id) {
                Some(parent) => {
                    format!("closure #{} (in {})", id.0, self.id_label(*parent, program))
                }
                None => format!("closure #{} (top-level)", id.0),
            },
        }
    }

    fn describe_target(&self, call: &Call, program: &Program) -> String {
        match call.target {
            CallTarget::Function(id) => {
                let name = program.functions.get(&id).map(|f| f.name).unwrap_or("?");
                format!("{name} (#{}) [function]", id.0)
            }
            CallTarget::External(id) => {
                let name = program
                    .external_functions
                    .get(&id)
                    .map(|f| f.name)
                    .unwrap_or("?");
                format!("{name} (#{}) [external]", id.0)
            }
            CallTarget::Closure(id) => format!("closure #{} [closure]", id.0),
            CallTarget::Variant(id) => format!("#{} [variant constructor]", id.0),
            CallTarget::Indirect(reason) => {
                format!("<indirect: {reason:?}> (call #{})", call.call_id.0)
            }
        }
    }

    /// Whether the given function/closure's own body directly contains an
    /// `await` (not inside a nested closure or `async` block).
    pub fn node_awaits(&self, id: Id) -> bool {
        self.awaits.contains(&id)
    }

    fn node_label(&self, node: Node, program: &Program) -> String {
        self.id_label(node.id(), program)
    }

    fn id_label(&self, id: Id, program: &Program) -> String {
        match program.functions.get(&id) {
            Some(function) => format!("{} #{}", function.name, id.0),
            None => format!("closure #{}", id.0),
        }
    }
}

/// Walks the expression tree of a single node, accumulating its call edges and
/// the closures defined directly inside it. Nested functions and closures are
/// recorded but not descended into — each is a node walked from its own root.
struct Collector<'a, 'src> {
    program: &'a Program<'src>,
    /// The program's module-level bindings — a use of one is recorded as a
    /// reference edge rather than descended into (the binding's initializer
    /// is its own collection unit).
    globals: &'a HashSet<Id>,
    calls: Vec<Call>,
    nested_closures: Vec<Id>,
    global_references: Vec<(Id, Id)>,
    function_references: Vec<(Id, Id)>,
    /// The `await` expressions walked in this unit's own body, in source
    /// order. A node only needs to know *whether* it awaits; a module-level
    /// initializer needs the sites themselves, to span its refusal at the
    /// `await` the user wrote.
    await_sites: Vec<Id>,
    /// E189 — the SUBJECT and ARGUMENT entities of the calls that never wired,
    /// by call entity. A call's operands otherwise come out of
    /// `function_calls`, which holds only the calls the solver SELECTED — and
    /// an unwired METHOD call has no `entity_map` entry either, so the walk
    /// stopped at the head of the chain and everything written inside it fell
    /// out of this graph: the nested calls (their owner unrecorded, which reads
    /// back as "entered from outside the graph") and the lexical parent link of
    /// every closure literal among them. Empty for every program that
    /// type-checks.
    unwired: &'a HashMap<Id, (Id, &'a [Id])>,
    visited: HashSet<Id>,
}

impl<'a, 'src> Collector<'a, 'src> {
    fn walk_all(&mut self, ids: &[Id]) {
        for id in ids {
            self.walk(*id);
        }
    }

    fn walk(&mut self, id: Id) {
        // Entity ids form a tree, but guard against any shared sub-expression
        // so a single walk can't loop.
        if !self.visited.insert(id) {
            return;
        }
        // E189: a call the solver never wired. Whether a call RESOLVED says
        // nothing about what it lexically CONTAINS, and this walk is about what
        // it contains — so its operands are walked exactly as a wired call's
        // are. Checked here rather than in the `Expr::Call` arm below because an
        // unwired METHOD call never reaches that arm: the walk records
        // `Expr::Call` when the call WIRES, so a method call that did not has no
        // entity at all and the bail below would end the descent at the head of
        // the chain. The subject is pre-marked exactly as the wired arm marks
        // it, so naming a callee here is not read as taking it as a value.
        if let Some(&(subject_id, arguments)) = self.unwired.get(&id) {
            let subject_names_a_function = match self.program.entity_map.get(&subject_id) {
                Some(Expr::Local(binding)) => self.program.functions.contains_key(binding),
                Some(Expr::Function(_)) => true,
                _ => false,
            };
            if subject_names_a_function {
                self.visited.insert(subject_id);
            }
            self.walk(subject_id);
            self.walk_all(arguments);
        }
        let Some(expr) = self.program.entity_map.get(&id) else {
            return;
        };
        match expr {
            Expr::Call(call_id) => {
                let target = resolve_target(self.program, *call_id);
                self.calls.push(Call {
                    call_id: *call_id,
                    target,
                });
                // The arguments and (for an indirect call) the subject can hold
                // further calls; walk them, but never the resolved callee body.
                if let Some(function_call) = self.program.function_calls.get(call_id) {
                    // A subject that merely NAMES a function (a direct call, a
                    // wired method subject) is not a function VALUE — recording
                    // it as a coercion reference would add a context-free edge
                    // to the callee, defeating the per-instantiation walk (the
                    // call edge above already carries the charge, WITH its
                    // bindings). Pre-mark it visited so the subject walk skips.
                    let subject_names_a_function =
                        match self.program.entity_map.get(&function_call.subject_id) {
                            Some(Expr::Local(binding)) => {
                                self.program.functions.contains_key(binding)
                            }
                            Some(Expr::Function(_)) => true,
                            _ => false,
                        };
                    if subject_names_a_function {
                        self.visited.insert(function_call.subject_id);
                    }
                    self.walk(function_call.subject_id);
                    self.walk_all(&function_call.argument_ids);
                }
            }
            // A nested closure / function is its own node; record the closure's
            // parent link, but don't fold its calls into this node's. An `async`
            // block lowers to such a closure — it's a separate (always-async)
            // node, so its awaits don't make this node async.
            Expr::Closure(closure_id) | Expr::Async(closure_id) => {
                self.nested_closures.push(*closure_id)
            }
            Expr::Ascribe(inner) => self.walk(*inner),
            // An `await` makes this node async; its operand may hold more calls.
            Expr::Await(inner) => {
                self.await_sites.push(id);
                self.walk(*inner);
            }
            // A local binding's calls live in its initializer. A MODULE-LEVEL
            // binding's don't fold in here: using it is recorded as a
            // reference edge, and the initializer is collected once as the
            // binding's own unit (its calls must not inherit this node's
            // async/effect context, nor be re-collected per referencer).
            Expr::Variable(variable_id) => {
                if self.globals.contains(variable_id) {
                    self.global_references.push((id, *variable_id));
                } else if let Some(initial) = self
                    .program
                    .variables
                    .get(variable_id)
                    .and_then(|variable| variable.initial)
                {
                    self.walk(initial);
                }
            }
            // A use of a module-level binding is what makes its initializer
            // run (F6) — an edge, for coloring and emission both. A `Local`
            // can also name a FUNCTION (an import bound to a name, a wired
            // method-call subject): that's a function reference, charged like
            // the `Expr::Function` form below.
            Expr::Local(binding) | Expr::Parameter(binding) => {
                if self.globals.contains(binding) {
                    self.global_references.push((id, *binding));
                } else if self.program.functions.contains_key(binding) {
                    self.function_references.push((id, *binding));
                }
            }
            Expr::Field(subject_id, _, _) | Expr::TupleIndex(subject_id, _, _) => {
                self.walk(*subject_id)
            }
            Expr::Index(subject_id, index_id) => {
                self.walk(*subject_id);
                self.walk(*index_id);
            }
            // B711 S3b: a key literal evaluates its value steps' operands (an
            // entry's is a `hash()` call).
            Expr::Key(steps) => {
                for operand in crate::analyzer::key_operands(steps) {
                    self.walk(operand);
                }
            }
            Expr::TupleComprehension(bindings, body) => {
                for (binder, source) in bindings {
                    self.walk(*binder);
                    self.walk(*source);
                }
                self.walk(*body);
            }
            Expr::Destructure(subject_id, pattern) => {
                self.walk(*subject_id);
                self.walk_pattern(pattern);
            }
            // A function referenced as a VALUE (fn-to-closure coercion,
            // proposal/fn-coercion.md): unlike a closure, it has no creation
            // event for the creator rule to charge, so the reference site is
            // the charge — analogous to a module-level binding's reference.
            // (Later calls through the value stay `Indirect(Value)`.)
            Expr::Function(function_id) => {
                self.function_references.push((id, *function_id));
            }
            Expr::FunctionReturn(Some(value_id)) => self.walk(*value_id),
            Expr::FunctionReturn(None) => {}
            Expr::TryAssert(receiver_id) => self.walk(*receiver_id),
            Expr::Lift(subject_id, _, continuation_id) => {
                self.walk(*subject_id);
                self.walk(*continuation_id);
            }
            Expr::LiftBinder => {}
            // A lift region evaluates its steps (receivers and hoisted
            // pre-`?` material) and its body — all real call/reference
            // surface.
            Expr::LiftRegion(steps, body_id) => {
                for (step_id, _, _) in steps {
                    self.walk(*step_id);
                }
                self.walk(*body_id);
            }
            Expr::Binary(_, lhs, rhs) => {
                self.walk(*lhs);
                self.walk(*rhs);
                // B690: an overloaded operator IS a call — the emitter lowers
                // `a > b` to `PartialOrd::gt`, `a + b` to the impl's `add`,
                // `"v=" + value` (a bounded `T: Display`) to its `to_string` —
                // and an edge this graph does not hold is code nothing walks
                // to. Emission's binding walk is the sharpest consumer: a
                // module `const let` read only inside an operator's impl was
                // never declared, and the first comparison threw
                // `ReferenceError`. Recorded like the iterator protocol's
                // `next` above: anchored at the expression itself, with the
                // same dispatch precedence a call takes.
                if let Some(target) = operator_target(self.program, id) {
                    self.calls.push(Call {
                        call_id: id,
                        target,
                    });
                }
            }
            Expr::Unary(_, operand) | Expr::Reference(operand, _) | Expr::Dereference(operand) => {
                self.walk(*operand)
            }
            Expr::Assignment(target_id, value_id) => {
                self.walk(*target_id);
                self.walk(*value_id);
            }
            Expr::Block((statements, tail)) => {
                self.walk_all(statements);
                self.walk(*tail);
            }
            Expr::For(condition, (statements, tail)) => {
                if let Some(condition) = condition {
                    self.walk(*condition);
                }
                self.walk_all(statements);
                self.walk(*tail);
            }
            Expr::ForEach(iterable, _item, (statements, tail)) => {
                // An iterator-protocol loop calls the resolved `next` on every
                // pass — a real call edge, anchored at the loop itself. It takes
                // the same dispatch precedence as any call site: a loop over a
                // trait-bounded generic (or over `self` in a trait default) is
                // re-dispatched per monomorphized instance, so the concrete
                // callee is not fixed here — and recording the TRAIT's
                // signature-only `next` as a direct target would name a function
                // with no body.
                if let Some(&next_id) = self.program.for_each_next.get(&id) {
                    let target = match self.program.generic_dispatch.get(&id) {
                        Some(GenericDispatch::OnConstraint(..)) => {
                            CallTarget::Indirect(IndirectReason::GenericMember)
                        }
                        Some(GenericDispatch::OnType(..)) => {
                            CallTarget::Indirect(IndirectReason::TraitDispatch)
                        }
                        None => CallTarget::Function(next_id),
                    };
                    self.calls.push(Call {
                        call_id: id,
                        target,
                    });
                }
                self.walk(*iterable);
                self.walk_all(statements);
                self.walk(*tail);
            }
            Expr::If(branch) => self.walk_if(branch),
            Expr::Is(subject_id, pattern) => {
                self.walk(*subject_id);
                self.walk_pattern(pattern);
            }
            Expr::Match(subject_id, legs) => {
                self.walk(*subject_id);
                for leg in legs {
                    self.walk_pattern(&leg.pattern);
                    if let Some(guard) = leg.guard {
                        self.walk(guard);
                    }
                    self.walk(leg.body);
                }
            }
            Expr::List(ids) | Expr::Tuple(ids) => self.walk_all(ids),
            Expr::Repeat(value_id, _) => self.walk(*value_id),
            // `arr.len()` folds to a constant, but its subject still evaluates
            // (a call subject must async-infer and platform-color).
            Expr::ArrayLen(subject_id, _) => self.walk(*subject_id),
            Expr::StructInitializer(_, fields) => {
                for value_id in fields.values() {
                    self.walk(*value_id);
                }
            }
            // Leaves and declarations — nothing nested to charge. Listed
            // explicitly (no catch-all): a NEW `Expr` variant must be
            // classified here, or call/reference collection silently
            // under-sees it — the `Index` blind spot shipped two miscompiles
            // before this list existed.
            Expr::Bool(_)
            | Expr::Enum(_)
            | Expr::EnumVariant(_, _)
            | Expr::Error
            | Expr::ExternalFunction(_)
            | Expr::Generic(_)
            | Expr::Impl(_)
            | Expr::Jump(_)
            | Expr::Module(_)
            | Expr::Null
            | Expr::Number(_, _, _)
            | Expr::LengthValue(_)
            | Expr::String(_)
            | Expr::MultilineString(_)
            | Expr::CallerLocation(_)
            | Expr::Struct(_)
            | Expr::Trait(_)
            | Expr::Void
            | Expr::Macro => {}
        }
    }

    fn walk_if(&mut self, branch: &ExprIfBranch) {
        match branch {
            ExprIfBranch::If(condition, (statements, tail), else_) => {
                self.walk(*condition);
                self.walk_all(statements);
                self.walk(*tail);
                if let Some(else_) = else_ {
                    self.walk_if(else_);
                }
            }
            ExprIfBranch::Else((statements, tail)) => {
                self.walk_all(statements);
                self.walk(*tail);
            }
        }
    }

    fn walk_pattern(&mut self, pattern: &ExprPattern) {
        match pattern {
            ExprPattern::Literal(id) => self.walk(*id),
            ExprPattern::Variant(_, _, sub_patterns) => {
                for sub_pattern in sub_patterns {
                    self.walk_pattern(sub_pattern);
                }
            }
            ExprPattern::Tuple(sub_patterns) => {
                for (sub_pattern, _width) in sub_patterns {
                    self.walk_pattern(sub_pattern);
                }
            }
            ExprPattern::Array(sub_patterns) => {
                for sub_pattern in sub_patterns {
                    self.walk_pattern(sub_pattern);
                }
            }
            ExprPattern::Wildcard | ExprPattern::Binding(_) => {}
        }
    }
}

/// Resolves what a call site invokes, mirroring the transformer's dispatch.
fn resolve_target(program: &Program, call_id: Id) -> CallTarget {
    let Some(function_call) = program.function_calls.get(&call_id) else {
        return CallTarget::Indirect(IndirectReason::Value);
    };
    // Codegen re-dispatches these per monomorphized instance, so the concrete
    // callee isn't fixed at this granularity. The dispatch record is keyed by the
    // call's subject (a `T::member` static accessor / field-projected generic) OR
    // by the call id (an instance method call on a generic-bounded receiver, or an
    // `OnType` re-dispatch) — the transformer checks both, so this must too, or an
    // instance dispatch is mistaken for a direct call to the trait's signature.
    // A124 R3: a call through a trait OBJECT's table reaches whichever
    // implementation the object holds at run time — every implementation of
    // the member is a candidate, exactly as for a bound's dispatch. Recording
    // it as a direct call to the trait's declaration (the member the analyzer
    // resolved) hid every body behind it from the graph: a module-level
    // binding read only by `SignalCell::on_change`, reached only through a
    // `dyn Source`, was pruned from the build and the table's slot threw
    // `ReferenceError` at its first call.
    if program.dyn_method_calls.contains_key(&call_id) {
        return CallTarget::Indirect(IndirectReason::TraitDispatch);
    }
    for key in [call_id, function_call.subject_id] {
        match program.generic_dispatch.get(&key) {
            Some(GenericDispatch::OnConstraint(..)) => {
                return CallTarget::Indirect(IndirectReason::GenericMember);
            }
            Some(GenericDispatch::OnType(..)) => {
                return CallTarget::Indirect(IndirectReason::TraitDispatch);
            }
            None => {}
        }
    }
    match program.entity_map.get(&function_call.subject_id) {
        Some(Expr::Local(target_id)) => classify_target(program, *target_id),
        // An immediately-applied closure literal, `(|| ..)()`.
        Some(Expr::Closure(closure_id)) => CallTarget::Closure(*closure_id),
        // The subject is some other expression (a returned value, a field, the
        // result of another call): an indirect call through that value.
        _ => CallTarget::Indirect(IndirectReason::Value),
    }
}

/// B690: what a binary operator calls, when it calls anything — the three
/// channels the analyzer records and the emitter reads (`transformer.rs`'s
/// `Expr::Binary` arm), in the emitter's precedence:
///
/// - a re-dispatched operator (`generic_dispatch` keyed by the binary — an
///   operand bounded by a trait, a concrete receiver whose operator method is
///   an inherited trait DEFAULT, a `self` operand inside a default body);
/// - a concatenation whose right operand is a bounded generic rendered through
///   its bound's `to_string` (`concat_render_dispatch`, B176) — read by
///   [`crate::async_infer::dispatch_at`] as a dispatch of that member on the
///   constraint;
/// - an operator the operand's own impl declares (`binary_op_dispatch`), a
///   direct call.
///
/// `None` for a native operator, which calls nothing.
fn operator_target(program: &Program, binary_id: Id) -> Option<CallTarget> {
    match program.generic_dispatch.get(&binary_id) {
        Some(GenericDispatch::OnConstraint(..)) => {
            return Some(CallTarget::Indirect(IndirectReason::GenericMember));
        }
        Some(GenericDispatch::OnType(..)) => {
            return Some(CallTarget::Indirect(IndirectReason::TraitDispatch));
        }
        None => {}
    }
    if program.concat_render_dispatch.contains_key(&binary_id) {
        return Some(CallTarget::Indirect(IndirectReason::GenericMember));
    }
    program
        .binary_op_dispatch
        .get(&binary_id)
        .map(|method| CallTarget::Function(*method))
}

/// Classifies the entity a call's `Expr::Local` subject points at.
fn classify_target(program: &Program, target_id: Id) -> CallTarget {
    if program.external_functions.contains_key(&target_id) {
        CallTarget::External(target_id)
    } else if program.functions.contains_key(&target_id) {
        CallTarget::Function(target_id)
    } else if matches!(
        program.entity_map.get(&target_id),
        Some(Expr::EnumVariant(..))
    ) {
        CallTarget::Variant(target_id)
    } else {
        // A variable or parameter holding a function/closure value.
        CallTarget::Indirect(IndirectReason::Value)
    }
}
