//! E379 — the analyzer records which import leaves it USED.
//!
//! The editor's "unused import" fade and Organize Imports' prune are one
//! predicate (E114), and for nine items it reconstructed use after the fact
//! from the reference index — a table filled form by form for navigation, in
//! which any form or entity kind with no row read as an unused import, and
//! the action that removed it broke a green file (E145, E168, E169, E180,
//! B335, E192, E379's dependency root as a path head). The question has a
//! direct answer the analyzer already computes: a name the file's code
//! writes is ANSWERED by some scope binding, and when that binding is one an
//! import leaf made, the leaf is used. This module keeps that answer.
//!
//! Two tables. [`Analyzer::import_leaf_bindings`] tags every binding an
//! import leaf makes with the leaf, keyed by the scope and the name it binds
//! there; [`Analyzer::import_uses`] is the set of leaves a lookup was
//! answered by. The mark is taken at the lookup DOORS — the functions that
//! read a scope's `name_to_id_map` to answer a name some code wrote:
//! [`Analyzer::try_get_expr_id_by_name`], [`Analyzer::resolve_value_name_at`],
//! [`Analyzer::try_get_type_id_by_name`] and [`Analyzer::member_in_namespace`]
//! (every path segment past a head, `use` segments and variant paths
//! included). Two lookups are deliberately NOT doors, and read the map
//! through their own unmarked twins: the written-type spelling
//! (`written_types.rs`, which asks "does this scope already spell the type
//! this way?" to print an annotation, and is no use of anything) and the
//! generic-parameter probes (a binder is never an import).
//!
//! A leaf is the import's terminal as the editor's leaf walk
//! (`formatter::import_leaf_name_spans`) spells it: the leaf segment's span,
//! or the alias's for an `as` alias, in the file that writes the statement.
//!
//! One kind of use is not a mark of its own: the SUBJECT of an `(impl S)`
//! selector (E192). `S` is resolved like any type, but it keeps its import
//! alive only while the selector itself is live — a subject whose selector
//! is pruned keeps nothing, and one pass must settle both. So a lookup that
//! starts in a selector's subject scope files the leaf under the SELECTOR
//! ([`ImportUses::subject_of`]), and the editor counts it when it keeps the
//! selector.
//!
//! One use is not a lookup at all: B535's trait scope. A trait's method
//! resolves in a file only when the file REACHES the trait's file
//! (`trait_reach_by_file`), and the name the file imported to reach it is
//! written nowhere in the code — `items.push(x)` names `push`, not
//! `SequenceCell`. So when `check_trait_method_scope` lets a call through
//! because the calling file reaches a providing file, every leaf of that
//! file whose binding brought that file in is marked
//! ([`Analyzer::import_leaves_by_reached_file`]).

use crate::fx::{FxHashMap as HashMap, FxHashSet as HashSet};
use crate::id::Id;
use crate::span::Span;

use super::{Analyzer, SourceId};

/// One import leaf: the file that writes the statement, and the span the
/// editor's leaf walk gives the terminal (the alias's when it has one).
pub type ImportLeaf = (SourceId, Span);

/// What the lookups of one analysis were answered by (E379).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ImportUses {
    /// Every leaf a lookup in ordinary code was answered by.
    pub used: HashSet<ImportLeaf>,
    /// Leaves used ONLY by an `(impl S)` selector's subject, each with the
    /// selectors (`(file, selector span)`) whose subject resolved through
    /// it — counted by the editor exactly when one of those selectors is
    /// (E192).
    pub subject_of: HashMap<ImportLeaf, Vec<(SourceId, Span)>>,
}

impl ImportUses {
    /// Forgets every leaf `source` writes — the scrub a stored world takes
    /// for its entry's slot, whose text the next analysis replaces.
    pub(super) fn forget_source(&mut self, source: SourceId) {
        self.used.retain(|(leaf_source, _)| *leaf_source != source);
        self.subject_of
            .retain(|(leaf_source, _), _| *leaf_source != source);
    }
}

