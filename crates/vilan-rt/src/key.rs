//! A struct key's ACCESS natively (B711 S1b, `proposal/struct-keys.md` §4 (a),
//! ruling R11): how a `Key<S, F>` held in a value reaches its field.
//!
//! On the JS backend a struct is an array in field order, so a key's steps
//! (its `KeyPath`) are enough to walk to the field. A native struct is a named
//! Rust struct with no offsets to walk, so a native key carries, beside the
//! path that gives it its identity, the two projections that ARE the place:
//! `for<'a> Fn(&'a S) -> &'a F` and its `&mut` twin. Views are Rust references
//! natively, so `&s[k]` and `&mut s[k]` are exactly these projections applied.
//!
//! - A key LITERAL (`Task.meta.owner`) is [`KeyAccess::Field`]: two
//!   non-capturing functions the emitter writes at the literal, so building
//!   one allocates nothing and copying one is two pointer copies.
//! - `k.then(next)` is [`KeyAccess::Composed`]: one `Rc` per composition
//!   holding copies of both halves, so a copy of a composed key is a
//!   reference-count bump. A key holds no cell and no back edge, so nothing it
//!   holds can form a cycle.
//!
//! A subscript through a literal never builds a `KeyAccess` at all: the
//! emitter writes the plain field chain (`s.meta.owner`), as the JS emitter
//! does.

use std::any::Any;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

/// C14's leak gate, for keys: compositions made and dropped. A key holds no
/// cell, so nothing it holds can close a cycle, and at process end every
/// composition must be gone; [`key_census`] lets the native leak census say
/// so (`main_guard` prints it beside the cells' line once a program composed
/// any).
static COMPOSITIONS_MINTED: AtomicU64 = AtomicU64::new(0);
static COMPOSITIONS_RELEASED: AtomicU64 = AtomicU64::new(0);

/// `(minted, released)` key compositions so far.
pub fn key_census() -> (u64, u64) {
    (
        COMPOSITIONS_MINTED.load(Ordering::Relaxed),
        COMPOSITIONS_RELEASED.load(Ordering::Relaxed),
    )
}

/// The two projections of a key from `S` to its field of type `F`.
pub enum KeyAccess<S: 'static, F: 'static> {
    /// A literal's: two non-capturing functions, `|s| &s.a.b` and
    /// `|s| &mut s.a.b`.
    Field(fn(&S) -> &F, fn(&mut S) -> &mut F),
    /// A composition's (`then`): the halves behind one shared allocation.
    Composed(Rc<dyn Reach<S, F>>),
}

/// A key's ACCESS held without its path (B711 S2b): what a closure that
/// reads a captured key only as a subscript's index (`|held| f(&held[key])`,
/// std's store handles) captures in place of the whole key, whose copy would
/// copy the path's list. The field has the key's own name for its access, so
/// a subscript through either is written the same.
pub struct KeyHeld<S: 'static, F: 'static> {
    /// The two projections, as the key held them.
    pub __access: KeyAccess<S, F>,
}

impl<S: 'static, F: 'static> Clone for KeyHeld<S, F> {
    fn clone(&self) -> Self {
        KeyHeld {
            __access: self.__access.clone(),
        }
    }
}

/// A `MaybeKey`'s ACCESS held without its path (B711 S3c), [`KeyHeld`]'s
/// twin: what a closure that reads a captured partial key only as the
/// receiver of its continuations (`|held| key.view(held, f)`, std's store
/// handles' partial door) captures in place of the whole key, whose copy
/// would copy the path's list. The field has the key's own name for its
/// access, so a continuation through either is written the same.
pub struct MaybeKeyHeld<S: 'static, F: 'static> {
    /// The two projections, as the key held them.
    pub __access: MaybeAccess<S, F>,
}

impl<S: 'static, F: 'static> Clone for MaybeKeyHeld<S, F> {
    fn clone(&self) -> Self {
        MaybeKeyHeld {
            __access: self.__access.clone(),
        }
    }
}

/// A projection from `S` to `F`, both ways. [`KeyAccess`] implements it, and
/// so does a composition of two of them, which is what lets a composition
/// erase the type in the middle (`Key<S, M>` then `Key<M, F>`).
pub trait Reach<S, F> {
    /// The field, read.
    fn reach<'a>(&self, subject: &'a S) -> &'a F;
    /// The field, written.
    fn reach_mut<'a>(&self, subject: &'a mut S) -> &'a mut F;
}

