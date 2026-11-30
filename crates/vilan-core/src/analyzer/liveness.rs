//! The last-use liveness dataflow — `proposal/lifetimes.md` §6, slice **S2**.
//!
//! One notion, two consumers. This module answers a single question about a
//! program point:
//!
//! > **Is this read of `binding` its LAST use on every path out of here?**
//!
//! Copy elision (rule 2, [`Analyzer::is_elidable_copy`]) consumes it today: a
//! place whose owner is dead at the read donates its storage instead of being
//! deep-copied, because the aliasing that would follow can never be observed.
//! §6's last-use *disposal* (slice S3) consumes the same answer for a drop
//! point, and the loan-extension rule below is built to its strength rather
//! than to elision's, so S3 inherits it whole.
//!
//! **What it replaces.** `reference_count == 1` — a static, whole-program,
//! syntactic *count* of how many times a name was resolved — guarded by
//! `collect_repeatable_interiors`, a set of every id lexically inside a loop or
//! closure. The census (§3 fact 3) priced that test: **25.4% of entities fail
//! it, half of them with exactly two uses** — the read-then-move shape
//! (`f(&xs); mut ys = xs`) a real dataflow wins immediately. Both are deleted;
//! the loop rule below subsumes the interior set, because "live across the back
//! edge" is the question the interior set was approximating, and it asks it
//! *relative to the binding's declaration* — a binding declared INSIDE the loop
//! body is fresh on every iteration, so its last use in the body is a genuine
//! last use, which the lexical set could not see.
//!
//! **The shape.** A backward walk over the same scope-structured tree
//! [`Analyzer::scan_move`] walks forward, one region at a time:
//!
//! - **Regions.** A function body, a closure body, a module body. Each is
//!   walked alone, from an empty live set. A binding used in a region other
//!   than the one that declares it is `opaque` (below) — which is how the
//!   capture rule (§4: a closure captures BINDINGS, not values) and
//!   cross-module reads are both paid for, conservatively and in one rule.
//! - **Sequence.** Statements are walked in REVERSE evaluation order, so a
//!   read sees exactly the set of bindings some later read still wants. Getting
//!   the order wrong is not a precision bug but a soundness one: it would
//!   report the EARLIER of two reads as the last one.
//! - **Branches merge by union** — live if live on any successor path. An `if`
//!   with no `else` unions the fall-through path; a `match` unions every leg.
//! - **Loops carry.** A loop's body is walked from `live-after ∪ carry`, where
//!   `carry` is everything the body itself can still read on a later iteration
//!   (its own live-in, computed by a dry run of this same walk). A `jump`
//!   re-admits the carry, because its target is the loop head or the loop exit
//!   and both are covered by it.
//! - **Loans extend (§6.1).** A view keeps its owner alive to the VIEW's last
//!   use: a read of a view binding marks its origin ROOTS live, through
//!   [`Analyzer::compute_view_origins`] — the fixpoint §6.1 names as the one a
//!   last-use pass consumes unchanged. Elision alone would not need the full
//!   rule; S3's drop placement does, and this is where it lives.
//!
//! **`opaque` — the refusal set.** The walk answers optimistically and then
//! withdraws the answer for any binding it cannot stand behind. A binding is
//! opaque when it is read from more than one region, or from a region other
//! than its declaring one (captures, module globals read by functions); when
//! its declaration was never reached; when the walk did not reach every
//! `Expr::Local` node naming it that exists in the program (the completeness
//! net — a traversal gap becomes a refusal, never a wrong answer); or when it
//! is loaned somewhere the loan cannot be followed (below). Opacity is applied
//! at query time, so one pass suffices.
//!
//! **S3's second answer: [`DropExtent`].** Disposal asks a coarser question
//! than elision does — not "is THIS read the last one?" but "which STATEMENT of
//! the declaring scope holds the last read?", because a `finally` region has to
//! end at a statement boundary (`temporary-drop.md` §6.1's honest floor). The
//! walk therefore also records, for each binding's last read, the chain of
//! enclosing STATEMENTS from the outermost block inward
//! ([`Liveness::statement_stack`]); the transformer picks the element of that
//! chain that is a direct statement of the scope it is emitting, and closes the
//! teardown `finally` after it. Three answers, and the refusals fall back to the
//! law that shipped:
//!
//! - [`DropExtent::Declaration`] — the binding is never read; it drops right
//!   after its own declaration.
//! - [`DropExtent::Statement`] — the chain above.
//! - [`DropExtent::ScopeEnd`] — opaque, or last read in a scope's TAIL (which
//!   *is* the scope's end). Today's law, unchanged.
//!
//! Because a `finally` covers a lexical region, a last read inside a branch
//! yields the BRANCH statement, so the drop lands at the join and every path —
//! taken, not-taken, `ret`, `jump` — releases through the one `finally`
//! (`lifetimes.md` §6.3's drop specialization, flaglessly).
//!
//! **Parameters are walked too** (they reach expression position as
//! `Expr::Local` of the parameter's id), because an `own` resource parameter is
//! one of the three teardown classes §6 moves. They are declared at their
//! function's entry, which a backward walk reaches last. Elision reads their
//! answers for an `own` parameter only (`is_elidable_copy`: the callee owns
//! that storage, R-c); a bare or view parameter is a loan and never donates,
//! and `compute_view_origins` never keys a parameter.

use crate::fx::{FxHashMap as HashMap, FxHashSet as HashSet};
use crate::id::Id;

use super::{Analyzer, Expr, ExprIfBranch, ExprPattern, ModuleTables, SourceId};

