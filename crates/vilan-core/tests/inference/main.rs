//! Compile-outcome tests for the type inference / generic resolution paths that
//! have been the source of recurring bugs. Each case asserts whether a source
//! compiles cleanly or fails, run through the real pipeline on a large-stack
//! worker (so a recursion bug surfaces as an error, not an aborted suite).
//!
//! `#[ignore]`d tests are KNOWN BUGS (see proposal/analyzer-refactor.md):
//! they assert the *desired* outcome, so removing `#[ignore]` when the bug is
//! fixed turns them green — that's how we track progress against the plan.
//!
//! B145 split the old single `tests/inference.rs` (69k lines, the file every
//! lane appended to and every merge fought over) into the subject modules
//! below. They are `mod`s of ONE test binary on purpose: each top-level file
//! under `tests/` links the whole crate (`suite-speed.md` E21), so one file per
//! subject would have bought N-1 extra link steps. `cargo test -p vilan-core
//! --test inference` is unchanged; a new pin goes in the subject module that
//! owns its area, and a new subject is a new module here.

mod support;

mod any_keys;
mod array_lengths;
mod ascription;
mod async_inference;
mod auto_annotations;
mod backed_enums;
mod borrows;
mod bounds;
mod callable;
mod collections;
mod const_eval;
mod contexts;
mod contextual_keywords;
mod debugging;
mod dyn_objects;
mod field_family;
mod field_syntax_keys;
mod generics;
mod hmr;
mod import_uses;
mod index_type;
mod iterators;
mod keys;
mod lazy;
mod lifetimes;
mod list_map_keys;
mod liveness;
mod macros;
mod maps;
mod markdown;
mod maybe_keys;
mod modules;
mod named_tuples;
mod partial_doors;
mod platform;
mod resources;
mod returns;
mod std_surface;
mod store;
mod styling;
mod then_else;
mod tracking;
mod traits;
mod tuple_keys;
mod tuples;
mod typed_elements;
mod weak;