impl<S: 'static, F: 'static> KeyAccess<S, F> {
    /// A literal's access, from its two projections.
    pub fn field(read: fn(&S) -> &F, write: fn(&mut S) -> &mut F) -> Self {
        KeyAccess::Field(read, write)
    }

    /// This access followed by `next`'s: `Task.meta` then `Meta.owner`.
    pub fn then<G: 'static>(&self, next: &KeyAccess<F, G>) -> KeyAccess<S, G> {
        COMPOSITIONS_MINTED.fetch_add(1, Ordering::Relaxed);
        KeyAccess::Composed(Rc::new(Then {
            first: self.clone(),
            next: next.clone(),
        }))
    }
}

impl<S: 'static, F: 'static> Reach<S, F> for KeyAccess<S, F> {
    fn reach<'a>(&self, subject: &'a S) -> &'a F {
        match self {
            KeyAccess::Field(read, _) => read(subject),
            KeyAccess::Composed(composed) => composed.reach(subject),
        }
    }

    fn reach_mut<'a>(&self, subject: &'a mut S) -> &'a mut F {
        match self {
            KeyAccess::Field(_, write) => write(subject),
            KeyAccess::Composed(composed) => composed.reach_mut(subject),
        }
    }
}

/// Copying a key copies its access: two function pointers, or one count.
impl<S: 'static, F: 'static> Clone for KeyAccess<S, F> {
    fn clone(&self) -> Self {
        match self {
            KeyAccess::Field(read, write) => KeyAccess::Field(*read, *write),
            KeyAccess::Composed(composed) => KeyAccess::Composed(Rc::clone(composed)),
        }
    }
}

/// A key's identity is its PATH, which the struct beside the access compares;
/// the access is what the path already determines (K3: keys with equal paths
/// reach the same place). So two accesses are always equal here, and the
/// emitted struct's derived `PartialEq` compares the paths alone.
impl<S: 'static, F: 'static> PartialEq for KeyAccess<S, F> {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// `first` then `next`, erasing the middle type: two [`KeyAccess`]es, or two
/// [`MaybeAccess`]es.
struct Then<First, Next> {
    first: First,
    next: Next,
}

/// A composition going away is a RELEASE, counted for the leak gate.
impl<First, Next> Drop for Then<First, Next> {
    fn drop(&mut self) {
        COMPOSITIONS_RELEASED.fetch_add(1, Ordering::Relaxed);
    }
}

impl<S: 'static, M: 'static, F: 'static> Reach<S, F> for Then<KeyAccess<S, M>, KeyAccess<M, F>> {
    fn reach<'a>(&self, subject: &'a S) -> &'a F {
        self.next.reach(self.first.reach(subject))
    }

    fn reach_mut<'a>(&self, subject: &'a mut S) -> &'a mut F {
        self.next.reach_mut(self.first.reach_mut(subject))
    }
}

// --- B711 S4: a key's access from run-time data -------------------------------

/// The value a step of a key read from run-time data holds (B711 S4,
/// `std::key::erased`): a position's index, an entry's `Hash`, or nothing for
/// a field or a variant step, whose place the step's own numbers name.
#[derive(Clone, Debug)]
pub enum StepValue {
    Nothing,
    Position(usize),
    Entry(crate::Hash),
}

impl StepValue {
    /// A position step's index.
    pub fn position(&self) -> Option<usize> {
        match self {
            StepValue::Position(at) => Some(*at),
            _ => None,
        }
    }

    /// An entry step's `Hash`.
    pub fn hash(&self) -> Option<&crate::Hash> {
        match self {
            StepValue::Entry(hash) => Some(hash),
            _ => None,
        }
    }
}

/// One step of a key's walk over a root type's SHAPE: the shape node it
/// leaves from, the step's numbers there (a field's index; a variant's index
/// and payload slot), and the value it holds.
#[derive(Clone, Debug)]
pub struct WalkStep {
    node: usize,
    index: usize,
    slot: usize,
    value: StepValue,
}

impl WalkStep {
    pub fn new(node: usize, index: usize, slot: usize, value: StepValue) -> Self {
        WalkStep {
            node,
            index,
            slot,
            value,
        }
    }
}