/// Where a binding's teardown region ENDS (`lifetimes.md` §6, slice S3).
///
/// The transformer turns this into the point at which the drop `finally`
/// closes. Every variant is a STATEMENT boundary, because that is what a
/// `try`/`finally` can be cut at.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DropExtent {
    /// The binding is never read: it drops immediately after its own
    /// declaration. This is the shape that fixes the serve-forever `main` —
    /// a handle nothing reads again is released now, not at a scope end that
    /// never arrives.
    Declaration,
    /// The last read sits inside this chain of enclosing statements, outermost
    /// first. The consumer picks the element that is a direct statement of the
    /// scope it is emitting and closes the region after it.
    Statement(Vec<Id>),
    /// The declaring scope's end — the law `destruction.md` §5 shipped, kept
    /// for an opaque binding (the refusal set) and for a last read in a scope's
    /// tail, where the two answers coincide anyway.
    ScopeEnd,
}

/// The dataflow's answer, keyed by USE SITE (an `Expr::Local` expression id).
///
/// Empty by default — an analyzer that has not run the pass elides nothing and
/// drops nothing early, which is the safe direction on both counts.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct LastUse {
    /// Every read that is the last use of its binding on every path out of it.
    last_uses: HashSet<Id>,
    /// Bindings the pass refuses to answer for (see the module doc).
    opaque: HashSet<Id>,
    /// Per binding, the enclosing-statement chain of its LAST read (outermost
    /// first). Absent = never read. Empty = read in a scope's tail.
    last_use_statements: HashMap<Id, Vec<Id>>,
    /// Per binding, the enclosing-statement chain of its DECLARATION. Every
    /// declaring form feeds it — `let`, a destructure, an `is` capture that
    /// binds into the surrounding scope, a `for` item — so the consumer can ask
    /// "which statement of this block brings this name into existence?" without
    /// enumerating the forms.
    declaration_statements: HashMap<Id, Vec<Id>>,
    /// Bindings with a read the walk never reached (the completeness net). The
    /// only refusal the SYNTACTIC answer honours: a chain it did not see every
    /// read of cannot be trusted to name the last one.
    unreached: HashSet<Id>,
    /// M19 T1b: the opacity this WALK derived — `conflicted` plus the
    /// completeness net's `unreached` — before the two whole-program merges
    /// below it (`collect_unfollowable_loans` and the view-origin closure).
    ///
    /// Only this half is recorded. The other two are scans over
    /// `expr_id_to_expr_map` that run on every analysis whether or not a module
    /// was reused, and they can be reached from the ENTRY's own expressions —
    /// a buffer that hands a module's binding to a retaining callee makes that
    /// binding opaque. Recording the merged set would remember one entry's
    /// loans as if they were the module's, and the next keystroke would restore
    /// an opacity its own text no longer justifies.
    derived_opaque: HashSet<Id>,
    /// M19 T1b: bindings this walk touched from a region belonging to a
    /// DIFFERENT source — a module-level binding read by the entry, or a view
    /// root the loan-extension rule reached across a file boundary.
    ///
    /// Their answers are not the declaring module's own: `use_region` and the
    /// statement chains are first-wins across regions, so which one is recorded
    /// depends on the buffer being edited. They are excluded from the record,
    /// and a restoring analysis derives them exactly as a full one does — the
    /// live walk sees the foreign read, finds no declaration region for it, and
    /// marks it opaque, which is what the full walk concludes too.
    foreign_touched: HashSet<Id>,
    /// M110 S7b: the cross-file touches as `(region, binding)` pairs, filed
    /// under the READING region's record (`record_rows`).
    foreign_reads: Vec<(Id, Id)>,
}

impl LastUse {
    /// Whether the read at `use_id` is `binding_id`'s last use on every path —
    /// the question rule 2 and (later) §6's drop placement both ask.
    pub(super) fn is_last_use(&self, use_id: Id, binding_id: Id) -> bool {
        !self.opaque.contains(&binding_id) && self.last_uses.contains(&use_id)
    }

    /// Whether the pass REFUSES to answer for `binding_id` — the module doc's
    /// opacity set, asked directly.
    ///
    /// B267's cell-aware elision asks this rather than `is_last_use`, and the
    /// difference is the point. A read of a `Shared` slot has no dying source
    /// to donate storage: the cell outlives the binding, so what the elision
    /// needs is not "is this read the last one?" but "did the walk survey every
    /// read of the BINDING, from one region?" — because a binding some other
    /// region also reads (a closure capture, §4) can be read after the analysis
    /// has stopped looking, and the cell's storage would still be under it.
    pub(super) fn is_opaque(&self, binding_id: Id) -> bool {
        self.opaque.contains(&binding_id)
    }

    /// Where `binding_id`'s teardown region ends — §6's disposal answer.
    /// An opaque binding falls back to the scope end it has always had; the
    /// pass never guesses a drop point it cannot stand behind.
    pub(super) fn drop_extent(&self, binding_id: Id) -> DropExtent {
        if self.opaque.contains(&binding_id) {
            return DropExtent::ScopeEnd;
        }
        self.syntactic_extent(binding_id)
    }

    /// The same coordinate asked SYNTACTICALLY — the last statement that
    /// mentions the name, with opacity ignored.
    ///
    /// This is the question emitted JS *scoping* asks, and it is a different
    /// question from disposal's. A `const` declared inside a `try` dies at that
    /// block's brace, so a teardown region may not close while a name declared
    /// inside it is still read afterwards — whether or not the dataflow can
    /// say anything about that name's liveness. Opacity is a claim about when a
    /// value may be destroyed; block scope is a claim about where a name can be
    /// written down, and only the completeness net (a read the walk never saw)
    /// can make the syntactic answer wrong.
    pub(super) fn syntactic_extent(&self, binding_id: Id) -> DropExtent {
        if self.unreached.contains(&binding_id) {
            return DropExtent::ScopeEnd;
        }
        match self.last_use_statements.get(&binding_id) {
            None => DropExtent::Declaration,
            Some(chain) if chain.is_empty() => DropExtent::ScopeEnd,
            Some(chain) => DropExtent::Statement(chain.clone()),
        }
    }