impl<'src> Analyzer<'src> {
    /// Tags the binding `name` the import leaf `leaf` just made in
    /// `scope_id`. A name two leaves bind (a repeated import, or `a` and
    /// `a::{ self }`) carries both, and a use marks both: which one the map
    /// kept is an accident of order, and deleting either alone breaks
    /// nothing only because the other remains — the duplicate pass (E251)
    /// is what removes a repeat.
    pub(super) fn tag_import_binding(&mut self, scope_id: Id, name: &'src str, leaf: ImportLeaf) {
        let leaves = self
            .import_leaf_bindings
            .entry(scope_id)
            .or_default()
            .entry(name)
            .or_default();
        if !leaves.contains(&leaf) {
            leaves.push(leaf);
        }
    }

    /// The door's mark: a lookup that started in `from_scope` was answered by
    /// the binding `name` in `hit_scope`. When an import leaf made that
    /// binding, the leaf is used — or, for a selector subject's lookup, used
    /// by that selector (E192).
    ///
    /// The first test is the outer map's, keyed by scope id: almost every hit
    /// is a local or an item, in a scope no import binds into, and pays one
    /// integer hash and nothing else.
    pub(super) fn note_binding_use(&self, from_scope: Id, hit_scope: Id, name: &str) {
        let Some(leaves) = self
            .import_leaf_bindings
            .get(&hit_scope)
            .and_then(|names| names.get(name))
        else {
            return;
        };
        let mut uses = self.import_uses.borrow_mut();
        match self.selector_scope_spans.get(&from_scope) {
            Some(selector) => {
                for leaf in leaves {
                    let selectors = uses.subject_of.entry(*leaf).or_default();
                    if !selectors.contains(selector) {
                        selectors.push(*selector);
                    }
                }
            }
            None => uses.used.extend(leaves.iter().copied()),
        }
    }

    /// For B535's trait-scope mark: per file, the import leaves whose
    /// binding brings each file in — the declaring file of what the leaf
    /// binds, or for a module, the module's own file (the same answer
    /// `trait_reach_by_file`'s first route gives for the name). Every scope
    /// a leaf binds into counts, a function body's included, as the reach's
    /// `import_targets` route does.
    pub(super) fn import_leaves_by_reached_file(
        &self,
    ) -> HashMap<SourceId, HashMap<SourceId, Vec<ImportLeaf>>> {
        let mut brought: HashMap<SourceId, HashMap<SourceId, Vec<ImportLeaf>>> = HashMap::default();
        for (scope_id, names) in &self.import_leaf_bindings {
            let Some(scope) = self.scopes.get(scope_id) else {
                continue;
            };
            for (name, leaves) in names {
                let Some(id) = scope.name_to_id_map.get(name) else {
                    continue;
                };
                let declared = match self.expr_id_to_expr_map.get(id) {
                    Some(super::Expr::Module(module_id)) => self
                        .modules
                        .get(module_id)
                        .and_then(|module| self.scope_file(module.body.1)),
                    _ => self.source_of_id(*id),
                };
                let Some(declared) = declared else {
                    continue;
                };
                for leaf in leaves {
                    let by_file = brought
                        .entry(leaf.0)
                        .or_default()
                        .entry(declared)
                        .or_default();
                    if !by_file.contains(leaf) {
                        by_file.push(*leaf);
                    }
                }
            }
        }
        brought
    }

    /// B535's mark: a trait-scoped call in `source` passed because the file
    /// reaches one of `providing`, so every leaf of the file that brings one
    /// of them in is used. A file reached two ways keeps both leaves (the
    /// prune deletes every faded leaf in one pass, so keeping neither would
    /// break the call); a providing file the file reaches with no leaf (its
    /// own, a prelude's) still marks the leaves that also bring it — an
    /// over-keep, never a broken file.
    pub(super) fn note_trait_reach_use(
        &self,
        brought: &HashMap<SourceId, HashMap<SourceId, Vec<ImportLeaf>>>,
        source: SourceId,
        providing: &[SourceId],
    ) {
        let Some(by_file) = brought.get(&source) else {
            return;
        };
        let mut uses = self.import_uses.borrow_mut();
        for file in providing {
            if let Some(leaves) = by_file.get(file) {
                uses.used.extend(leaves.iter().copied());
            }
        }
    }
}