/// A root type's steps, read: the emitter writes one per root type a program
/// reads keys of from run-time data, a `match` over `(node, index, slot)`
/// whose every arm downcasts the place it leaves from to that node's type and
/// lends the place the step reaches, or misses. A step the shape does not
/// have misses too.
pub type WalkRead = for<'a> fn(usize, usize, usize, &'a dyn Any, &StepValue) -> Option<&'a dyn Any>;

/// [`WalkRead`]'s `&mut` twin.
pub type WalkWrite =
    for<'a> fn(usize, usize, usize, &'a mut dyn Any, &StepValue) -> Option<&'a mut dyn Any>;

/// The access of a key read from run-time data (`AnyKey::typed`,
/// `MaybeKey`'s and `Key`'s `Wire` decode), ruling R11: the key carries it
/// as it carries a composition's. Its steps go place by place through the
/// root type's shape as `&dyn Any`, and the place reached is downcast to
/// `F`. std checked the path against the shape and its end against `F`
/// before it built one, so a total key's walk reaches its place; the
/// downcasts are the type check safe Rust asks for, not a second judgement.
struct Walk<S, F> {
    read: WalkRead,
    write: WalkWrite,
    steps: Vec<WalkStep>,
    marker: PhantomData<fn(&S) -> &F>,
}

impl<S: 'static, F: 'static> Walk<S, F> {
    fn new(read: WalkRead, write: WalkWrite, steps: Vec<WalkStep>) -> Self {
        COMPOSITIONS_MINTED.fetch_add(1, Ordering::Relaxed);
        Walk {
            read,
            write,
            steps,
            marker: PhantomData,
        }
    }
}

/// Released as a composition is, for the leak gate.
impl<S, F> Drop for Walk<S, F> {
    fn drop(&mut self) {
        COMPOSITIONS_RELEASED.fetch_add(1, Ordering::Relaxed);
    }
}

impl<S: 'static, F: 'static> Probe<S, F> for Walk<S, F> {
    fn probe<'a>(&self, subject: &'a S) -> Option<&'a F> {
        let mut place: &'a dyn Any = subject;
        for step in &self.steps {
            place = (self.read)(step.node, step.index, step.slot, place, &step.value)?;
        }
        place.downcast_ref::<F>()
    }

    fn probe_mut<'a>(&self, subject: &'a mut S) -> Option<&'a mut F> {
        let mut place: &'a mut dyn Any = subject;
        for step in &self.steps {
            place = (self.write)(step.node, step.index, step.slot, place, &step.value)?;
        }
        place.downcast_mut::<F>()
    }
}

/// A TOTAL key's walk: every step a field step std checked, so it always
/// reaches its place. A key a failed decode answered in place of one
/// (`std::key::erased`'s `refused()`, which the decode discards) is the one
/// that does not, and says so.
impl<S: 'static, F: 'static> Reach<S, F> for Walk<S, F> {
    fn reach<'a>(&self, subject: &'a S) -> &'a F {
        self.probe(subject)
            .expect("a key a failed decode answered was used: its decode reported the failure")
    }

    fn reach_mut<'a>(&self, subject: &'a mut S) -> &'a mut F {
        self.probe_mut(subject)
            .expect("a key a failed decode answered was used: its decode reported the failure")
    }
}

impl<S: 'static, F: 'static> KeyAccess<S, F> {
    /// B711 S4: the access of a total key read from run-time data, walking
    /// the root type's shape. One shared allocation, counted with the
    /// compositions for the leak gate.
    pub fn walk(read: WalkRead, write: WalkWrite, steps: Vec<WalkStep>) -> Self {
        KeyAccess::Composed(Rc::new(Walk::<S, F>::new(read, write, steps)))
    }
}

impl<S: 'static, F: 'static> MaybeAccess<S, F> {
    /// B711 S4: [`KeyAccess::walk`]'s partial twin.
    pub fn walk(read: WalkRead, write: WalkWrite, steps: Vec<WalkStep>) -> Self {
        MaybeAccess::Composed(Rc::new(Walk::<S, F>::new(read, write, steps)))
    }
}

/// `s[k]` read through a key held in a value: the field, borrowed from `s`.
/// The emitter hands it a COPY of the key's access (or a temp a hoist settled
/// one in), so the subscript holds no borrow of the key while it borrows the
/// subject: `s[s.k]` is fine.
pub fn key_ref<'a, S: 'static, F: 'static>(access: &KeyAccess<S, F>, subject: &'a S) -> &'a F {
    access.reach(subject)
}