    /// Per declaring STATEMENT, the syntactic extents of the bindings it brings
    /// into existence — what a teardown region must cover before it may close,
    /// because those names live in the emitted block the region becomes.
    ///
    /// Keyed on the INNERMOST enclosing statement — the direct statement of the
    /// block the binding is declared in, which is the coordinate the consumer
    /// holds. The transformer widens one emitted region at a time and asks the
    /// question per statement of THAT region, at whatever depth it sits: "does
    /// this statement put a name into the block I am about to wrap?" Only a
    /// statement's own declarations do — a name declared inside a nested
    /// construct is scoped to it and cannot be read outside it — so the direct
    /// statement is the only key that ever answers, and it answers at every
    /// depth. Keying the outermost statement instead answered only for a
    /// one-element chain, which is why the widening was live at a body's top
    /// level and dead inside every `if` arm, `match` leg, loop body and nested
    /// block (B159: the trapped `const` was a released `ReferenceError`).
    ///
    /// A binding declared in a scope's tail, or at a function's entry (a
    /// parameter), keys nothing — neither can be read past a statement region.
    pub(super) fn declared_binding_extents(&self) -> HashMap<Id, Vec<DropExtent>> {
        let mut declared: HashMap<Id, Vec<DropExtent>> = HashMap::default();
        for (binding_id, chain) in &self.declaration_statements {
            let Some(statement) = chain.last().copied() else {
                continue;
            };
            declared
                .entry(statement)
                .or_default()
                .push(self.syntactic_extent(*binding_id));
        }
        declared
    }

    /// Run the pass over every region of the program.
    pub(super) fn compute(analyzer: &Analyzer<'_>) -> Self {
        let view_origins = analyzer.view_origins().clone();
        // M19 T1b: a reused module's rows come back verbatim and its regions
        // are not walked. The seed goes in FIRST, so `or_insert_with` on a
        // statement chain keeps the restored answer if a live region also
        // reaches the binding — the two agree, since the module's text and the
        // world around it are the same bytes the record was derived from.
        let restored = &analyzer.restored_tables;
        let mut walk = Liveness {
            analyzer,
            view_origins: &view_origins,
            live: HashSet::default(),
            repeat_carry: None,
            dry: false,
            region: Id(0),
            region_source: None,
            last_uses: restored.last_uses.clone(),
            statement_stack: Vec::new(),
            last_use_statements: restored.last_use_statements.clone(),
            declaration_statements: restored.declaration_statements.clone(),
            walked_uses: HashMap::default(),
            use_region: HashMap::default(),
            declaration_region: HashMap::default(),
            conflicted: restored.last_use_opaque.clone(),
            foreign_touched: HashSet::default(),
            foreign_reads: Vec::new(),
        };

        // Function bodies. A nested `fun` is a region of its own and is not
        // descended into from its enclosing body, exactly as the call graph's
        // traversal treats it.
        for function in analyzer.functions.values() {
            if function.has_body && !analyzer.table_entity(function.id) {
                walk.enter(function.id);
                walk.walk_block(&function.body.0, function.body.1);
                // Parameters come into existence at the body's entry, which a
                // BACKWARD walk reaches last — an `own` resource parameter is
                // one of §6's three teardown classes and needs the same
                // declaration kill every local gets.
                for parameter_id in &function.parameters {
                    walk.record_declaration(*parameter_id);
                }
            }
        }
        // Module bodies (module-level bindings live here; a function READING
        // one crosses regions and is refused below).
        for module in analyzer.modules.values() {
            if analyzer.table_entity(module.id) {
                continue;
            }
            walk.enter(module.id);
            walk.walk_block(&module.body.0, module.body.1);
        }
        // Closure bodies. Their own root, at their own loop depth — an
        // enclosing loop does not repeat a closure invocation — and their
        // parameter destructures run before the body, so they are walked after
        // it going backward.
        for closure in analyzer.closures.values() {
            if analyzer.table_entity(closure.id) {
                continue;
            }
            walk.enter(closure.id);
            walk.walk(closure.return_);
            for destructure_id in closure.parameter_destructures.iter().rev() {
                walk.walk(*destructure_id);
            }
        }

        let mut opaque = walk.conflicted;
        // The completeness net's own half, kept separate: it is the ONE refusal
        // the syntactic answer honours (see [`LastUse::syntactic_extent`]).
        let mut unreached: HashSet<Id> = restored.last_use_unreached.clone();
        opaque.extend(unreached.iter().copied());
        // The completeness net: every `Expr::Local` naming a variable that
        // exists in the program must have been REACHED by the walk. A form the
        // traversal does not know about would otherwise hide a use and turn a
        // live binding into a reported last use — the one wrong answer this
        // pass must never give. A gap costs elisions, never correctness.
        // M19 T1b: a reused module's reads were not walked because its answer
        // was restored, so the net has nothing to prove about them. M110 S7b:
        // the LIVE reads only, walked (`live_table_entries`); a restored
        // region's read of a binding that is live this analysis (a reused
        // module reading a dirty module's binding) comes back as a
        // `foreign_reads` row of the restored region and is marked below.
        for (expr_id, expr) in analyzer
            .live_table_entries_where(&analyzer.expr_id_to_expr_map, |expr| {
                matches!(expr, Expr::Local(_))
            })
        {
            let Expr::Local(binding_id) = expr else {
                continue;
            };
            if !analyzer.variables.contains_key(binding_id)
                && !analyzer.parameters.contains_key(binding_id)
            {
                continue;
            }
            let reached = walk
                .walked_uses
                .get(binding_id)
                .is_some_and(|sites| sites.contains(expr_id));
            if !reached {
                opaque.insert(*binding_id);
                unreached.insert(*binding_id);
            }
        }
        // M110 S7b: a restored region's cross-file read of a binding that is
        // live this analysis — the walk could not see the read (the region was
        // not walked), and a full analysis marks such a binding opaque.
        for binding_id in &restored.foreign_reads {
            if !analyzer.table_entity(*binding_id) {
                opaque.insert(*binding_id);
                unreached.insert(*binding_id);
            }
        }
        // A binding whose declaration the walk never reached, or that is read
        // outside the region declaring it.
        for binding_id in walk.walked_uses.keys() {
            match (
                walk.declaration_region.get(binding_id),
                walk.use_region.get(binding_id),
            ) {
                (Some(declared), Some(used)) if declared == used => {}
                _ => {
                    opaque.insert(*binding_id);
                }
            }
        }
        // M19 T1b: the walk's own verdict, snapshotted before the two
        // whole-program merges below add to it (see `derived_opaque`).
        let derived_opaque = opaque.clone();
        analyzer.collect_unfollowable_loans(&view_origins, &mut opaque);
        // A view the pass cannot answer for drags its owners down with it: the
        // extension rule is only as good as the view's own liveness. Views copy
        // between locals, so this closes over the origin relation.
        loop {
            let mut changed = false;
            for (view_id, roots) in &view_origins {
                if !opaque.contains(view_id) {
                    continue;
                }
                for root in roots {
                    changed |= opaque.insert(*root);
                }
            }
            if !changed {
                break;
            }
        }

        LastUse {
            last_uses: walk.last_uses,
            opaque,
            last_use_statements: walk.last_use_statements,
            declaration_statements: walk.declaration_statements,
            unreached,
            derived_opaque,
            foreign_touched: walk.foreign_touched,
            foreign_reads: walk.foreign_reads,
        }
    }