/// `s[k]` as a place written through a key held in a value.
pub fn key_mut<'a, S: 'static, F: 'static>(
    access: &KeyAccess<S, F>,
    subject: &'a mut S,
) -> &'a mut F {
    access.reach_mut(subject)
}

/// A `MaybeKey<S, F>`'s ACCESS natively (B711 S3a, R11): a key whose place
/// may not be there, so each projection answers `Option`.
///
/// - [`MaybeAccess::Total`]: a total key's access, held as a `MaybeKey` (a
///   total literal where a `MaybeKey` is expected, `k.maybe()`): it always
///   answers `Some`.
/// - [`MaybeAccess::Field`]: a literal's (`Doc.shape::Rect.0`): two
///   non-capturing functions the emitter writes at the literal, each a field
///   chain with a `match` at every variant step.
/// - [`MaybeAccess::Composed`]: a composition's (`then`, `some()`): one `Rc`
///   holding both halves; and a literal's that HOLDS a value (S3b,
///   `Doc.tags[i]`, `Doc.scores[name]`, [`MaybeAccess::capturing`]): one `Rc`
///   holding the two projections, which capture the position or the hash.
pub enum MaybeAccess<S: 'static, F: 'static> {
    /// A total key's access.
    Total(KeyAccess<S, F>),
    /// A literal's: `|s| match &s.shape { Shape::Rect(x, ..) => Some(x), _ => None }`
    /// and its `&mut` twin.
    Field(fn(&S) -> Option<&F>, fn(&mut S) -> Option<&mut F>),
    /// A composition's: the halves behind one shared allocation.
    Composed(Rc<dyn Probe<S, F>>),
}

/// A projection from `S` to an `F` that may be missing, both ways.
pub trait Probe<S, F> {
    /// The place, read, when it is there.
    fn probe<'a>(&self, subject: &'a S) -> Option<&'a F>;
    /// The place, written, when it is there.
    fn probe_mut<'a>(&self, subject: &'a mut S) -> Option<&'a mut F>;
}

impl<S: 'static, F: 'static> MaybeAccess<S, F> {
    /// A literal's access, from its two projections.
    pub fn field(read: fn(&S) -> Option<&F>, write: fn(&mut S) -> Option<&mut F>) -> Self {
        MaybeAccess::Field(read, write)
    }

    /// A total key's access, held as a `MaybeKey`'s.
    pub fn total(access: &KeyAccess<S, F>) -> Self {
        MaybeAccess::Total(access.clone())
    }

    /// B711 S3b: a literal's access when it holds a value step — two
    /// projections that capture the position (or the entry's hash) the
    /// literal was built with, behind one shared allocation, so a copy of the
    /// key is a count bump. Counted with the compositions for the leak gate.
    pub fn capturing<Read, Write>(read: Read, write: Write) -> Self
    where
        Read: for<'a> Fn(&'a S) -> Option<&'a F> + 'static,
        Write: for<'a> Fn(&'a mut S) -> Option<&'a mut F> + 'static,
    {
        COMPOSITIONS_MINTED.fetch_add(1, Ordering::Relaxed);
        MaybeAccess::Composed(Rc::new(Capturing { read, write }))
    }

    /// This access followed by `next`'s. Two total halves stay total (one
    /// composed [`KeyAccess`]).
    pub fn then<G: 'static>(&self, next: &MaybeAccess<F, G>) -> MaybeAccess<S, G> {
        if let (MaybeAccess::Total(first), MaybeAccess::Total(second)) = (self, next) {
            return MaybeAccess::Total(first.then(second));
        }
        COMPOSITIONS_MINTED.fetch_add(1, Ordering::Relaxed);
        MaybeAccess::Composed(Rc::new(Then {
            first: self.clone(),
            next: next.clone(),
        }))
    }
}

impl<S: 'static, F: 'static> Probe<S, F> for MaybeAccess<S, F> {
    fn probe<'a>(&self, subject: &'a S) -> Option<&'a F> {
        match self {
            MaybeAccess::Total(access) => Some(access.reach(subject)),
            MaybeAccess::Field(read, _) => read(subject),
            MaybeAccess::Composed(composed) => composed.probe(subject),
        }
    }

    fn probe_mut<'a>(&self, subject: &'a mut S) -> Option<&'a mut F> {
        match self {
            MaybeAccess::Total(access) => Some(access.reach_mut(subject)),
            MaybeAccess::Field(_, write) => write(subject),
            MaybeAccess::Composed(composed) => composed.probe_mut(subject),
        }
    }
}

impl<S: 'static, F: 'static> Clone for MaybeAccess<S, F> {
    fn clone(&self) -> Self {
        match self {
            MaybeAccess::Total(access) => MaybeAccess::Total(access.clone()),
            MaybeAccess::Field(read, write) => MaybeAccess::Field(*read, *write),
            MaybeAccess::Composed(composed) => MaybeAccess::Composed(Rc::clone(composed)),
        }
    }
}

/// As [`KeyAccess`]'s: the identity is the path beside it.
impl<S: 'static, F: 'static> PartialEq for MaybeAccess<S, F> {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl<S: 'static, M: 'static, F: 'static> Probe<S, F>
    for Then<MaybeAccess<S, M>, MaybeAccess<M, F>>
{
    fn probe<'a>(&self, subject: &'a S) -> Option<&'a F> {
        self.next.probe(self.first.probe(subject)?)
    }

    fn probe_mut<'a>(&self, subject: &'a mut S) -> Option<&'a mut F> {
        self.next.probe_mut(self.first.probe_mut(subject)?)
    }
}

/// A literal's two capturing projections ([`MaybeAccess::capturing`]).
struct Capturing<Read, Write> {
    read: Read,
    write: Write,
}

/// Released as a composition is, for the leak gate.
impl<Read, Write> Drop for Capturing<Read, Write> {
    fn drop(&mut self) {
        COMPOSITIONS_RELEASED.fetch_add(1, Ordering::Relaxed);
    }
}

impl<S, F, Read, Write> Probe<S, F> for Capturing<Read, Write>
where
    Read: for<'a> Fn(&'a S) -> Option<&'a F>,
    Write: for<'a> Fn(&'a mut S) -> Option<&'a mut F>,
{
    fn probe<'a>(&self, subject: &'a S) -> Option<&'a F> {
        (self.read)(subject)
    }

    fn probe_mut<'a>(&self, subject: &'a mut S) -> Option<&'a mut F> {
        (self.write)(subject)
    }
}

/// `k.get(&s)`: the place copied out, or `None`.
pub fn maybe_get<S: 'static, F: Clone + 'static>(
    access: &MaybeAccess<S, F>,
    subject: &S,
) -> Option<F> {
    access.probe(subject).cloned()
}

/// `k.view(&s, body)`: the place lent to `body` when it is there.
pub fn maybe_view<S: 'static, F: 'static>(
    access: &MaybeAccess<S, F>,
    subject: &S,
    body: &dyn Fn(&F),
) -> bool {
    match access.probe(subject) {
        Some(place) => {
            body(place);
            true
        }
        None => false,
    }
}

/// `k.change(&mut s, body)`: the place lent for writing when it is there.
pub fn maybe_change<S: 'static, F: 'static>(
    access: &MaybeAccess<S, F>,
    subject: &mut S,
    body: &dyn Fn(&mut F),
) -> bool {
    match access.probe_mut(subject) {
        Some(place) => {
            body(place);
            true
        }
        None => false,
    }
}