    /// Partitions the rows this pass DERIVED into the per-module slices M19
    /// T1b records (`per-module-analysis-reuse.md` §3.3, class D).
    ///
    /// Two exclusions and both are load-bearing. A source already in
    /// `skip` was RESTORED, not derived, so its record stands and must not be
    /// rewritten from a copy of itself. And a binding in
    /// [`Self::foreign_touched`] was reached from another file's region, so its
    /// answer belongs to that analysis's entry and not to the module — the same
    /// rule T1's `reaches_outside_the_world` applies to a diagnostic.
    pub(super) fn record_rows(
        &self,
        analyzer: &Analyzer<'_>,
        slice_of: &dyn Fn(&Analyzer<'_>, Id) -> Option<u32>,
        into: &mut HashMap<u32, ModuleTables>,
    ) {
        // `slice_of` names the record a row is filed under — a source index
        // (M19 T1b) or an item window (M110 S7); a binding a LIVE region
        // touched is nobody's row.
        let file = |analyzer: &Analyzer<'_>, id: Id| -> Option<u32> {
            if self.foreign_touched.contains(&id) {
                return None;
            }
            slice_of(analyzer, id)
        };
        for use_id in &self.last_uses {
            if let Some(source) = file(analyzer, *use_id) {
                into.entry(source).or_default().last_uses.push(*use_id);
            }
        }
        for binding_id in &self.derived_opaque {
            if let Some(source) = file(analyzer, *binding_id) {
                into.entry(source)
                    .or_default()
                    .last_use_opaque
                    .push(*binding_id);
            }
        }
        for binding_id in &self.unreached {
            if let Some(source) = file(analyzer, *binding_id) {
                into.entry(source)
                    .or_default()
                    .last_use_unreached
                    .push(*binding_id);
            }
        }
        for (binding_id, chain) in &self.last_use_statements {
            if let Some(source) = file(analyzer, *binding_id) {
                into.entry(source)
                    .or_default()
                    .last_use_statements
                    .push((*binding_id, chain.clone()));
            }
        }
        for (binding_id, chain) in &self.declaration_statements {
            if let Some(source) = file(analyzer, *binding_id) {
                into.entry(source)
                    .or_default()
                    .declaration_statements
                    .push((*binding_id, chain.clone()));
            }
        }
        // M110 S7b: filed under the READING region, which is the record's
        // own; the binding is the other file's (a prefix id on a hit).
        for (region, binding_id) in &self.foreign_reads {
            if let Some(source) = slice_of(analyzer, *region) {
                into.entry(source)
                    .or_default()
                    .foreign_reads
                    .push((*region, *binding_id));
            }
        }
    }
}

/// The backward walk's state for one region.
struct Liveness<'a, 'src> {
    analyzer: &'a Analyzer<'src>,
    view_origins: &'a HashMap<Id, Vec<Id>>,
    /// The bindings live at the point the walk has reached — i.e. read by
    /// something the walk has ALREADY visited, which is everything that runs
    /// after this point on some path.
    live: HashSet<Id>,
    /// The innermost enclosing loop's live set at its head, re-admitted by a
    /// `jump` (whose target is that head, or the loop's exit — covered by it).
    repeat_carry: Option<HashSet<Id>>,
    /// A dry run computing a loop's carry set: the `live` transfer is real,
    /// the ANSWERS are not recorded.
    dry: bool,
    /// The region root the walk is inside (a function, module or closure id).
    region: Id,
    /// M19 T1b: the file that region belongs to, resolved once per region
    /// rather than once per read.
    region_source: Option<SourceId>,
    last_uses: HashSet<Id>,
    /// The chain of block STATEMENTS the walk is inside, outermost first — the
    /// statement-boundary coordinate a `finally` region can be cut at.
    statement_stack: Vec<Id>,
    /// Per binding, the statement chain of its LAST read. The walk runs
    /// backward, so the FIRST chain recorded is the last one in program order
    /// and later writes are dropped.
    last_use_statements: HashMap<Id, Vec<Id>>,
    /// Per binding, the statement chain of its DECLARATION.
    declaration_statements: HashMap<Id, Vec<Id>>,
    /// Every read site the walk reached, per binding — the completeness net.
    walked_uses: HashMap<Id, HashSet<Id>>,
    use_region: HashMap<Id, Id>,
    declaration_region: HashMap<Id, Id>,
    /// Bindings read from two regions, or declared twice.
    conflicted: HashSet<Id>,
    /// M19 T1b: bindings touched from a region of another file.
    foreign_touched: HashSet<Id>,
    /// M110 S7b: the same touches as `(region, binding)` pairs — the row a
    /// region's record keeps so that, when the region is restored and the
    /// binding is live, the net below still marks the binding opaque.
    foreign_reads: Vec<(Id, Id)>,
}

impl Liveness<'_, '_> {
    /// Start a fresh region: nothing is live at a body's end.
    fn enter(&mut self, region: Id) {
        self.region = region;
        self.region_source = self.analyzer.source_of_id(region);
        self.live.clear();
        self.repeat_carry = None;
        self.statement_stack.clear();
    }

    /// M19 T1b: record a touch of `binding_id` from a region belonging to
    /// another file. Every write this walk makes about such a binding is
    /// first-wins across regions and therefore depends on which buffer was
    /// being edited, so the record refuses it and the next analysis derives it
    /// live.
    fn note_touch(&mut self, binding_id: Id) {
        if self.analyzer.source_of_id(binding_id) != self.region_source {
            self.foreign_touched.insert(binding_id);
            self.foreign_reads.push((self.region, binding_id));
        }
    }

    /// Remember where `binding_id`'s last read sits, as a statement chain. The
    /// walk is backward, so the first answer recorded is the last read in
    /// program order — `or_insert_with` is the "latest wins" it looks like the
    /// opposite of.
    fn record_statement_chain(&mut self, binding_id: Id) {
        if self.dry {
            return;
        }
        self.note_touch(binding_id);
        self.last_use_statements
            .entry(binding_id)
            .or_insert_with(|| self.statement_stack.clone());
    }

    /// A read of `binding_id` at `use_id`. Records the answer, then marks the
    /// binding (and, for a view, its owners — §6.1) live for everything the
    /// walk reaches next, which is everything that runs BEFORE this point.
    fn record_use(&mut self, use_id: Id, binding_id: Id) {
        if !self.dry {
            if !self.live.contains(&binding_id) {
                self.last_uses.insert(use_id);
            }
            match self.use_region.get(&binding_id) {
                Some(region) if *region != self.region => {
                    self.conflicted.insert(binding_id);
                }
                Some(_) => {}
                None => {
                    self.use_region.insert(binding_id, self.region);
                }
            }
            self.walked_uses
                .entry(binding_id)
                .or_default()
                .insert(use_id);
        }
        self.record_statement_chain(binding_id);
        self.live.insert(binding_id);
        // §6.1, the loan-extension rule: a `borrows` projection extends its
        // owner's last use to the last use of any view rooted at it. Reading
        // the VIEW is therefore a read of every root it projects from — for the
        // drop point as much as for liveness, or the owner would be torn down
        // under a live projection (the one unsoundness shape §6.1 names).
        if let Some(roots) = self.view_origins.get(&binding_id).cloned() {
            for root in roots {
                self.record_statement_chain(root);
                self.live.insert(root);
            }
        }
    }

    /// A binding comes into existence here: it is dead everywhere before this
    /// point, which is what makes a use inside a loop body of a binding the
    /// body itself declares a genuine last use.
    fn record_declaration(&mut self, binding_id: Id) {
        if !self.dry {
            self.note_touch(binding_id);
            self.declaration_statements
                .entry(binding_id)
                .or_insert_with(|| self.statement_stack.clone());
            match self.declaration_region.get(&binding_id) {
                Some(_) => {
                    self.conflicted.insert(binding_id);
                }
                None => {
                    self.declaration_region.insert(binding_id, self.region);
                }
            }
        }
        self.live.remove(&binding_id);
    }

    /// Statements, then the tail — backward, so the tail first. A statement
    /// that IS a `ret` makes everything after it unreachable, which is what
    /// lets the guard-clause shape (`if bad { ret e }; …`) answer per path.
    fn walk_block(&mut self, statements: &[Id], tail: Id) {
        // The tail is not a statement: a read there is a read at the scope's
        // END, which is exactly `DropExtent::ScopeEnd` and is recorded as the
        // empty chain by leaving the stack alone.
        self.walk(tail);
        for statement_id in statements.iter().rev() {
            if matches!(
                self.analyzer.expr_id_to_expr_map.get(statement_id),
                Some(Expr::FunctionReturn(_))
            ) {
                self.live.clear();
            }
            self.statement_stack.push(*statement_id);
            self.walk(*statement_id);
            self.statement_stack.pop();
        }
    }