/// `k.put(&mut s, value)`: the place written when it is there; a missing
/// place stays missing (and `value` is dropped).
pub fn maybe_put<S: 'static, F: 'static>(
    access: &MaybeAccess<S, F>,
    subject: &mut S,
    value: F,
) -> bool {
    match access.probe_mut(subject) {
        Some(place) => {
            *place = value;
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Meta {
        owner: String,
        stars: i32,
    }

    struct Task {
        title: String,
        meta: Meta,
    }

    fn task() -> Task {
        Task {
            title: "a".to_string(),
            meta: Meta {
                owner: "ada".to_string(),
                stars: 1,
            },
        }
    }

    #[test]
    fn keys_a_literal_access_reads_and_writes_its_field() {
        let title = KeyAccess::<Task, String>::field(|s| &s.title, |s| &mut s.title);
        let mut subject = task();
        *key_mut(&title, &mut subject) = "b".to_string();
        assert_eq!(key_ref(&title, &subject), "b");
    }

    #[test]
    fn keys_a_composed_access_reaches_the_leaf_and_shares_its_halves() {
        let meta = KeyAccess::<Task, Meta>::field(|s| &s.meta, |s| &mut s.meta);
        let stars = KeyAccess::<Meta, i32>::field(|s| &s.stars, |s| &mut s.stars);
        let owner = KeyAccess::<Meta, String>::field(|s| &s.owner, |s| &mut s.owner);
        let composed = meta.then(&stars);
        let copy = composed.clone();
        let mut subject = task();
        *key_mut(&copy, &mut subject) += 4;
        assert_eq!(*key_ref(&composed, &subject), 5);
        let deeper = meta.then(&owner);
        key_mut(&deeper, &mut subject).push('!');
        assert_eq!(key_ref(&deeper, &subject), "ada!");
        let KeyAccess::Composed(shared) = &composed else {
            panic!("a composition is one shared allocation");
        };
        assert_eq!(Rc::strong_count(shared), 2, "a copy shares the composition");
        drop(copy);
        assert_eq!(Rc::strong_count(shared), 1);
        assert_eq!(subject.title, "a");
    }

    enum Shape {
        Circle(f64),
        Rect(f64, f64),
    }

    struct Doc {
        title: Option<String>,
        shape: Shape,
    }

    #[test]
    fn keys_a_partial_access_reaches_its_place_only_when_it_is_there() {
        let width = MaybeAccess::<Doc, f64>::field(
            |s| match &s.shape {
                Shape::Rect(x, ..) => Some(x),
                _ => None,
            },
            |s| match &mut s.shape {
                Shape::Rect(x, ..) => Some(x),
                _ => None,
            },
        );
        let mut doc = Doc {
            title: None,
            shape: Shape::Rect(1.0, 2.0),
        };
        assert!(maybe_put(&width, &mut doc, 5.0));
        assert_eq!(maybe_get(&width, &doc), Some(5.0));
        let Shape::Rect(_, height) = doc.shape else {
            panic!("a put writes the place in place");
        };
        assert_eq!(height, 2.0, "and only the slot the key names");
        doc.shape = Shape::Circle(3.0);
        assert!(!maybe_change(&width, &mut doc, &|x| *x += 1.0));
        assert_eq!(maybe_get(&width, &doc), None);
        let Shape::Circle(radius) = doc.shape else {
            panic!("a miss leaves the place alone");
        };
        assert_eq!(radius, 3.0);
    }

    #[test]
    fn keys_a_capturing_access_reaches_the_position_it_was_built_with() {
        let at = 1usize;
        let tag = MaybeAccess::<Vec<String>, String>::capturing(
            move |list| list.get(at),
            move |list| list.get_mut(at),
        );
        let copy = tag.clone();
        let mut tags = vec!["a".to_string(), "b".to_string()];
        assert!(maybe_put(&copy, &mut tags, "c".to_string()));
        assert_eq!(maybe_get(&tag, &tags).as_deref(), Some("c"));
        tags.truncate(1);
        assert!(
            !maybe_put(&tag, &mut tags, "d".to_string()),
            "past the end misses"
        );
        assert_eq!(tags, vec!["a".to_string()], "and pushes nothing");
        let MaybeAccess::Composed(shared) = &tag else {
            panic!("a capturing access is one shared allocation");
        };
        assert_eq!(Rc::strong_count(shared), 2, "a copy shares it");
    }

    #[test]
    fn keys_a_composition_of_total_halves_stays_total_and_partial_halves_probe() {
        let title = KeyAccess::<Doc, Option<String>>::field(|s| &s.title, |s| &mut s.title);
        let some = MaybeAccess::<Option<String>, String>::field(|o| o.as_ref(), |o| o.as_mut());
        let total = MaybeAccess::total(&title);
        let composed = total.then(&some);
        let mut doc = Doc {
            title: Some("a".to_string()),
            shape: Shape::Circle(1.0),
        };
        assert!(maybe_change(&composed, &mut doc, &|t| t.push('!')));
        assert_eq!(maybe_get(&composed, &doc).as_deref(), Some("a!"));
        doc.title = None;
        assert!(!maybe_view(&composed, &doc, &|_| panic!(
            "no place to lend"
        )));
        let both_total = total.then(&MaybeAccess::total(&KeyAccess::<
            Option<String>,
            Option<String>,
        >::field(|o| o, |o| o)));
        assert!(matches!(both_total, MaybeAccess::Total(_)));
    }
}