    /// Run `body` over a loop's interior with nothing live, yielding its own
    /// live-in — every binding the body can still read on a LATER iteration.
    /// The dry flag suppresses the answers; only the `live` transfer is real.
    fn carry_of(&mut self, condition: Option<Id>, statements: &[Id], tail: Id) -> HashSet<Id> {
        let saved_live = std::mem::take(&mut self.live);
        let saved_repeat = self.repeat_carry.take();
        let was_dry = std::mem::replace(&mut self.dry, true);
        self.walk_block(statements, tail);
        if let Some(condition) = condition {
            self.walk(condition);
        }
        self.dry = was_dry;
        self.repeat_carry = saved_repeat;
        std::mem::replace(&mut self.live, saved_live)
    }

    /// The body of a loop-shaped form: seeded with the back edge's carry, and
    /// publishing that seed for any `jump` inside it.
    fn walk_repeat(&mut self, condition: Option<Id>, statements: &[Id], tail: Id) {
        if self.dry {
            // Already computing an outer carry — a plain walk of the interior
            // is exactly the union this is asked for, and re-deriving the
            // inner carry here would cost a pass per nesting level.
            self.walk_block(statements, tail);
            if let Some(condition) = condition {
                self.walk(condition);
            }
            return;
        }
        let live_after = self.live.clone();
        let carry = self.carry_of(condition, statements, tail);
        self.live.extend(carry);
        let saved_repeat = self.repeat_carry.replace(self.live.clone());
        self.walk_block(statements, tail);
        if let Some(condition) = condition {
            self.walk(condition);
        }
        self.repeat_carry = saved_repeat;
        // A loop may run zero times, so everything live after it is live before.
        self.live.extend(live_after);
    }

    /// Declarations a pattern makes, and the literal expressions it tests
    /// against. Backward: the captures come into existence at the test, so they
    /// are killed here, and the literals are read here.
    fn walk_pattern(&mut self, pattern: &ExprPattern) {
        match pattern {
            ExprPattern::Wildcard => {}
            ExprPattern::Binding(capture_id) => {
                self.record_declaration(*capture_id);
            }
            ExprPattern::Variant(_, _, payload) => {
                for sub_pattern in payload {
                    self.walk_pattern(sub_pattern);
                }
            }
            ExprPattern::Tuple(elements) => {
                for (sub_pattern, _) in elements {
                    self.walk_pattern(sub_pattern);
                }
            }
            ExprPattern::Array(elements) => {
                for sub_pattern in elements {
                    self.walk_pattern(sub_pattern);
                }
            }
            ExprPattern::Literal(value_id) => {
                self.walk(*value_id);
            }
        }
    }

    /// One expression, backward. Sub-expressions are visited in REVERSE
    /// evaluation order throughout — see the module doc on why that is a
    /// soundness property and not a precision one.
    fn walk(&mut self, expr_id: Id) {
        let Some(expr) = self.analyzer.expr_id_to_expr_map.get(&expr_id).cloned() else {
            return;
        };
        match expr {
            // --- the leaves that matter ---
            Expr::Local(binding_id) => {
                // A `Local` also names functions, enums and modules; only a
                // value binding — a local or a PARAMETER, which reaches
                // expression position under this same node — has liveness.
                if self.analyzer.variables.contains_key(&binding_id)
                    || self.analyzer.parameters.contains_key(&binding_id)
                {
                    self.record_use(expr_id, binding_id);
                }
            }
            Expr::Variable(variable_id) => {
                self.record_declaration(variable_id);
                if let Some(initial) = self
                    .analyzer
                    .variables
                    .get(&variable_id)
                    .and_then(|variable| variable.initial)
                {
                    self.walk(initial);
                }
            }
            Expr::Destructure(value_id, pattern) => {
                self.walk_pattern(&pattern);
                self.walk(value_id);
            }
            Expr::Is(subject_id, pattern) => {
                // `x is Some(let v)` binds into the SURROUNDING scope, so the
                // capture is declared here and read by whatever follows.
                self.walk_pattern(&pattern);
                self.walk(subject_id);
            }

            // --- places ---
            Expr::Field(subject_id, _, _) | Expr::TupleIndex(subject_id, _, _) => {
                self.walk(subject_id);
            }
            Expr::Index(subject_id, index_id) => {
                self.walk(index_id);
                self.walk(subject_id);
            }
            // B711 S3b: a key literal reads its value steps' operands.
            Expr::Key(steps) => {
                for operand in crate::analyzer::key_operands(&steps) {
                    self.walk(operand);
                }
            }
            Expr::Reference(operand_id, _) | Expr::Dereference(operand_id) => {
                self.walk(operand_id);
            }
            Expr::ArrayLen(subject_id, _) => {
                self.walk(subject_id);
            }

            // --- calls and constructions ---
            Expr::Call(call_id) => {
                let Some(function_call) = self.analyzer.function_calls.get(&call_id).cloned()
                else {
                    return;
                };
                for argument_id in function_call.argument_ids.iter().rev() {
                    self.walk(*argument_id);
                }
                self.walk(function_call.subject_id);
            }
            Expr::StructInitializer(_, fields) => {
                for value_id in fields.values().rev() {
                    self.walk(*value_id);
                }
            }
            Expr::List(element_ids) | Expr::Tuple(element_ids) => {
                for element_id in element_ids.iter().rev() {
                    self.walk(*element_id);
                }
            }
            // `[value; n]` writes the value into every slot, so a read there
            // repeats exactly as a loop body's does.
            Expr::Repeat(value_id, _length) => {
                self.walk_repeat(None, &[], value_id);
            }

            // --- assignment ---
            // A write to a binding is treated as a READ of it and does not
            // kill: the elision question is about the VALUE side, and a killed
            // target would have to prove the emitted write rebinds rather than
            // mutates through a box. Conservative in the refusing direction.
            Expr::Assignment(target_id, value_id) => {
                self.walk(target_id);
                self.walk(value_id);
            }

            // --- control flow ---
            Expr::Block((statements, tail)) => {
                self.walk_block(&statements, tail);
            }
            Expr::If(branch) => {
                self.walk_if(&branch);
            }
            Expr::Match(subject_id, legs) => {
                let live_after = std::mem::take(&mut self.live);
                let mut merged = live_after.clone();
                for leg in &legs {
                    self.live.clone_from(&live_after);
                    self.walk(leg.body);
                    if let Some(guard_id) = leg.guard {
                        self.walk(guard_id);
                    }
                    self.walk_pattern(&leg.pattern);
                    merged.extend(self.live.iter().copied());
                }
                self.live = merged;
                self.walk(subject_id);
            }
            Expr::For(condition, (statements, tail)) => {
                self.walk_repeat(condition, &statements, tail);
            }
            Expr::ForEach(iterable_id, item, (statements, tail)) => {
                self.walk_repeat(None, &statements, tail);
                // The element binding is fresh on every iteration, declared at
                // the top of the body — inside the repeat, before the iterable.
                if let Some(item_id) = item {
                    self.record_declaration(item_id);
                }
                self.walk(iterable_id);
            }
            // A tuple comprehension UNROLLS: one body per element, all from the
            // same expression ids, so a read there repeats like a loop's.
            Expr::TupleComprehension(bindings, body_id) => {
                self.walk_repeat(None, &[], body_id);
                for (binder_id, source_id) in bindings.iter().rev() {
                    self.record_declaration(*binder_id);
                    self.walk(*source_id);
                }
            }
            Expr::FunctionReturn(Some(value_id)) => {
                self.walk(value_id);
            }
            Expr::FunctionReturn(None) => {}
            // `jump break` / `jump continue`: the successor is the loop's exit
            // or its head, and the carry covers both.
            Expr::Jump(_) => {
                if let Some(carry) = self.repeat_carry.clone() {
                    self.live.extend(carry);
                }
            }

            // --- pass-through ---
            Expr::Await(inner_id) | Expr::TryAssert(inner_id) | Expr::Ascribe(inner_id) => {
                self.walk(inner_id);
            }
            Expr::Unary(_, operand_id) => {
                self.walk(operand_id);
            }
            Expr::Binary(_, left_id, right_id) => {
                self.walk(right_id);
                self.walk(left_id);
            }
            Expr::Lift(subject_id, _binder, continuation_id) => {
                self.walk(continuation_id);
                self.walk(subject_id);
            }
            Expr::LiftRegion(steps, body_id) => {
                self.walk(body_id);
                for (step_id, _binder, _is_split) in steps.iter().rev() {
                    self.walk(*step_id);
                }
            }

            // A closure body is its OWN region (the capture rule, §4): the
            // bindings it reads are read from another region and are refused
            // wholesale, so descending here would double-count them.
            Expr::Closure(_)
            | Expr::Async(_)
            // Declarations and non-value leaves.
            | Expr::Bool(_)
            | Expr::Number(_, _, _)
            | Expr::LengthValue(_)
            | Expr::String(_)
            | Expr::MultilineString(_)
            | Expr::CallerLocation(_)
            | Expr::Null
            | Expr::Void
            | Expr::Error
            | Expr::LiftBinder
            | Expr::EnumVariant(_, _)
            | Expr::Generic(_)
            | Expr::Struct(_)
            | Expr::Enum(_)
            | Expr::Impl(_)
            | Expr::Function(_)
            | Expr::Module(_)
            | Expr::Trait(_)
            | Expr::Macro
            | Expr::Parameter(_)
            | Expr::ExternalFunction(_) => {}
        }
    }

    /// An `if` chain, backward: every arm from the same live-out, merged by
    /// union, then the condition (which runs before all of them, and may itself
    /// declare — `if x is Some(let v)`).
    fn walk_if(&mut self, branch: &ExprIfBranch) {
        match branch {
            ExprIfBranch::If(condition_id, (statements, tail), else_branch) => {
                let live_after = std::mem::take(&mut self.live);
                self.live.clone_from(&live_after);
                self.walk_block(statements, *tail);
                let mut merged = std::mem::take(&mut self.live);
                match else_branch {
                    Some(next) => {
                        self.live.clone_from(&live_after);
                        self.walk_if(next);
                        merged.extend(self.live.iter().copied());
                    }
                    // No `else`: the fall-through path is a successor too.
                    None => merged.extend(live_after.iter().copied()),
                }
                self.live = merged;
                self.walk(*condition_id);
            }
            ExprIfBranch::Else((statements, tail)) => {
                self.walk_block(statements, *tail);
            }
        }
    }
}

impl Analyzer<'_> {
    /// Whether a call's callee is a BINDING of closure type — a closure
    /// parameter or local, called by name (M109). Its signature is read: the
    /// closure type names each parameter's mode, and a view a closure is handed
    /// cannot outlive the call (the view-escape rule holds inside a closure
    /// body as anywhere), so a `&mut place` handed to it is call-bounded
    /// exactly as one handed to a resolved function is. Refusing it made the
    /// place's owner opaque, and the derive's write step `f(&mut payload);
    /// held = V(payload)` deep-copied a payload that was already dead.
    fn callee_is_a_closure_binding(&self, subject_id: Id) -> bool {
        let Some(Expr::Local(binding_id)) = self.expr_id_to_expr_map.get(&subject_id) else {
            return false;
        };
        let type_id = self
            .variables
            .get(binding_id)
            .map(|variable| variable.type_id)
            .or_else(|| {
                self.parameters
                    .get(binding_id)
                    .map(|parameter| parameter.type_id)
            });
        type_id.is_some_and(|type_id| {
            matches!(
                self.type_id_to_type_map.get(&type_id),
                Some(super::Type::Closure(..))
            )
        })
    }

    /// The owners of loans this pass cannot follow to their end.
    ///
    /// The extension rule (§6.1) only holds where the view has a liveness of
    /// its own to extend to: a `&place` bound to a local, or projected by a
    /// `borrows` call whose result is bound. Everywhere else the loan escapes
    /// into a value whose lifetime this pass does not model — a construction
    /// slot (`Some(&x)`), a struct field, an assignment onto an existing view
    /// binding, a returned or tailed reference — and the owner is refused
    /// outright, which is what `reference_count` was already doing for every
    /// loaned binding.
    ///
    /// A loan handed to a RESOLVED callee is call-bounded and needs no
    /// refusal — §6.4's rule. A loan handed to a callee this analysis cannot
    /// resolve (dispatched, generic) is refused, because "call-bounded" is a
    /// claim about a signature nobody has read.
    ///
    /// **The retention contract** (§6.4, RULED 2026-08-28): an extern declared
    /// `[extern(…, retains)]` KEEPS what it is handed, so the call bound does
    /// not apply to it and every argument's root is refused outright — the
    /// binding keeps its whole scope, which is the conservative envelope the
    /// probes showed is needed. Under the call bound alone the host reads a
    /// value the caller has already destroyed (`tag=["<FREED>"]`, reproduced).
    fn collect_unfollowable_loans(
        &self,
        view_origins: &HashMap<Id, Vec<Id>>,
        opaque: &mut HashSet<Id>,
    ) {
        // The positions a loan may be created in and still be followable.
        let mut anchored: HashSet<Id> = HashSet::default();
        // The positions a `borrows` call's projected view may land in and still
        // be followable: bound to a local, or a `match` subject whose captures
        // `compute_view_origins` maps back to the same roots.
        let mut projected_anchors: HashSet<Id> = HashSet::default();
        for variable in self.variables.values() {
            if let Some(initial) = variable.initial {
                anchored.insert(initial);
                projected_anchors.insert(initial);
            }
        }
        // M37: ONE sweep for the anchor sets and the retention refusal. The
        // two were written as separate passes over `expr_id_to_expr_map` and
        // are independent — the anchor sets are read only by the third sweep
        // below, and the retention arm reads neither of them, writing straight
        // into `opaque`. Fusing them is therefore order-independent as well as
        // answer-identical (both destinations are sets), and on kolt's client
        // it is one walk of a 200,000-entry map saved.
        for expr in self.expr_id_to_expr_map.values() {
            match expr {
                Expr::Call(call_id) => {
                    let Some(function_call) = self.function_calls.get(call_id) else {
                        continue;
                    };
                    // M37: the yes/no this position wants, without the
                    // `Vec<Convention>` that `callee_conventions(..).is_some()`
                    // built and dropped once per call in the program.
                    if self.callee_is_resolved(function_call.subject_id)
                        || self.callee_is_a_closure_binding(function_call.subject_id)
                    {
                        anchored.extend(function_call.argument_ids.iter().copied());
                    }
                    if !self.callee_retains(function_call.subject_id) {
                        continue;
                    }
                    for argument_id in &function_call.argument_ids {
                        // `&place` is the ordinary spelling at a loan position,
                        // so the reference is looked through to the place it
                        // names.
                        let place_id = match self.expr_id_to_expr_map.get(argument_id) {
                            Some(Expr::Reference(operand_id, _)) => *operand_id,
                            _ => *argument_id,
                        };
                        let roots = match self.expr_id_to_expr_map.get(&place_id) {
                            Some(Expr::Local(binding_id)) => view_origins
                                .get(binding_id)
                                .cloned()
                                .unwrap_or_else(|| vec![*binding_id]),
                            _ => self
                                .place_root(place_id)
                                .map(|root| vec![root])
                                .unwrap_or_default(),
                        };
                        opaque.extend(roots);
                    }
                }
                Expr::ForEach(iterable_id, _, _) => {
                    anchored.insert(*iterable_id);
                    projected_anchors.insert(*iterable_id);
                }
                Expr::Match(subject_id, _) => {
                    projected_anchors.insert(*subject_id);
                }
                _ => {}
            }
        }
        // The refusal sweep stays separate: it READS the two anchor sets, so
        // it cannot be fused with the pass that fills them.
        for (expr_id, expr) in &self.expr_id_to_expr_map {
            match expr {
                Expr::Reference(operand_id, _) if !anchored.contains(expr_id) => {
                    if let Some(root) = self.place_root(*operand_id) {
                        opaque.insert(root);
                    }
                }
                Expr::Call(call_id) if !projected_anchors.contains(expr_id) => {
                    for place_id in self.projected_argument_ids(*call_id) {
                        let roots = match self.expr_id_to_expr_map.get(&place_id) {
                            Some(Expr::Local(binding_id)) => view_origins.get(binding_id).cloned(),
                            _ => None,
                        }
                        .or_else(|| self.place_root(place_id).map(|root| vec![root]))
                        .unwrap_or_default();
                        opaque.extend(roots);
                    }
                }
                _ => {}
            }
        }
    }
}
