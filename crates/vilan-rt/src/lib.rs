//! `vilan-rt` — the runtime for programs the vilan compiler emits as Rust
//! (tracker F1, slice S1a; `proposal/native-apps.md` §2.3 enumerates it).
//!
//! Nothing here is speculative. Every item is something `native-apps.md`'s probe
//! either used or had to hand-write, and the scope is the one S1a was ruled to:
//! structs, enums, `Option`/`Result`, `str`, `List`, `Map`/`Set`, closures,
//! `impl`s, `print`, `panic`, and the counted cell. **No UI, no rpc, no
//! filesystem, no platform surface** — those are later slices.
//!
//! Order 38 added the one exception to that list: [`executor`], the
//! single-threaded executor `async` code runs on (tracker J6, designed in
//! `native-apps.md` §10 and built against `transformer.rs::helper_source` as
//! its contract). It is a module rather than a crate because it links the same
//! way the rest of this runtime does and shares [`Str`], [`panic_with`] and the
//! panic-payload reading with it.
//!
//! # The contract this crate actually has to keep
//!
//! S1a's exit test is a DIFFERENTIAL: the same program compiled by the JS
//! backend and by the Rust one must print byte-identical stdout. So this crate
//! is not free to format values the way Rust would. `print` is `console.log`,
//! and its output is JavaScript's, down to `Infinity` rather than `inf` and `0`
//! rather than `-0`. [`Js`] is where that lives, and every divergence it papers
//! over is written down at the impl that papers it.
//!
//! # Dependencies: none, deliberately
//!
//! Order 37's R8. See this crate's `Cargo.toml` for the reasoning.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc;
use std::rc::Rc;

pub mod bytes;
pub mod crypto;
pub mod executor;
pub mod fs;
pub mod http;
pub mod inspect;
pub mod json;
pub mod key;
pub mod process;
pub mod show;
pub mod time;
pub mod url;
pub mod ws;

pub use key::{
    KeyAccess, KeyHeld, MaybeAccess, MaybeKeyHeld, StepValue, WalkRead, WalkStep, WalkWrite,
    key_mut, key_ref, maybe_change, maybe_get, maybe_put, maybe_view,
};

// ---------------------------------------------------------------- strings ---

/// `str` — immutable and value-copied, so a rule-1 copy is a refcount bump
/// rather than a `String` clone. `native-apps.md` §2.3 (1) names the `String`
/// alternative "the single largest avoidable cost".
pub type Str = Rc<str>;

/// The emitter's spelling for a string literal.
pub fn str_new(text: &str) -> Str {
    Rc::from(text)
}

/// `a + b` on two strings.
pub fn str_concat(left: &str, right: &str) -> Str {
    let mut joined = String::with_capacity(left.len() + right.len());
    joined.push_str(left);
    joined.push_str(right);
    Rc::from(joined)
}

// ------------------------------------------------------- console.log-ness ---

/// How a value prints under `print(..)`.
///
/// This is JavaScript's `console.log`, not Rust's `Display`, and the difference
/// is the whole reason the trait exists: the differential compares BYTES. Two
/// renderings per type, because node prints a top-level string bare and a
/// nested one quoted (`print(s)` → `hello`, `print(xs)` → `[ 'hello' ]`).
pub trait Js {
    /// The rendering at the top level of a `print`.
    fn js(&self) -> String;
    /// The rendering INSIDE a container. Same as [`Js::js`] for everything
    /// except strings, which node quotes when nested.
    fn js_nested(&self) -> String {
        self.js()
    }
    /// The rendering inside a container the JS backend CONVERTS at the host
    /// boundary (B503): a `List` handed to `print` is mapped element-wise, so
    /// an object in it reaches node as the value it erased rather than its
    /// `[ value, table ]` pair. Same as [`Js::js_nested`] for everything but
    /// a trait object and a list (which carries the conversion into its own
    /// elements).
    fn js_hosted(&self) -> String {
        self.js_nested()
    }
    /// Whether the value is a JS `number` (or `bigint`) — the one fact node's
    /// grouped array layout reads off the values themselves: a column of
    /// numbers pads at the start, any other at the end ([`inspect`]).
    fn js_is_number(&self) -> bool {
        false
    }
    /// The slots this value occupies in an enclosing TUPLE's JS array: itself
    /// — except a tuple, whose elements' slots are spliced in, since the JS
    /// backend stores a tuple FLAT (`(1, (2, "x"))` is `[ 1, 2, 'x' ]` there).
    fn js_tuple_slots<'a>(&'a self, slots: &mut Vec<&'a dyn Js>)
    where
        Self: Sized,
    {
        slots.push(self);
    }
}

macro_rules! js_via_display {
    ($($type:ty),*) => {
        $(impl Js for $type {
            fn js(&self) -> String {
                self.to_string()
            }
            fn js_is_number(&self) -> bool {
                true
            }
        })*
    };
}

// The integer widths, including R6's: `i53`/`u53` are distinct vilan types with
// native widths `i64`/`u64` and the documented note that their RANGE guarantee
// is the JS one, so a program that round-trips both backends behaves the same.
js_via_display!(i8, u8, i16, u16, i32, u32, i64, u64, usize, isize);

impl Js for bool {
    fn js(&self) -> String {
        self.to_string()
    }
}

impl Js for f64 {
    fn js(&self) -> String {
        js_number(*self)
    }
    fn js_is_number(&self) -> bool {
        true
    }
}

impl Js for f32 {
    fn js(&self) -> String {
        js_number(*self as f64)
    }
    fn js_is_number(&self) -> bool {
        true
    }
}

impl Js for Str {
    fn js(&self) -> String {
        self.to_string()
    }
    fn js_nested(&self) -> String {
        inspect::string(self)
    }
}

impl Js for str {
    fn js(&self) -> String {
        self.to_string()
    }
    fn js_nested(&self) -> String {
        inspect::string(self)
    }
}

impl Js for () {
    fn js(&self) -> String {
        "undefined".to_string()
    }
}

/// A TUPLE renders as the array it is on the JS backend — a vilan tuple and a
/// vilan struct are both flat arrays there, so `print((a, b))` is `[ a, b ]`
/// with node's spacing, and a tuple nested in a tuple is spliced in
/// ([`Js::js_tuple_slots`]). Written for the arities a program reaches; a wider one
/// is a refusal in the emitter rather than a silently different rendering.
macro_rules! js_for_tuple {
    ($($name:ident),+) => {
        impl<$($name: Js),+> Js for ($($name,)+) {
            fn js(&self) -> String {
                let mut slots = Vec::new();
                self.js_tuple_slots(&mut slots);
                js_items(&slots)
            }
            fn js_tuple_slots<'a>(&'a self, slots: &mut Vec<&'a dyn Js>) {
                #[allow(non_snake_case, reason = "the binders are the type parameters' own names")]
                let ($($name,)+) = self;
                $($name.js_tuple_slots(slots);)+
            }
        }
    };
}

js_for_tuple!(A);
js_for_tuple!(A, B);
js_for_tuple!(A, B, C);
js_for_tuple!(A, B, C, D);
js_for_tuple!(A, B, C, D, E);
js_for_tuple!(A, B, C, D, E, F);

/// A position in a tuple (`std::tuple`'s `TupleKey<T, U>`, F118): the position
/// alone. The vilan type also names the family and the element type, which
/// are the compiler's to check; at run time a key is where it points, as the
/// JS backend's `[at]` is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TupleKey(pub usize);

impl Js for TupleKey {
    fn js(&self) -> String {
        vec![self.0].js()
    }
}

impl Json for TupleKey {
    fn json(&self) -> String {
        vec![self.0].json()
    }
}

/// A tuple read at a position the program holds as a VALUE (a [`TupleKey`])
/// rather than writes as a slot: each position's element, as `Any`, so
/// [`tuple_get`] can hand it back at the type the call site names. Written
/// for the arities [`Js`] is.
pub trait TupleAt {
    /// The element at `at`, or `None` past the end.
    fn element_at(&self, at: usize) -> Option<&dyn std::any::Any>;
}

macro_rules! tuple_at_for_tuple {
    ($($name:ident $at:tt),+) => {
        impl<$($name: 'static),+> TupleAt for ($($name,)+) {
            fn element_at(&self, at: usize) -> Option<&dyn std::any::Any> {
                match at {
                    $($at => Some(&self.$at),)+
                    _ => None,
                }
            }
        }

        impl<$($name: 'static),+> TupleAtMut for ($($name,)+) {
            fn element_at_mut(&mut self, at: usize) -> Option<&mut dyn std::any::Any> {
                match at {
                    $($at => Some(&mut self.$at),)+
                    _ => None,
                }
            }
        }
    };
}

/// A tuple a frame holds by reference (a `&self` receiver) reads as the tuple.
impl<T: TupleAt + ?Sized> TupleAt for &T {
    fn element_at(&self, at: usize) -> Option<&dyn std::any::Any> {
        (**self).element_at(at)
    }
}

/// [`TupleAt`]'s writable twin (B711 S1c): each position's element as a
/// `&mut dyn Any`, so [`tuple_mut`] can hand back a real `&mut` to it at the
/// type the place names — `t[k] = v`, `&mut t[k]`, a view return of `t[k]`.
pub trait TupleAtMut: TupleAt {
    /// The element at `at`, or `None` past the end.
    fn element_at_mut(&mut self, at: usize) -> Option<&mut dyn std::any::Any>;
}

tuple_at_for_tuple!(A 0);
tuple_at_for_tuple!(A 0, B 1);
tuple_at_for_tuple!(A 0, B 1, C 2);
tuple_at_for_tuple!(A 0, B 1, C 2, D 3);
tuple_at_for_tuple!(A 0, B 1, C 2, D 3, E 4);
tuple_at_for_tuple!(A 0, B 1, C 2, D 3, E 4, F 5);

/// `tuple.get(key)` (`std::tuple`, F118): a copy of the element `key` names,
/// at the type `U` the call site reads it as. The compiler proved the key
/// names a position of this tuple's family holding a `U`, so a miss is a
/// backend defect and says so.
pub fn tuple_get<U: Clone + 'static>(tuple: &impl TupleAt, key: TupleKey) -> U {
    match tuple
        .element_at(key.0)
        .and_then(|element| element.downcast_ref::<U>())
    {
        Some(element) => element.clone(),
        None => panic_with(&format!(
            "a tuple key at position {} does not name an element of the type it was read as \
             (a backend defect)",
            key.0
        )),
    }
}

/// `t[k]` (B711 S1c): a tuple's element reached through a [`TupleKey`], in
/// place. Methods, so a call through a VIEW of a tuple (`t: &T`) borrows the
/// tuple it views rather than the binding: the emitted program brings the
/// trait into scope only where it subscripts a tuple by a key.
///
/// Each is one match on the position and one type-id comparison. The compiler
/// proved the key names a position of this tuple's family holding a `U`, so a
/// miss is a backend defect and says so.
pub trait TupleKeyed {
    /// The element `key` names, borrowed at the type `U` the place has: a read
    /// copies only what it reads through this.
    fn tuple_ref<U: 'static>(&self, key: TupleKey) -> &U;

    /// The element as a place written — `t[k] = v`, `&mut t[k]`, a view
    /// return of it: a real `&mut` to the element.
    fn tuple_mut<U: 'static>(&mut self, key: TupleKey) -> &mut U;
}

impl<T: TupleAtMut + ?Sized> TupleKeyed for T {
    fn tuple_ref<U: 'static>(&self, key: TupleKey) -> &U {
        match self
            .element_at(key.0)
            .and_then(|element| element.downcast_ref::<U>())
        {
            Some(element) => element,
            None => tuple_key_miss(key),
        }
    }

    fn tuple_mut<U: 'static>(&mut self, key: TupleKey) -> &mut U {
        match self
            .element_at_mut(key.0)
            .and_then(|element| element.downcast_mut::<U>())
        {
            Some(element) => element,
            None => tuple_key_miss(key),
        }
    }
}

#[cold]
fn tuple_key_miss(key: TupleKey) -> ! {
    panic_with(&format!(
        "a tuple key at position {} does not name an element of the type it was read as \
         (a backend defect)",
        key.0
    ))
}

/// A `List` is a JS array: node's layout ([`inspect::array`]). At the top of a
/// `print`, and inside another list, its elements are in the region the JS
/// backend converts at the host boundary (B503), so they render HOSTED; inside
/// any other container they render as stored.
impl<T: Js> Js for Vec<T> {
    fn js(&self) -> String {
        self.js_hosted()
    }
    fn js_nested(&self) -> String {
        inspect::array(self.iter().map(|item| item as &dyn Js), |item| {
            item.js_nested()
        })
    }
    fn js_hosted(&self) -> String {
        inspect::array(self.iter().map(|item| item as &dyn Js), |item| {
            item.js_hosted()
        })
    }
}

/// A fixed array (`[T; n]`) is a JS array too, laid out as a `List` is
/// (F121: every struct holding an array field emits a `Js` impl that reads
/// it, printed or not, so the struct did not build).
impl<T: Js, const N: usize> Js for [T; N] {
    fn js(&self) -> String {
        self.js_hosted()
    }
    fn js_nested(&self) -> String {
        inspect::array(self.iter().map(|item| item as &dyn Js), |item| {
            item.js_nested()
        })
    }
    fn js_hosted(&self) -> String {
        inspect::array(self.iter().map(|item| item as &dyn Js), |item| {
            item.js_hosted()
        })
    }
}

// ------------------------------------------------------------ heap arrays ---

/// F122 (array-lengths.md Q12): a fixed array (`[T; N]`) past the emitter's
/// size threshold, its STORAGE on the heap. The type stays `[T; N]` in
/// vilan; natively an inline `[T; N]` lives in its frame, and a debug build
/// keeps several copies of it there while it is built and moved, so
/// `[0; 4000000]` (16 MB) overflowed the 8 MB main stack where JS printed the
/// element. This is a pointer that derefs to the array, so a subscript, `len`,
/// `iter` and a printer's `&value[..]` read it as they read the inline one.
///
/// It is not a bare `Box<[T; N]>` because of the copy: value semantics clone
/// an array on every binding and argument, and `Box`'s `clone` of a non-`Copy`
/// element type builds the array on the stack before it moves it into the
/// box. [`Clone`] here clones element-wise straight into a new allocation.
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct HeapArray<T, const N: usize>(pub Box<[T; N]>);

impl<T, const N: usize> HeapArray<T, N> {
    /// The array of `items`, which hold exactly `N` elements (the emitter's
    /// list literal under a fixed-array type), moved into its allocation.
    pub fn from_vec(items: Vec<T>) -> Self {
        match items.into_boxed_slice().try_into() {
            Ok(boxed) => HeapArray(boxed),
            Err(_) => panic_with("a fixed array literal of the wrong length"),
        }
    }
}

/// `[value; N]` past the threshold: the value evaluated once and cloned into
/// each slot (the JS backend's `__repeat`), built on the heap.
pub fn heap_repeat<T: Clone, const N: usize>(value: T) -> HeapArray<T, N> {
    HeapArray::from_vec(vec![value; N])
}

impl<T: Clone, const N: usize> Clone for HeapArray<T, N> {
    fn clone(&self) -> Self {
        HeapArray::from_vec(self.0.to_vec())
    }
}

impl<T, const N: usize> std::ops::Deref for HeapArray<T, N> {
    type Target = [T; N];
    fn deref(&self) -> &[T; N] {
        &self.0
    }
}

impl<T, const N: usize> std::ops::DerefMut for HeapArray<T, N> {
    fn deref_mut(&mut self) -> &mut [T; N] {
        &mut self.0
    }
}

impl<T, const N: usize> IntoIterator for HeapArray<T, N> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        (self.0 as Box<[T]>).into_vec().into_iter()
    }
}

impl<'a, T, const N: usize> IntoIterator for &'a HeapArray<T, N> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a, T, const N: usize> IntoIterator for &'a mut HeapArray<T, N> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

impl<T: Js, const N: usize> Js for HeapArray<T, N> {
    fn js(&self) -> String {
        (*self.0).js()
    }
    fn js_nested(&self) -> String {
        (*self.0).js_nested()
    }
    fn js_hosted(&self) -> String {
        (*self.0).js_hosted()
    }
}

impl<T: Js> Js for Option<T> {
    /// An `Option` is a vilan ENUM, and an enum's runtime value on the JS
    /// backend is `[index, ...data]` — so `Some(5)` prints `[ 0, 5 ]` and `None`
    /// prints `[ 1 ]`. The differential is about bytes, and these are the bytes.
    fn js(&self) -> String {
        match self {
            Some(value) => js_items(&[&0i32, value]),
            None => js_items(&[&1i32]),
        }
    }
}

impl<T: Js, E: Js> Js for Result<T, E> {
    fn js(&self) -> String {
        match self {
            Ok(value) => js_items(&[&0i32, value]),
            Err(error) => js_items(&[&1i32, error]),
        }
    }
}

/// The rendering an emitted aggregate uses — a struct's fields, an enum
/// value's `[index, ...data]` — the JS backend's array, in node's layout
/// ([`inspect::array`]). Each item renders as stored ([`Js::js_nested`]):
/// the JS backend converts no aggregate's fields at the host boundary.
pub fn js_items(items: &[&dyn Js]) -> String {
    inspect::array(items.iter().copied(), |item| item.js_nested())
}

impl<T: Js> Js for &T {
    fn js(&self) -> String {
        (*self).js()
    }
    fn js_nested(&self) -> String {
        (*self).js_nested()
    }
    fn js_hosted(&self) -> String {
        (*self).js_hosted()
    }
    fn js_is_number(&self) -> bool {
        (*self).js_is_number()
    }
}

/// A value's own rendering as a `Str` — what an interpolation's non-string
/// half becomes. For the scalars, this IS `std::display`'s `render`.
pub fn js_of<T: Js + ?Sized>(value: &T) -> Str {
    Rc::from(value.js().as_str())
}

/// `print(message)` — `std::io`'s one universal output, bound to
/// `console.log` on the JS backend and to this here.
///
/// NOT an exact match at one value: node's `console.log` special-cases
/// negative zero to `"-0"` (a `util.inspect` behaviour), where [`js_number`]
/// answers `"0"`, the `String(x)`/template-literal/`JSON.stringify` reading —
/// `f64-print-negative-zero.vl` pins the divergence by name, OUTSIDE the
/// native differential (N106).
pub fn print<T: Js + ?Sized>(value: &T) {
    println!("{}", value.js());
}

/// ECMA-262's `Number::toString` for the cases a compiled program reaches —
/// **not** `console.log`'s rendering, which [`print`]'s doc comment carries
/// the one departure of (negative zero).
///
/// Rust's own `{}` is already the shortest round-tripping decimal, which is
/// what JavaScript specifies too, so the body below is only the four places the
/// two disagree — and each is a real difference a corpus program can print, not
/// a hypothetical (`f64-print-boundary.vl`, N106).
pub fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        // Rust writes `inf` / `-inf`.
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if value == 0.0 {
        // JavaScript's `String(-0)` is `"0"`; Rust's is `"-0"`. The sign is
        // observable through `1/x`, and through `print` specifically, whose
        // `console.log` DOES show it — see `print`'s doc comment.
        return "0".to_string();
    }
    let magnitude = value.abs();
    // JavaScript switches to exponential notation outside 1e-6 ..< 1e21; Rust
    // never does. Below that boundary the two agree exactly.
    if !(1e-6..1e21).contains(&magnitude) {
        return js_exponential(value);
    }
    let mut text = format!("{value}");
    // Rust prints `2` for 2.0 as well, so there is no `.0` to strip — but a
    // value formatted through `{:?}` would carry one, and a future caller
    // reaching for that spelling would silently break the differential. Keep the
    // strip so the function is correct for both inputs.
    if let Some(stripped) = text.strip_suffix(".0") {
        text = stripped.to_string();
    }
    text
}

/// The exponential half of [`js_number`]: `1e+21`, `1.5e-7`.
fn js_exponential(value: f64) -> String {
    let formatted = format!("{value:e}");
    // Rust writes `1e21` / `1.5e-7`; JavaScript writes `1e+21` / `1.5e-7` — the
    // POSITIVE exponent carries an explicit sign and the negative one does not.
    match formatted.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => {
            let mut out = String::new();
            let _ = write!(out, "{mantissa}e+{exponent}");
            out
        }
        _ => formatted,
    }
}

// ------------------------------------------------------------ panic paths ---

/// `panic(message)` from the runtime's own checks — a payload with no vilan
/// location. A `String` so [`guarded`] can hand the message back the way the
/// JS `catch` does.
pub fn panic_with(message: &str) -> ! {
    std::panic::panic_any(message.to_string())
}

/// `std::debug::Location` (debugging.md S0): a call site, `file:line:column`.
/// The JS backend's location IS this text; natively it is a `Copy` handle on
/// the literal the emitter wrote, so threading one through a `[track_caller]`
/// call costs a pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Location(pub &'static str);

/// F126: `print(caller())` — the JS backend's location IS its text, so
/// `console.log` writes `file:line:column`; it renders as a `str` does
/// (quoted when nested, though the printer names a nested one `<Location>`
/// before it reaches here).
impl Js for Location {
    fn js(&self) -> String {
        self.0.to_string()
    }
    fn js_nested(&self) -> String {
        inspect::string(self.0)
    }
}

/// E345: a `Location` held in a struct FIELD — a reactive stage keeps the site
/// that made it, for the trace — is its text on the JS backend, so
/// `JSON.stringify` (an aggregate's wire form and canonical hash) writes it as
/// a string; natively it writes the same quoted text and keys as that text,
/// as a `str` does.
impl Json for Location {
    fn json(&self) -> String {
        json_string(self.0)
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Text(str_new(self.0))
    }
}

/// A vilan `panic` — what [`panic_at`] raises: the message, and the site the
/// report names. [`describe_panic`] answers the message alone, so a catcher
/// (`guarded`, a task's failure) sees exactly what the JS `error.message`
/// gives it.
#[derive(Debug)]
pub struct Panic {
    pub message: String,
    pub location: Location,
}

/// `panic(message)` — `std::io::panic`, at `location` (debugging.md S0). An
/// uncaught one prints `panicked at <location>: <message>`, the line the JS
/// build's `Error` prints.
pub fn panic_at(message: &str, location: Location) -> ! {
    std::panic::panic_any(Panic {
        message: message.to_string(),
        location,
    })
}

/// The vilan location a panic payload carries, if it is a vilan `panic`.
pub fn panic_location(payload: &Box<dyn std::any::Any + Send>) -> Option<Location> {
    payload.downcast_ref::<Panic>().map(|panic| panic.location)
}

/// A panic payload's report line: `panicked at <location>: <message>` for a
/// vilan `panic`, the message alone for anything else.
fn panic_report(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(panic) = payload.downcast_ref::<Panic>() {
        return format!("panicked at {}: {}", panic.location.0, panic.message);
    }
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("the program failed")
        .to_string()
}

/// The whole of an emitted program's `main` (tracker F25).
///
/// Node and Rust disagree about what an uncaught error LOOKS like and what it
/// exits with. Node prints the error and exits **1**; Rust prints
/// `thread 'main' panicked at src/main.rs:12:5:`, then the message, then a
/// `note: run with RUST_BACKTRACE=1` line, and exits **101**. A vilan program's
/// failure is the language's, not the backend's, so the native binary answers
/// node's shape: the message on stderr, alone, and exit code 1.
///
/// stdout is untouched either way — which is what the differential compares —
/// so this is about what a SHELL sees, and a shell reading 101 where the JS
/// build gave it 1 is the same program answering two different things.
///
/// The hook is installed for the body's duration rather than for the process,
/// because [`guarded`] installs its own around a `guarded` region and a
/// process-wide hook here would fight it.
///
/// **C14's native leak gate.** With `VILAN_NATIVE_LEAK_CENSUS` set, the body
/// runs on a THREAD of its own and the census is taken after that thread has
/// exited: by then `main`'s frame is gone, the event loop has drained, and
/// every thread-local has been destroyed — the module-level bindings (each a
/// `thread_local!` cell) and the executor's queues among them. So what is
/// still live is exactly what nothing can ever release: a cycle of counted
/// cells. The line goes to stderr, so the differential's stdout comparison
/// never sees it; without the variable nothing here changes.
pub fn main_guard(body: impl FnOnce() + Send + 'static) {
    if std::env::var_os("VILAN_NATIVE_LEAK_CENSUS").is_some() {
        // The main thread's own stack, not a spawned thread's 2 MiB default:
        // the census must not turn a deep recursion the plain build runs into
        // an overflow.
        const CENSUS_STACK: usize = 64 << 20;
        let failed = std::thread::Builder::new()
            .stack_size(CENSUS_STACK)
            .spawn(move || run_guarded_main(body))
            .map(|thread| thread.join().unwrap_or(true))
            .unwrap_or(true);
        process::run_exit_hooks();
        let (minted, released) = cell_census();
        eprintln!(
            "vilan-native: cells minted={minted} live={}",
            minted - released
        );
        // B711 S1b: a program that composed struct keys (`then`) says how many
        // compositions outlived it — none can, a key holding no cell.
        let (composed, dropped) = key::key_census();
        if composed > 0 {
            eprintln!(
                "vilan-native: key compositions minted={composed} live={}",
                composed - dropped
            );
        }
        if failed {
            std::process::exit(1);
        }
        return;
    }
    let failed = run_guarded_main(body);
    // A173 S2: what must be undone at process end whatever the road — the
    // terminal mode `process::keys()` entered, when the `Keys` that owns it
    // never dropped (a failure that left it in an unfinished task).
    process::run_exit_hooks();
    if failed {
        // The hook has already said what happened. `exit` rather than a
        // re-raise, because a re-raise is how 101 comes back.
        std::process::exit(1);
    }
}

/// [`main_guard`] for a `main` that answers its EXIT CODE (`fun main(): i32`):
/// the JS backend writes `process.exit(main())`, so the code is the process's
/// and no microtask the body left runs after it. The body's own frame — its
/// resources' teardowns among them (destruction.md §5/§7) — has ended by the
/// time the code is read; `std::process::exit` runs no destructor itself.
pub fn main_guard_exiting(body: impl FnOnce() -> i32 + Send + 'static) {
    let code = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let answered = std::sync::Arc::clone(&code);
    main_guard(move || answered.store(body(), std::sync::atomic::Ordering::Relaxed));
    std::process::exit(code.load(std::sync::atomic::Ordering::Relaxed));
}

/// [`main_guard`]'s body under node's failure shape; answers whether it
/// failed.
fn run_guarded_main(body: impl FnOnce()) -> bool {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        // A panic somebody is going to CATCH is not a failure yet: the
        // executor catches one at every poll boundary (it is how a task's
        // failure latches) and `guarded` catches one by definition. Printing
        // there would put two or three lines on stderr for one failure where
        // node prints one.
        if is_caught() {
            return;
        }
        eprintln!("{}", panic_report(info.payload()));
    }));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    std::panic::set_hook(previous);
    // F157: a termination that ended the loop under a suspended `main` is the
    // program's end, not its failure.
    outcome.is_err_and(|payload| !payload.is::<executor::TerminationStop>())
}

// How many CATCHING regions the current thread is inside (F25). A counter
// rather than a hook swap per region, because the executor enters one at every
// task poll and `set_hook` allocates.
thread_local! {
    static CAUGHT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether a panic raised right now is going to be caught — read by
/// [`main_guard`]'s hook.
pub fn is_caught() -> bool {
    CAUGHT_DEPTH.with(|depth| depth.get() > 0)
}

/// Marks the current thread as inside a catching region; [`leave_caught`] ends
/// it. Public because [`executor`] is a sibling module, not because a program
/// ever calls it.
pub fn enter_caught() {
    CAUGHT_DEPTH.with(|depth| depth.set(depth.get() + 1));
}

pub fn leave_caught() {
    CAUGHT_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
}

/// `__guarded` — run `body`, answering `Err(message)` if it panicked.
///
/// `native-apps.md` §2.3 (5): the JS helper is a `try`/`catch` returning
/// `[1]` or `[0, message]`, and `catch_unwind` plus a payload downcast is the
/// native shape. The hook is silenced for the duration so a caught panic does
/// not also print a backtrace banner the JS leg has no counterpart for — which
/// would not reach stdout, but does reach a reader of the differential's logs.
pub fn guarded(body: impl FnOnce()) -> Result<(), Str> {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    std::panic::set_hook(previous);
    match outcome {
        Ok(()) => Ok(()),
        Err(payload) => Err(describe_panic(&payload)),
    }
}

/// `__with_finally` — `after` runs whether or not `body` panicked, and a panic
/// keeps travelling.
pub fn with_finally(body: impl FnOnce(), after: impl FnOnce()) {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(after) = self.0.take() {
                after();
            }
        }
    }
    let _guard = Guard(Some(after));
    body();
}

fn describe_panic(payload: &Box<dyn std::any::Any + Send>) -> Str {
    if let Some(panic) = payload.downcast_ref::<Panic>() {
        Rc::from(panic.message.as_str())
    } else if let Some(message) = payload.downcast_ref::<String>() {
        Rc::from(message.as_str())
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        Rc::from(*message)
    } else {
        Rc::from("panicked")
    }
}

// --------------------------------------------------------------- the cell ---

/// `Shared<T>` — the counted box the JS backend spells `{ v: value }`.
///
/// S1a's cell, per the brief: `Rc<RefCell<..>>`, with C14 S4's real counting a
/// later slice. Cloning is another handle to the SAME cell, which is what makes
/// it the box a `SignalCell` is built out of.
pub struct Shared<T> {
    inner: Rc<Slot<T>>,
}

/// The sentence a REENTRANT cell access dies with (F39): a read or a write of
/// a cell while a `&mut` view of the same cell is live — `update`'s closure
/// reading the cell it is updating through a handle the compiler could not
/// see was the same one (an alias that arrived as a parameter). The JS backend
/// answers the in-progress value there, because its view and its cell are one
/// object; safe Rust has no second view of storage under mutation to answer
/// with, so the program stops, and says why, instead of printing Rust's
/// `already mutably borrowed`.
///
/// F102: the same collision through §6.9's capture cell — a call holding a
/// view of a captured `mut` binding runs a closure that touches the binding,
/// one the compiler could not see arrive (a closure in a list the call was
/// handed). The sentence names both.
pub const REENTRANT_READ: &str = "a cell was read while it is being updated: a second path \
    reached a cell under a live view of it (a read inside `update` through another handle, or \
    a closure touching a captured binding a call holds a view of; the JS backend answers the \
    in-progress value, and the native backend cannot)";

/// What a [`Shared`] handle points at: the value, and the identity stamp
/// [`Shared::identity`] takes on the first ask (`0` until then).
///
/// The stamp lives on the CELL, beside its value, exactly where the JS
/// backend's `__shared_identity` puts its `__id` — so every handle reads the
/// one number, and a cell nothing asks about never takes one.
struct Slot<T> {
    value: RefCell<T>,
    identity: std::cell::Cell<i32>,
}

thread_local! {
    /// The next identity to stamp — `__shared_identity_next`, which starts at 1.
    static NEXT_IDENTITY: std::cell::Cell<i32> = const { std::cell::Cell::new(1) };
}

/// C14's native leak gate: how many cells the program has MINTED and how many
/// it has RELEASED (the last strong handle dropped, so the slot and its value
/// went with it). Process-wide rather than thread-local because the census is
/// read AFTER the program's thread — and its thread-locals — are gone; two
/// counters rather than one live count so a census can say how much a program
/// allocated as well as what it kept.
static CELLS_MINTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CELLS_RELEASED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A cell's storage going away is a RELEASE — counted for C14's leak gate.
impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        CELLS_RELEASED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The counted-`Shared` census (C14, re-scoped as the native leak gate):
/// `(minted, released)` so far. What is minted and never
/// released at process end is a cell something still holds — a module-level
/// binding (a leak by design, `reactive-pipeline.md` §2.4) or a cycle nothing
/// broke.
pub fn cell_census() -> (u64, u64) {
    (
        CELLS_MINTED.load(std::sync::atomic::Ordering::Relaxed),
        CELLS_RELEASED.load(std::sync::atomic::Ordering::Relaxed),
    )
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared {
            inner: Rc::clone(&self.inner),
        }
    }
}

impl<T> Shared<T> {
    /// The cell's identity: the same for every handle to one cell — what
    /// `show::shared` cuts a cycle by (debugging.md S1b).
    pub fn address(&self) -> usize {
        Rc::as_ptr(&self.inner) as *const () as usize
    }

    pub fn new(value: T) -> Self {
        Shared {
            inner: {
                CELLS_MINTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Rc::new(Slot {
                    value: RefCell::new(value),
                    identity: std::cell::Cell::new(0),
                })
            },
        }
    }

    /// Reads the cell. Rule 4 is checked by *vilan*, and rustc sees only the
    /// emitted code — so a violated invariant is this borrow panicking with a
    /// message rather than a compile error. That is R3's ruled residue, and it
    /// is honest: it stops the program at the aliasing read instead of reading
    /// through it.
    pub fn get(&self) -> T
    where
        T: Clone,
    {
        match self.inner.value.try_borrow() {
            Ok(value) => value.clone(),
            Err(_) => panic_with(REENTRANT_READ),
        }
    }

    pub fn set(&self, value: T) {
        *self.borrow_mut() = value;
    }

    /// A SCOPED read of the cell (F62): `read` sees the value in place and
    /// answers what it takes out of it — a field, copied — and the borrow ends
    /// when the call does.
    ///
    /// The emitter's spelling of a field read through either view,
    /// `cell.read().n` and `cell.write().n`. [`Shared::get`] answered the first
    /// by copying the WHOLE value to read one field of it, and the second had
    /// no spelling at all: a `borrow_mut()` held as a temporary lives to the
    /// end of its statement, so `a.write().n = a.write().n + 1` met its own
    /// live borrow at the left side. A borrow scoped to the closure has nothing
    /// left to collide with. An aliasing read inside `update` panics here as it
    /// does in [`Shared::get`].
    pub fn read_with<R>(&self, read: impl FnOnce(&T) -> R) -> R {
        match self.inner.value.try_borrow() {
            Ok(value) => read(&value),
            Err(_) => panic_with(REENTRANT_READ),
        }
    }

    /// A shared VIEW of the cell for the length of one call (F49): a `&self`
    /// call or a `&` argument over a boxed binding reads the value in place
    /// instead of copying all of it out ([`Shared::get`]). The emitter holds
    /// the guard in a `let` of the call's own block, taken after every
    /// by-value argument is evaluated, so it ends when the call does. A write
    /// of the same cell while it is live — a closure the callee runs that
    /// writes the binding — panics here as an aliasing read does in
    /// [`Shared::get`], with the runtime's own sentence.
    pub fn borrow(&self) -> std::cell::Ref<'_, T> {
        match self.inner.value.try_borrow() {
            Ok(value) => value,
            Err(_) => panic_with(REENTRANT_READ),
        }
    }

    /// `Shared::write()` USED AS A PLACE — `cell.write().push(x)`,
    /// `cell.write().field = y` (F20).
    ///
    /// On the JS backend `read()` and `write()` are the same property access
    /// (`cell.v`) and the difference is only what the program does with it; here
    /// they are two different things, because a read COPIES out of the cell
    /// (`get`) and a write has to reach the slot. `cell.write() = value` is the
    /// assignment form and the emitter renders it as [`Shared::set`]; every other
    /// use of the view is this borrow.
    ///
    /// A `RefCell` borrow, so an aliasing write — rule 4, which *vilan* checks
    /// and rustc cannot see — panics at the read instead of reading through it.
    /// That is R3's ruled residue and the same stance [`Shared::get`] takes.
    pub fn borrow_mut(&self) -> std::cell::RefMut<'_, T> {
        match self.inner.value.try_borrow_mut() {
            Ok(value) => value,
            Err(_) => panic_with(REENTRANT_READ),
        }
    }

    /// The count, for the measurement C14 S4 will want and for tests here.
    pub fn strong_count(&self) -> usize {
        Rc::strong_count(&self.inner)
    }

    /// This CELL's identity — the same number for every handle to one cell,
    /// different for every other cell, stable for a run (`shared.vl`'s
    /// `identity(self): i32`).
    ///
    /// STAMPED on the first ask from a counter that starts at 1, as the JS
    /// backend's `__shared_identity` stamps `cell.__id` — so a program that
    /// asks in the same order gets the same numbers on both backends. It had
    /// been the cell's address, narrowed to `i53` as an `i64`: rustc refused
    /// every `fun .. : i32` that returned it (kolt's server reaches
    /// `std::reactive::cell_identity` through its `[rpc]` methods, F40's exit),
    /// and an address narrowed to the declared `i32` could collide between two
    /// live cells, which a counter cannot.
    pub fn identity(&self) -> i32 {
        let stamped = self.inner.identity.get();
        if stamped != 0 {
            return stamped;
        }
        let minted = NEXT_IDENTITY.with(|next| {
            let minted = next.get();
            next.set(minted.wrapping_add(1));
            minted
        });
        self.inner.identity.set(minted);
        minted
    }

    /// The back-edge handle (`shared.vl`'s `downgrade`): it names the cell and
    /// does not keep it alive.
    pub fn downgrade(&self) -> Weak<T> {
        Weak {
            inner: Rc::downgrade(&self.inner),
        }
    }
}

/// Reference equality, which is what `==` between two cells means on the JS
/// backend: a `Shared` is an object there, and two of them compare `===`, so
/// the answer is whether they are the SAME cell. Cloning a handle keeps the
/// answer `true`, which is the property the reactive code relies on.
impl<T> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }
}

/// A cell prints as the object the JS backend spells it with: `{ v: value }`,
/// with node's spacing.
impl<T: Js> Js for Shared<T> {
    fn js(&self) -> String {
        let value = self.inner.value.borrow();
        inspect::object(&[("v", &*value as &dyn Js)])
    }
}

/// `Weak<T>` — a handle that names a [`Shared`] cell without keeping it alive.
///
/// On the JS backend `downgrade` is the identity and `upgrade` is always
/// `Some`, because nothing counts there; here the count is real, so `upgrade`
/// answers `None` once the last strong handle is gone. `shared.vl`'s own note
/// says that is the shape landing ahead of the guarantee, and a program written
/// against the `Option` keeps working either way.
pub struct Weak<T> {
    inner: rc::Weak<Slot<T>>,
}

impl<T> Clone for Weak<T> {
    fn clone(&self) -> Self {
        Weak {
            inner: rc::Weak::clone(&self.inner),
        }
    }
}

impl<T> Weak<T> {
    /// A strong handle to the cell, or `None` if the cell is gone. The `Some`
    /// case RETAINS.
    pub fn upgrade(&self) -> Option<Shared<T>> {
        self.inner.upgrade().map(|inner| Shared { inner })
    }
}

impl<T> PartialEq for Weak<T> {
    fn eq(&self, other: &Self) -> bool {
        rc::Weak::ptr_eq(&self.inner, &other.inner)
    }
}

/// On the JS backend `downgrade` is the identity, so a weak handle prints as
/// the cell it names.
impl<T: Js> Js for Weak<T> {
    fn js(&self) -> String {
        match self.upgrade() {
            Some(cell) => cell.js(),
            None => "undefined".to_string(),
        }
    }
}

/// The box a MUTABLY-CAPTURED binding becomes (spec §6.9: a closure captures
/// the BINDING, so a binding two closures write is a shared cell).
///
/// R3 ruled v1 boxes every one of them and MEASURES; C15's capture-mode
/// analysis — by-value copies for bindings never written after capture — is the
/// later item that measurement pays for. This is a plain alias of [`Shared`],
/// named separately so the emitted source says which rule put it there.
pub type Captured<T> = Shared<T>;

/// B724: a `&mut` parameter some closure captures, as the body sees it — a
/// [`Captured`] cell filled from the caller's place on entry, and written back
/// to that place when the guard drops: at every return, and on a panic's
/// unwind, so a caller that catches the panic reads what the body wrote, as it
/// does on the JS backend, where the place IS the object.
///
/// A closure cannot hold the loan itself: every closure is an `Rc<dyn Fn>`,
/// which owns its captures for as long as any handle lives. The copy is the
/// place observably because the place is loaned exclusively to the body for
/// the call, and no closure that captures it outlives the call (C16).
pub struct WriteBack<'a, T: Clone> {
    target: &'a mut T,
    cell: Captured<T>,
}

impl<'a, T: Clone> WriteBack<'a, T> {
    pub fn new(target: &'a mut T) -> Self {
        let cell = Captured::new(target.clone());
        WriteBack { target, cell }
    }

    /// Another handle to the cell — what the body names the parameter by.
    pub fn cell(&self) -> Captured<T> {
        self.cell.clone()
    }
}

impl<T: Clone> Drop for WriteBack<'_, T> {
    fn drop(&mut self) {
        // Not [`Shared::get`]: a write back during an unwind that met the
        // cell still borrowed would panic inside a panic. The place keeps
        // the value it had at the last settled write instead.
        if let Ok(value) = self.cell.inner.value.try_borrow() {
            *self.target = value.clone();
        }
    }
}

// ------------------------------------------------------- reference equality ---

/// The equality a value holding a FUNCTION has: JavaScript's `===`, which for a
/// function value is reference identity (F20).
///
/// The emitter writes `Rc::ptr_eq` directly for a field that IS a closure. This
/// trait is for the ones that merely CONTAIN one — `std::http`'s
/// `Server.upgrade_handler: Option<|Request| void>`, and an enum payload the
/// same way — where the derive cannot help because `Rc<dyn Fn>` implements no
/// `PartialEq` at any depth. The impls are written out rather than blanketed
/// over `T: PartialEq`, which would overlap; the emitter reaches this only for a
/// type whose rendering mentions `dyn Fn`, and refuses BY NAME for a shape with
/// no impl here.
pub trait ReferenceEq {
    fn reference_eq(&self, other: &Self) -> bool;
}

impl<T: ?Sized> ReferenceEq for Rc<T> {
    fn reference_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(self, other)
    }
}

impl<T: ReferenceEq> ReferenceEq for Option<T> {
    fn reference_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Some(left), Some(right)) => left.reference_eq(right),
            (None, None) => true,
            _ => false,
        }
    }
}

impl<T: ReferenceEq> ReferenceEq for Vec<T> {
    fn reference_eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .zip(other.iter())
                .all(|(left, right)| left.reference_eq(right))
    }
}

/// F133: a fixed array of closures compares element by element, as a `Vec`
/// of them does — `[|i32| i32; 2]` in a `[derive(..)]`d struct's field.
impl<T: ReferenceEq, const N: usize> ReferenceEq for [T; N] {
    fn reference_eq(&self, other: &Self) -> bool {
        self.iter()
            .zip(other.iter())
            .all(|(left, right)| left.reference_eq(right))
    }
}

/// F133: the same for a fixed array past the inline threshold (F122).
impl<T: ReferenceEq, const N: usize> ReferenceEq for HeapArray<T, N> {
    fn reference_eq(&self, other: &Self) -> bool {
        self.0.reference_eq(&other.0)
    }
}

/// F136: a map of closures — a handler table, `HashMap<str, |i32| i32>` —
/// compares as std's `HashMap` equality does (I9: the same keys, ORDER-
/// INSENSITIVE), each value by reference. The key a `NativeMap` stores beside
/// its value is an entry tuple (below).
impl<K: std::hash::Hash + Eq + Clone, V: ReferenceEq> ReferenceEq for Map<K, V> {
    fn reference_eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self.iter().all(|(key, value)| {
                other
                    .get(key)
                    .is_some_and(|theirs| value.reference_eq(theirs))
            })
    }
}

/// F136: a map's `(key, value)` entry: the key compares BY VALUE (a key is
/// hashable, so it holds no closure), the value by reference.
impl<K: PartialEq, V: ReferenceEq> ReferenceEq for (K, V) {
    fn reference_eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.1.reference_eq(&other.1)
    }
}

/// A cell compares by IDENTITY (its `PartialEq` is `ptr_eq` already), which is
/// JavaScript's `===` on the object it is there. So an `Option` or a `Vec` of a
/// cell holding closures has reference equality too: `Option<Shared<List<||
/// void>>>`, an owner's lazily allocated cleanup list.
impl<T> ReferenceEq for Shared<T> {
    fn reference_eq(&self, other: &Self) -> bool {
        self == other
    }
}

impl<T> ReferenceEq for Weak<T> {
    fn reference_eq(&self, other: &Self) -> bool {
        self == other
    }
}

/// [`ReferenceEq::reference_eq`] as a free function, so the emitter can spell it
/// without naming the trait at the site.
pub fn reference_eq<T: ReferenceEq + ?Sized>(left: &T, right: &T) -> bool {
    left.reference_eq(right)
}

// -------------------------------------------------------- trait objects ---

/// `dyn Trait` (A124 R3): the FAT POINTER a trait object is natively — F1's
/// shape, the one a closure already takes (`Rc<dyn Fn(..)>`), applied to a
/// trait's table instead of a call signature.
///
/// `T` is always `dyn Object..`, a Rust trait the emitter writes per object
/// type (the vilan trait at its arguments) with one method per slot, so the
/// two words are the value pointer and Rust's own vtable for it. The table has
/// the members a call reaches through an object and NO drop slot a vilan
/// program can observe: an object holds no resource (refused at the coercion),
/// so what the pointer's drop runs is the ordinary memory release the value
/// would have had unerased.
///
/// Counted, because an object is COPIED like the value it erased and a copy
/// that shares its pointee is only unobservable while nothing writes through
/// one. Nothing can: the emitter refuses a `&mut self` slot by name, and every
/// other member reads the value (`self`) or copies it first (`mut self`).
pub struct Dyn<T: ?Sized> {
    object: Rc<T>,
}

impl<T: ?Sized> Dyn<T> {
    /// The erasure. `Rc<Concrete>` coerces to `Rc<dyn Object..>` at this
    /// argument position, which is the whole of building the pair.
    pub fn new(object: Rc<T>) -> Self {
        Dyn { object }
    }

    /// The erased value, for a slot call (`ObjectSrc::get(x.object())`).
    pub fn object(&self) -> &T {
        &self.object
    }

    /// The erased value's POINTER, for a slot that consumes its receiver
    /// (`own self`, B470): `ObjectFlow::start(x.into_object())`.
    pub fn into_object(self) -> Rc<T> {
        self.object
    }
}

/// The value behind a consuming slot's pointer: moved out when the pointer is
/// the only one — a `[resource]` object always is, since it is move-only — and
/// copied out otherwise, as a borrowing slot always did (B470).
pub fn unshare<T: Clone>(object: Rc<T>) -> T {
    Rc::try_unwrap(object).unwrap_or_else(|shared| (*shared).clone())
}

impl<T: ?Sized> Clone for Dyn<T> {
    fn clone(&self) -> Self {
        Dyn {
            object: Rc::clone(&self.object),
        }
    }
}

/// `==` on an object is refused by the checker (a `dyn` implements no
/// `PartialEq`); this exists so an aggregate HOLDING one can derive its own,
/// and it is identity, the only equality two erased values have without one.
impl<T: ?Sized> PartialEq for Dyn<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.object, &other.object)
    }
}

/// B436: an object printed ITSELF prints as the value it erased — the JS
/// backend hands the host the value, not its `[ value, table ]` pair, at an
/// `any` parameter (`print`). B503: so does an object in a LIST handed there,
/// which the JS backend maps element-wise ([`Js::js_hosted`]). NESTED in any
/// other container the JS backend still holds the pair, and the table carries
/// its slots on its PROTOTYPE, so node prints it `[ value, {} ]`; that is
/// reproduced here, the value rendered through the object's `Js` supertrait.
impl<T: ?Sized + Js> Js for Dyn<T> {
    fn js(&self) -> String {
        self.object.js()
    }

    fn js_nested(&self) -> String {
        js_items(&[&Delegate(&*self.object), &EmptyObject])
    }

    fn js_hosted(&self) -> String {
        self.object.js_nested()
    }
}

/// A `Js` value behind a reference that may be unsized — a trait object's
/// value — as a sized `&dyn Js` an [`inspect`] container can hold.
struct Delegate<'a, T: ?Sized>(&'a T);

impl<T: ?Sized + Js> Js for Delegate<'_, T> {
    fn js(&self) -> String {
        self.0.js()
    }
    fn js_nested(&self) -> String {
        self.0.js_nested()
    }
    fn js_hosted(&self) -> String {
        self.0.js_hosted()
    }
    fn js_is_number(&self) -> bool {
        self.0.js_is_number()
    }
}

/// `{}` — a trait object's method table as node prints it (its slots are on
/// its prototype, so it has no own keys).
struct EmptyObject;

impl Js for EmptyObject {
    fn js(&self) -> String {
        "{}".to_string()
    }
}

impl<T: ?Sized + Json> Json for Dyn<T> {
    fn json(&self) -> String {
        json_array(&[self.object.json(), "{}".to_string()])
    }
}

// ------------------------------------------------------------------ lazy ---

/// `proposal/lazy.md` §5's memo cell — the ONE shape both lazy positions share
/// (a `lazy` parameter and a `lazy let` module binding), and the native twin of
/// the JS backend's `__lazy` / `__force` pair.
///
/// `{ name, state, value, thunk }` is the paper's shape and the states are its
/// four. `Running` IS the cycle trap: an initializer that transitively touches
/// its own binding re-enters [`Lazy::force`] and finds its own flag set, which
/// is a clear panic rather than a silent hang. A panicking thunk POISONS (§6a):
/// the failure propagates at the touching site and every later touch re-panics
/// naming the poison, because retrying would turn "at most once" into "at least
/// once per attempt".
///
/// The thunk is dropped after a successful force, so everything it captured is
/// released once the value exists — the JS helper's `cell.thunk = null`.
///
/// Counted, because a `lazy` argument FORWARDED into another lazy position
/// travels as the same cell however deep the chain: one memo, and the eventual
/// first read forces the original thunk.
pub struct Lazy<T> {
    inner: Rc<LazyCell<T>>,
}

struct LazyCell<T> {
    name: Str,
    state: std::cell::Cell<LazyState>,
    value: RefCell<Option<T>>,
    /// The poison's message, kept so every later touch can name it.
    poison: RefCell<Option<Str>>,
    thunk: RefCell<Option<Box<dyn FnOnce() -> T>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LazyState {
    Pending,
    Running,
    Done,
    Poisoned,
}

impl<T> Clone for Lazy<T> {
    fn clone(&self) -> Self {
        Lazy {
            inner: Rc::clone(&self.inner),
        }
    }
}

impl<T> Lazy<T> {
    /// `__lazy(name, thunk)`. The name is carried because the cycle and poison
    /// messages have to say WHICH binding, and the forcing site has no other way
    /// to know.
    pub fn new(name: &str, thunk: impl FnOnce() -> T + 'static) -> Self {
        Lazy {
            inner: Rc::new(LazyCell {
                name: str_new(name),
                state: std::cell::Cell::new(LazyState::Pending),
                value: RefCell::new(None),
                poison: RefCell::new(None),
                thunk: RefCell::new(Some(Box::new(thunk))),
            }),
        }
    }

    /// An already-evaluated cell — what M81's eager set would build if the
    /// emitter ever needed a cell for a value it had in hand.
    pub fn ready(value: T) -> Self {
        Lazy {
            inner: Rc::new(LazyCell {
                name: str_new(""),
                state: std::cell::Cell::new(LazyState::Done),
                value: RefCell::new(Some(value)),
                poison: RefCell::new(None),
                thunk: RefCell::new(None),
            }),
        }
    }

    /// `__force(cell)` — the read every use of a `lazy` binding goes through,
    /// which is the whole of "the parameter reads as a plain `T`".
    pub fn force(&self) -> T
    where
        T: Clone,
    {
        match self.inner.state.get() {
            LazyState::Done => {
                return self
                    .inner
                    .value
                    .borrow()
                    .clone()
                    .expect("a forced lazy cell holds its value");
            }
            LazyState::Running => {
                panic_with(&format!("lazy initialization cycle: `{}`", self.inner.name));
            }
            LazyState::Poisoned => {
                let reason = self.inner.poison.borrow().clone();
                panic_with(&format!(
                    "lazy `{}` is poisoned: its initializer panicked: {}",
                    self.inner.name,
                    reason.unwrap_or_else(|| str_new("panicked"))
                ));
            }
            LazyState::Pending => {}
        }
        let thunk = self
            .inner
            .thunk
            .borrow_mut()
            .take()
            .expect("a pending lazy cell holds its thunk");
        self.inner.state.set(LazyState::Running);
        // The JS helper's `try`/`catch`: the failure is stored, the state goes
        // to poisoned, and the panic keeps travelling from where it was thrown.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let produced = std::panic::catch_unwind(std::panic::AssertUnwindSafe(thunk));
        std::panic::set_hook(previous);
        match produced {
            Ok(value) => {
                *self.inner.value.borrow_mut() = Some(value.clone());
                self.inner.state.set(LazyState::Done);
                value
            }
            Err(payload) => {
                *self.inner.poison.borrow_mut() = Some(describe_panic(&payload));
                self.inner.state.set(LazyState::Poisoned);
                std::panic::resume_unwind(payload);
            }
        }
    }
}

/// `__force` as a free function, so the emitter can spell it without naming the
/// type's own method on a value whose type it is writing inline.
pub fn force<T: Clone>(cell: &Lazy<T>) -> T {
    cell.force()
}

/// A cell is its VALUE wherever one is printed or compared: the cell is the
/// deferral, not a wrapper the program can see. Both force, which is what
/// "fully transparent" means.
impl<T: Js + Clone> Js for Lazy<T> {
    fn js(&self) -> String {
        self.force().js()
    }
    fn js_nested(&self) -> String {
        self.force().js_nested()
    }
    fn js_hosted(&self) -> String {
        self.force().js_hosted()
    }
    fn js_is_number(&self) -> bool {
        self.force().js_is_number()
    }
}

impl<T: PartialEq + Clone> PartialEq for Lazy<T> {
    fn eq(&self, other: &Self) -> bool {
        self.force() == other.force()
    }
}

impl<T: Json + Clone> Json for Lazy<T> {
    fn json(&self) -> String {
        self.force().json()
    }
}

// ------------------------------------------------------------ collections ---

/// `Map<K, V>` — INSERTION-ORDERED, because a JS `Map` is and the differential
/// compares what a program prints when it walks one.
///
/// Keyed by the canonical hash the `CanonicalHash` intrinsic already computes
/// on the JS side (`JSON.stringify` for an object, the value itself for a
/// scalar); here the key's own `Hash`/`Eq` stand in, which is the same
/// equivalence for every key type in S1a's scope.
///
/// A slot is `(key, Option<value>)`: the TOMBSTONE a removal leaves sits on
/// the value (B689, hash-map-lend.md §2). An emptied slot's key stays until
/// [`Map::compact`] drops it; the index never names one. This is std's
/// one-parameter `HashTable<V>` (a `Map<Hash, V>`); `HashMap`/`HashSet` are
/// over [`NativeMap`], which keeps the original key beside the slot (M191).
pub struct Map<K, V> {
    index: HashMap<K, usize>,
    entries: Vec<(K, Option<V>)>,
    live: usize,
}

impl<K: std::hash::Hash + Eq + Clone, V> Default for Map<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: std::hash::Hash + Eq + Clone, V> Map<K, V> {
    pub fn new() -> Self {
        Map {
            index: HashMap::new(),
            entries: Vec::new(),
            live: 0,
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        match self.index.get(&key) {
            // A re-insert keeps the ORIGINAL position, exactly as a JS `Map`
            // does — the order is first-insertion order, not last-write order.
            Some(slot) => self.entries[*slot] = (key, Some(value)),
            None => {
                self.index.insert(key.clone(), self.entries.len());
                self.entries.push((key, Some(value)));
                self.live += 1;
            }
        }
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.index
            .get(key)
            .and_then(|slot| self.entries[*slot].1.as_ref())
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(key)
    }

    pub fn remove(&mut self, key: &K) {
        if let Some(slot) = self.index.remove(key)
            && self.entries[slot].1.take().is_some()
        {
            self.live -= 1;
            self.compact_if_sparse();
        }
    }

    /// M91's rule: compact once the tombstones outnumber the live entries.
    fn compact_if_sparse(&mut self) {
        if self.entries.len() - self.live > self.live {
            self.compact();
        }
    }

    /// Drops the removed entries' slots once they outnumber the live ones
    /// (M91), keeping the live ones in INSERTION order — the order a walk
    /// answers is the contract (`reactive-maps-sets.md` Q7), so this must not
    /// move one live entry past another.
    ///
    /// A removal only empties its slot, so without this a map that churned
    /// through 200,000 keys and holds one walked 200,000 slots on every
    /// iteration (0.13–0.16 s for 2,000 walks against 0.001 s fresh) and held
    /// its high-water memory for good. Compacting when the tombstones exceed
    /// the live entries keeps a walk within twice the live count, at a cost
    /// amortized over the removals that made the tombstones: each compaction
    /// is O(slots) and follows at least as many removals as live entries
    /// remain. The storage is released down to twice what is live.
    fn compact(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        let mut kept = Vec::with_capacity(self.live);
        for (key, value) in entries {
            if value.is_none() {
                continue;
            }
            if let Some(slot) = self.index.get_mut(&key) {
                *slot = kept.len();
            }
            kept.push((key, value));
        }
        self.entries = kept;
        let floor = self.live.max(8) * 2;
        self.index.shrink_to(floor);
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        self.iter().map(|(key, _)| key.clone()).collect()
    }

    pub fn values(&self) -> Vec<V>
    where
        V: Clone,
    {
        self.iter().map(|(_, value)| value.clone()).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries
            .iter()
            .filter_map(|(key, value)| value.as_ref().map(|value| (key, value)))
    }
}

impl<K: std::hash::Hash + Eq + Clone, V: Clone> Clone for Map<K, V> {
    fn clone(&self) -> Self {
        Map {
            index: self.index.clone(),
            entries: self.entries.clone(),
            live: self.live,
        }
    }
}

/// `Set<T>` — insertion-ordered for the same reason [`Map`] is.
pub struct Set<T> {
    entries: Map<T, ()>,
}

impl<T: std::hash::Hash + Eq + Clone> Default for Set<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: std::hash::Hash + Eq + Clone> Set<T> {
    pub fn new() -> Self {
        Set {
            entries: Map::new(),
        }
    }

    pub fn insert(&mut self, value: T) {
        self.entries.insert(value, ());
    }

    pub fn contains(&self, value: &T) -> bool {
        self.entries.contains_key(value)
    }

    pub fn remove(&mut self, value: &T) {
        self.entries.remove(value);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn values(&self) -> Vec<T> {
        self.entries.keys()
    }
}

impl<T: std::hash::Hash + Eq + Clone> Clone for Set<T> {
    fn clone(&self) -> Self {
        Set {
            entries: self.entries.clone(),
        }
    }
}

/// `NativeMap<K, V>` — std's `std::js::native_map` table, the ONE table under
/// `HashMap<K, V>` and `HashSet<T>` (M191, hash-map-lend.md §10): keyed by the
/// canonical [`Hash`] the vilan side computes (`key.hash()`), and storing the
/// ORIGINAL key beside an `Option<V>` slot, INSERTION-ordered as a JS `Map` is.
///
/// The slot is a real `Option<V>` in memory, so [`NativeMap::lend`] reads it
/// in place and [`NativeMap::slot`] hands it out as a `&mut Option<V>` — the
/// view `HashMap::slot` answers. A slot holding `None` is a TOMBSTONE: no
/// lookup, count or walk sees it. Only `slot` can leave one (a view written
/// `None`, or a miss never filled), and the table cannot see the view end, so
/// the slot last lent is PENDING and every write ([`NativeMap::insert`],
/// [`NativeMap::remove`], [`NativeMap::slot`]) settles it first: still `None`,
/// its key is deleted (written again, it goes last); `Some`, it stays put. A
/// table therefore holds at most one tombstone that the index still names.
///
/// `live` counts the `Some` slots OTHER than the pending one, whose state is
/// read when asked ([`NativeMap::len`]), so a count is O(1) with no write.
pub struct NativeMap<K, V> {
    index: HashMap<Hash, usize>,
    entries: Vec<(Hash, K, Option<V>)>,
    live: usize,
    pending: Option<usize>,
}

impl<K, V> Default for NativeMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> NativeMap<K, V> {
    pub fn new() -> Self {
        NativeMap {
            index: HashMap::new(),
            entries: Vec::new(),
            live: 0,
            pending: None,
        }
    }

    /// The pending slot made final: a `Some` joins `live`, a `None` loses its
    /// key (the index forgets it and M91's rule may compact).
    fn settle(&mut self) {
        let Some(slot) = self.pending.take() else {
            return;
        };
        if self.entries[slot].2.is_some() {
            self.live += 1;
        } else {
            self.index.remove(&self.entries[slot].0);
            self.compact_if_sparse();
        }
    }

    /// Stores `value` under `hash`, keeping `key` beside it. A present key
    /// keeps its ORIGINAL position (first-insertion order, a JS `Map`'s); its
    /// stored key is replaced with the one given, which hashes the same.
    pub fn insert(&mut self, hash: Hash, key: K, value: V) {
        self.settle();
        match self.index.get(&hash) {
            Some(slot) => {
                let entry = &mut self.entries[*slot];
                entry.1 = key;
                entry.2 = Some(value);
            }
            None => {
                self.index.insert(hash.clone(), self.entries.len());
                self.entries.push((hash, key, Some(value)));
                self.live += 1;
            }
        }
    }

    pub fn get(&self, hash: &Hash) -> Option<&V> {
        self.index
            .get(hash)
            .and_then(|slot| self.entries[*slot].2.as_ref())
    }

    /// The value under `hash`, writable in place, when the key is held — a
    /// key's entry step (B711 S3b). Unlike [`NativeMap::slot`] it never
    /// creates the entry, and the slot it lends stays `Some`, so nothing is
    /// left pending.
    pub fn get_mut(&mut self, hash: &Hash) -> Option<&mut V> {
        let slot = *self.index.get(hash)?;
        self.entries[slot].2.as_mut()
    }

    /// The key held under `hash`, when its slot is `Some`.
    pub fn key(&self, hash: &Hash) -> Option<&K> {
        self.index.get(hash).and_then(|slot| {
            let (_, key, value) = &self.entries[*slot];
            value.as_ref().map(|_| key)
        })
    }

    /// `read` called once with the slot under `hash` — `&Some(value)` IN
    /// PLACE while the key is held, `&None` otherwise — answering what `read`
    /// answers. Nothing is cloned (`NativeMap::lend`).
    pub fn lend<U>(&self, hash: &Hash, read: impl FnOnce(&Option<V>) -> U) -> U {
        match self.index.get(hash) {
            Some(slot) => read(&self.entries[*slot].2),
            None => read(&None),
        }
    }

    /// The slot under `hash`, writable in place: a present key's own slot
    /// (its position kept), or a fresh `None` slot appended LAST under `key`
    /// for an absent one. The slot is pending until the next write settles it.
    pub fn slot(&mut self, hash: Hash, key: K) -> &mut Option<V> {
        self.settle();
        let slot = match self.index.get(&hash) {
            Some(slot) => {
                if self.entries[*slot].2.is_some() {
                    self.live -= 1;
                }
                *slot
            }
            None => {
                let slot = self.entries.len();
                self.index.insert(hash.clone(), slot);
                self.entries.push((hash, key, None));
                slot
            }
        };
        self.pending = Some(slot);
        &mut self.entries[slot].2
    }

    pub fn contains_key(&self, hash: &Hash) -> bool {
        self.get(hash).is_some()
    }

    pub fn remove(&mut self, hash: &Hash) {
        self.settle();
        if let Some(slot) = self.index.remove(hash)
            && self.entries[slot].2.take().is_some()
        {
            self.live -= 1;
            self.compact_if_sparse();
        }
    }

    /// M91's rule: compact once the dead slots outnumber the live entries.
    /// Only ever reached with nothing pending (both callers settle first).
    fn compact_if_sparse(&mut self) {
        if self.entries.len() - self.live > self.live {
            self.compact();
        }
    }

    /// Drops the dead slots, keeping the live ones in INSERTION order (the
    /// walk's order is the contract) and pointing the index at their new
    /// places; the storage is released down to twice what is live. [`Map`]'s
    /// compaction, over the hash each entry carries.
    fn compact(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        let mut kept = Vec::with_capacity(self.live);
        for entry in entries {
            if entry.2.is_none() {
                continue;
            }
            if let Some(slot) = self.index.get_mut(&entry.0) {
                *slot = kept.len();
            }
            kept.push(entry);
        }
        self.entries = kept;
        let floor = self.live.max(8) * 2;
        self.index.shrink_to(floor);
    }

    pub fn len(&self) -> usize {
        self.live
            + self
                .pending
                .is_some_and(|slot| self.entries[slot].2.is_some()) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The held entries in insertion order, tombstones skipped.
    pub fn iter(&self) -> impl Iterator<Item = (&Hash, &K, &V)> {
        self.entries
            .iter()
            .filter_map(|(hash, key, slot)| slot.as_ref().map(|value| (hash, key, value)))
    }

    pub fn hashes(&self) -> Vec<Hash> {
        self.iter().map(|(hash, _, _)| hash.clone()).collect()
    }

    pub fn keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        self.iter().map(|(_, key, _)| key.clone()).collect()
    }

    pub fn values(&self) -> Vec<V>
    where
        V: Clone,
    {
        self.iter().map(|(_, _, value)| value.clone()).collect()
    }

    pub fn entries(&self) -> Vec<(K, V)>
    where
        K: Clone,
        V: Clone,
    {
        self.iter()
            .map(|(_, key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

/// A copy carries the pending mark with the slot it names (§10 rule 4).
impl<K: Clone, V: Clone> Clone for NativeMap<K, V> {
    fn clone(&self) -> Self {
        NativeMap {
            index: self.index.clone(),
            entries: self.entries.clone(),
            live: self.live,
            pending: self.pending,
        }
    }
}

/// Entry-wise in insertion order, and as unreachable from a vilan program as
/// [`Map`]'s (`PartialEq for Map` below says why): std's own `HashMap` /
/// `HashSet` equality is the order-insensitive one every `==` reaches.
impl<K: PartialEq, V: PartialEq> PartialEq for NativeMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

/// F136: a map of closures — a handler table, `HashMap<str, |i32| i32>` —
/// compares as std's `HashMap` equality does (I9: the same keys, ORDER-
/// INSENSITIVE), each value by reference; keys meet by their canonical hash.
impl<K, V: ReferenceEq> ReferenceEq for NativeMap<K, V> {
    fn reference_eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self.iter().all(|(hash, _, value)| {
                other
                    .get(hash)
                    .is_some_and(|theirs| value.reference_eq(theirs))
            })
    }
}

/// Node prints the JS layout — a `Map` from each hash to its `[ key, slot ]`
/// entry, the slot an `Option` array: `Map(1) { 'a' => [ 'a', [ 0, 1 ] ] }`.
/// The pending slot prints as it stands (a JS `Map` holds it until it is
/// settled), so this walks every indexed entry, not [`NativeMap::iter`].
impl<K: Js, V: Js> Js for NativeMap<K, V> {
    fn js(&self) -> String {
        let indexed: Vec<&(Hash, K, Option<V>)> = self
            .entries
            .iter()
            .filter(|(hash, _, _)| self.index.contains_key(hash))
            .collect();
        let rendered: Vec<NativeMapEntry<'_, K, V>> = indexed
            .iter()
            .map(|(_, key, slot)| NativeMapEntry { key, slot })
            .collect();
        inspect::map(
            indexed
                .iter()
                .zip(rendered.iter())
                .map(|((hash, _, _), entry)| (hash as &dyn Js, entry as &dyn Js))
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }
}

/// One `[ key, slot ]` entry as node prints it inside a `Map`.
struct NativeMapEntry<'a, K, V> {
    key: &'a K,
    slot: &'a Option<V>,
}

impl<K: Js, V: Js> Js for NativeMapEntry<'_, K, V> {
    fn js(&self) -> String {
        js_items(&[self.key as &dyn Js, self.slot as &dyn Js])
    }
}

/// `JSON.stringify` of a JS `Map` is `"{}"`, whatever it holds.
impl<K, V> Json for NativeMap<K, V> {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

/// Entry-wise, in insertion order.
///
/// **This is not reachable from a vilan program**, and it is here because the
/// emitter derives `PartialEq` for every aggregate it writes. A vilan `==` on
/// two `HashMap`s/`HashSet`s — and a derived `PartialEq` over a struct holding
/// one — goes through std's own `impl .. with PartialEq` (tracker I9, the Q8
/// ruling), which is ORDER-INSENSITIVE: the same keys with equal values. This
/// impl is order-SENSITIVE and would disagree with it, so it must stay
/// unreachable; `native_differential`'s
/// `i9_hash_collection_equality_is_order_insensitive_on_both_backends` holds
/// the two backends to the std answer.
impl<K: std::hash::Hash + Eq + Clone, V: PartialEq> PartialEq for Map<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.live == other.live && self.iter().eq(other.iter())
    }
}

impl<T: std::hash::Hash + Eq + Clone> PartialEq for Set<T> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

/// Node prints a `Map` as `Map(2) { 'a' => 1, 'b' => 2 }` and an empty one as
/// `Map(0) {}` — NOT as an array, so this cannot go through [`js_items`]. The
/// emitter reaches it through the `Map`/`Set` wrapper structs std writes, whose
/// single field is the raw JS map (`NativeMap`), so a program that prints a
/// `Map` prints this inside `[ .. ]`.
impl<K: Js + std::hash::Hash + Eq + Clone, V: Js> Js for Map<K, V> {
    fn js(&self) -> String {
        inspect::map(
            self.iter()
                .map(|(key, value)| (key as &dyn Js, value as &dyn Js))
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }
}

/// `Set(2) { 1, 2 }`, `Set(0) {}` — node's own rendering, [`Js for Map`]'s
/// sibling.
impl<T: Js + std::hash::Hash + Eq + Clone> Js for Set<T> {
    fn js(&self) -> String {
        let values = self.values();
        inspect::set(values.iter().map(|value| value as &dyn Js))
    }
}

// --------------------------------------------------------- canonical keys ---

// ------------------------------------------------------------------- any ---

/// `any` — a value whose vilan type is open at the position it fills.
///
/// It exists for ONE shape today and the scope is deliberate: `std::db`'s
/// bind list, where a query's parameters are heterogeneous by nature
/// (`["ada", 1.5]`) and the schema, not the type system, says what each slot
/// means. Since M175 the public list is a `List<dyn SqlValue>`, and each
/// element's `sql_value()` answers one of these for the host binder. On the JS
/// backend such a value is just a JS value; natively it needs a value type,
/// and this is the smallest one that covers what SQLite stores: its five
/// storage classes (NULL, INTEGER, REAL, TEXT, BLOB), plus `bool`, which the
/// binder writes as 0 or 1.
///
/// Not a dynamic type system. There is no downcast, no reflection and no
/// `is`-test over it — a program reads an `any` back through the accessor of
/// the surface that took it (`Row::text`, `Row::integer`), exactly as it does
/// on the other backend.
#[derive(Clone, Debug, PartialEq)]
pub enum Any {
    Null,
    Bool(bool),
    /// An exact integer. Kept apart from [`Any::Float`] because SQLite's
    /// INTEGER and REAL are different column types and a parameter's Rust type
    /// is what decides which one a bind writes.
    Integer(i64),
    Float(f64),
    Text(Str),
    /// A BLOB: a `Bytes` bound or read back (M195). The buffer is SHARED, as
    /// every `Bytes` is — it is the same `Uint8Array` on the other backend.
    Blob(bytes::Bytes),
}

macro_rules! any_from_integer {
    ($($type:ty),*) => {
        $(impl From<$type> for Any {
            fn from(value: $type) -> Any {
                Any::Integer(value as i64)
            }
        })*
    };
}

any_from_integer!(i8, u8, i16, u16, i32, u32, i64, u64, usize, isize);

impl From<f64> for Any {
    fn from(value: f64) -> Any {
        Any::Float(value)
    }
}

impl From<f32> for Any {
    fn from(value: f32) -> Any {
        Any::Float(value as f64)
    }
}

impl From<bool> for Any {
    fn from(value: bool) -> Any {
        Any::Bool(value)
    }
}

impl From<Str> for Any {
    fn from(value: Str) -> Any {
        Any::Text(value)
    }
}

impl From<&str> for Any {
    fn from(value: &str) -> Any {
        Any::Text(str_new(value))
    }
}

impl From<bytes::Bytes> for Any {
    fn from(value: bytes::Bytes) -> Any {
        Any::Blob(value)
    }
}

impl<T: Into<Any>> From<Option<T>> for Any {
    fn from(value: Option<T>) -> Any {
        match value {
            Some(value) => value.into(),
            None => Any::Null,
        }
    }
}

impl Js for Any {
    fn js(&self) -> String {
        match self {
            Any::Null => "null".to_string(),
            Any::Bool(value) => value.js(),
            Any::Integer(value) => value.js(),
            Any::Float(value) => value.js(),
            Any::Text(value) => value.js(),
            Any::Blob(value) => value.js(),
        }
    }

    fn js_nested(&self) -> String {
        match self {
            Any::Text(value) => value.js_nested(),
            other => other.js(),
        }
    }

    fn js_is_number(&self) -> bool {
        matches!(self, Any::Integer(_) | Any::Float(_))
    }
}

impl Json for Any {
    fn json(&self) -> String {
        match self {
            Any::Null => "null".to_string(),
            Any::Bool(value) => value.json(),
            Any::Integer(value) => value.json(),
            Any::Float(value) => value.json(),
            Any::Text(value) => value.json(),
            Any::Blob(value) => value.json(),
        }
    }
}

// ---------------------------------------------------------------- bigint ---

/// `BigInt` — an **`i128`**, which is the native backend's documented LIMIT
/// (tracker F32, RULED (b) 2026-09-22).
///
/// JavaScript's `BigInt` is arbitrary precision and this runtime takes no
/// dependencies, so there is no bignum to lower one to. The ruling is a limit
/// rather than a lie: a literal past `i128` is refused at COMPILE time by name,
/// and an operation that leaves the range TRAPS here rather than wrapping. A
/// program inside the range behaves identically on both backends, including
/// its printing — node writes a `BigInt` with the `n` back on (`7n / 2n` is
/// `3n`, not `3`), which is why this is a newtype and not a bare `i128`.
///
/// `i128` covers ±1.7×10^38, which is every hash, id, fixed-point amount and
/// nanosecond timestamp a program reaches for a `BigInt` to hold. What it does
/// not cover is arbitrary-precision arithmetic as a SUBJECT — RSA, a big
/// factorial — and the ruling says so: a bignum lands when a real program asks
/// for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct BigInt(pub i128);

/// The one sentence every trapping arm below raises, so a reader meets the
/// rule and not an arithmetic accident.
fn bigint_overflow(operation: &str) -> ! {
    panic_with(&format!(
        "a `BigInt` {operation} left the native backend's range: `BigInt` is an `i128` \
         here (±1.7e38), which is F32's documented limit — the JS backend's is \
         arbitrary precision"
    ))
}

impl BigInt {
    /// `Number(big)` — `std::number`'s `BigInt::as_f64`, which is lossy past
    /// 2^53 exactly as JavaScript's is.
    pub fn to_f64(self) -> f64 {
        self.0 as f64
    }
}

/// F125: a `BigInt` as TEXT — an i-string hole, `"" + big`, and so std's
/// `Display` impl — is `String(big)` on the JS backend: the digits, without
/// the `n` node's `console.log` puts back (which [`Js`] writes).
pub fn bigint_text(value: &BigInt) -> Str {
    Rc::from(value.0.to_string().as_str())
}

impl Js for BigInt {
    /// node prints a `BigInt` with its suffix, at the top level and nested:
    /// `console.log(1n)` is `1n` and `console.log([1n])` is `[ 1n ]`.
    fn js(&self) -> String {
        format!("{}n", self.0)
    }
    fn js_is_number(&self) -> bool {
        true
    }
}

/// `JSON.stringify(1n)` throws a `TypeError` in JavaScript rather than writing
/// a number, so the twin throws too instead of inventing a rendering.
impl Json for BigInt {
    fn json(&self) -> String {
        panic_with("TypeError: Do not know how to serialize a BigInt")
    }
}

macro_rules! bigint_operator {
    ($($trait:ident, $method:ident, $checked:ident, $what:literal;)*) => {
        $(impl std::ops::$trait for BigInt {
            type Output = BigInt;
            fn $method(self, other: BigInt) -> BigInt {
                match self.0.$checked(other.0) {
                    Some(value) => BigInt(value),
                    None if other.0 == 0 && $what != "addition" && $what != "subtraction"
                        && $what != "multiplication" =>
                    {
                        // JavaScript answers a `RangeError` for `1n / 0n`, which
                        // is a different failure from leaving the range.
                        panic_with("RangeError: Division by zero")
                    }
                    None => bigint_overflow($what),
                }
            }
        })*
    };
}

bigint_operator! {
    Add, add, checked_add, "addition";
    Sub, sub, checked_sub, "subtraction";
    Mul, mul, checked_mul, "multiplication";
    Div, div, checked_div, "division";
    Rem, rem, checked_rem, "remainder";
}

impl std::ops::Neg for BigInt {
    type Output = BigInt;
    fn neg(self) -> BigInt {
        match self.0.checked_neg() {
            Some(value) => BigInt(value),
            None => bigint_overflow("negation"),
        }
    }
}

/// `std::hash::Hash` — the opaque canonical key `Hashable` answers (I1,
/// `proposal/hashable-keys.md`), as the JS backend's `__hash` actually computes
/// it:
///
/// ```js
/// function __hash(value) {
///     return (typeof value === "object" && value !== null) ? JSON.stringify(value) : value;
/// }
/// ```
///
/// So a vilan `Hash` is always a JS PRIMITIVE — a number, a string, a boolean
/// or `null` — and an aggregate arrives here already flattened into the string
/// `JSON.stringify` made of it. That is why this enum has four arms and not one
/// per vilan type, and why collapsing an aggregate into [`Hash::Text`] is
/// FAITHFUL rather than lossy: on the JS backend a `List<i32>` key and the
/// string `"[1,2]"` really are the same key.
///
/// # The two equalities, which are not the same equality
///
/// `NativeMap` is a JS `Map`, whose key comparison is SameValueZero: `NaN`
/// matches `NaN` and `-0` matches `0`. `hashes_equal` — the body of `impl Hash
/// with PartialEq` — is `===`, under which `NaN` matches nothing. Both are
/// observable, so both are here: [`PartialEq`]/[`Eq`]/[`std::hash::Hash`] below
/// are SameValueZero, because that is what keys the map, and
/// [`Hash::strict_eq`] is `===`.
#[derive(Clone, Debug)]
pub enum Hash {
    Number(f64),
    Text(Str),
    Bool(bool),
    /// `__hash(null)`: `typeof null` is `"object"` but the `value !== null`
    /// guard fails, so the helper answers `null` itself.
    Null,
}

impl Hash {
    /// A JS `Map`'s SameValueZero bits for the number arm: `-0` and `0` are one
    /// key, and every `NaN` is one key.
    fn number_bits(value: f64) -> u64 {
        if value.is_nan() {
            return u64::MAX;
        }
        if value == 0.0 {
            return 0;
        }
        value.to_bits()
    }

    /// `===` on the two canonical keys — `hashes_equal`, the body of `impl Hash
    /// with PartialEq` (`hashable-keys.md` §3.2). Distinct from the map's own
    /// key equality at exactly one value: `NaN === NaN` is false.
    pub fn strict_eq(&self, other: &Hash) -> bool {
        match (self, other) {
            // Rust's `f64: PartialEq` IS JavaScript's `===` for numbers — `NaN`
            // equals nothing and `-0.0 == 0.0`.
            (Hash::Number(left), Hash::Number(right)) => left == right,
            (Hash::Text(left), Hash::Text(right)) => left == right,
            (Hash::Bool(left), Hash::Bool(right)) => left == right,
            (Hash::Null, Hash::Null) => true,
            _ => false,
        }
    }
}

impl PartialEq for Hash {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Hash::Number(left), Hash::Number(right)) => {
                Hash::number_bits(*left) == Hash::number_bits(*right)
            }
            (Hash::Text(left), Hash::Text(right)) => left == right,
            (Hash::Bool(left), Hash::Bool(right)) => left == right,
            (Hash::Null, Hash::Null) => true,
            _ => false,
        }
    }
}

impl Eq for Hash {}

impl std::hash::Hash for Hash {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // The discriminant is hashed first, so the number `1` and the string
        // `"1"` land in different buckets the way two different JS primitives
        // do.
        match self {
            Hash::Number(value) => {
                state.write_u8(0);
                Hash::number_bits(*value).hash(state);
            }
            Hash::Text(text) => {
                state.write_u8(1);
                text.hash(state);
            }
            Hash::Bool(value) => {
                state.write_u8(2);
                value.hash(state);
            }
            Hash::Null => state.write_u8(3),
        }
    }
}

/// A `Hash` IS a JS primitive, so printing one prints that primitive — a string
/// bare at the top level and quoted inside a container, like every other string.
impl Js for Hash {
    fn js(&self) -> String {
        match self {
            Hash::Number(value) => js_number(*value),
            Hash::Text(text) => text.js(),
            Hash::Bool(value) => value.to_string(),
            Hash::Null => "null".to_string(),
        }
    }
    fn js_nested(&self) -> String {
        match self {
            Hash::Text(text) => text.js_nested(),
            other => other.js(),
        }
    }
    fn js_is_number(&self) -> bool {
        matches!(self, Hash::Number(_))
    }
}

/// `JSON.stringify`, which is NOT [`Js`].
///
/// `Js` is `console.log`: node's inspector, with `[ a, b ]` spacing, bare
/// top-level strings and `Map(1) { .. }`. `JSON.stringify` is the wire form:
/// `[a,b]`, always-quoted strings with JSON escapes, `{}` for a `Map`, `null`
/// for `Infinity`. The canonical hash of an aggregate is its `JSON.stringify`
/// text, so the two renderings have to exist side by side.
///
/// [`Json::canonical_hash`] is `__hash` itself, and its DEFAULT body is the
/// object branch: an aggregate keys as the string `JSON.stringify` made of it.
/// Every primitive impl below overrides it to key as itself, which is the other
/// branch.
pub trait Json {
    fn json(&self) -> String;
    fn canonical_hash(&self) -> Hash {
        Hash::Text(str_new(&self.json()))
    }
}

macro_rules! json_for_integer {
    ($($type:ty),*) => {
        $(impl Json for $type {
            fn json(&self) -> String {
                self.to_string()
            }
            fn canonical_hash(&self) -> Hash {
                Hash::Number(*self as f64)
            }
        })*
    };
}

json_for_integer!(i8, u8, i16, u16, i32, u32, i64, u64, usize, isize);

/// `JSON.stringify(Infinity)` and `JSON.stringify(NaN)` are both `null` — the
/// one place the JSON rendering of a number is not [`js_number`]'s.
impl Json for f64 {
    fn json(&self) -> String {
        if self.is_nan() || self.is_infinite() {
            return "null".to_string();
        }
        js_number(*self)
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Number(*self)
    }
}

impl Json for f32 {
    fn json(&self) -> String {
        (*self as f64).json()
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Number(*self as f64)
    }
}

impl Json for bool {
    fn json(&self) -> String {
        self.to_string()
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Bool(*self)
    }
}

impl Json for Str {
    fn json(&self) -> String {
        json_string(self)
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Text(Rc::clone(self))
    }
}

impl Json for str {
    fn json(&self) -> String {
        json_string(self)
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Text(str_new(self))
    }
}

/// `JSON.stringify(undefined)` answers `undefined` rather than a string, which
/// no vilan program can observe: a `void` value is never a key and never a
/// field. `null` is the honest stand-in and it is what `JSON.stringify([void 0])`
/// writes for a void ELEMENT, which is the only place this arm is reachable.
impl Json for () {
    fn json(&self) -> String {
        "null".to_string()
    }
    fn canonical_hash(&self) -> Hash {
        Hash::Null
    }
}

impl<T: Json> Json for Vec<T> {
    fn json(&self) -> String {
        json_array(&self.iter().map(Json::json).collect::<Vec<String>>())
    }
}

impl<T: Json, const N: usize> Json for [T; N] {
    fn json(&self) -> String {
        json_array(&self.iter().map(Json::json).collect::<Vec<String>>())
    }
}

/// An `Option` is a vilan ENUM, whose JS value is `[index, ...data]` (the same
/// reason [`Js for Option`] prints `[ 0, 5 ]`) — so it is an OBJECT there and it
/// keys as the JSON text of that array, not as its payload.
impl<T: Json, const N: usize> Json for HeapArray<T, N> {
    fn json(&self) -> String {
        (*self.0).json()
    }
}

impl<T: Json> Json for Option<T> {
    fn json(&self) -> String {
        match self {
            Some(value) => json_array(&["0".to_string(), value.json()]),
            None => json_array(&["1".to_string()]),
        }
    }
}

impl<T: Json, E: Json> Json for Result<T, E> {
    fn json(&self) -> String {
        match self {
            Ok(value) => json_array(&["0".to_string(), value.json()]),
            Err(error) => json_array(&["1".to_string(), error.json()]),
        }
    }
}

impl<T: Json> Json for &T {
    fn json(&self) -> String {
        (*self).json()
    }
    fn canonical_hash(&self) -> Hash {
        (*self).canonical_hash()
    }
}

/// A `Hash` is already a canonical key, so hashing one is the identity — which
/// is what `impl Hash with Hashable` says in vilan. Its JSON text is the text of
/// the primitive it holds.
impl Json for Hash {
    fn json(&self) -> String {
        match self {
            Hash::Number(value) => value.json(),
            Hash::Text(text) => text.json(),
            Hash::Bool(value) => value.json(),
            Hash::Null => "null".to_string(),
        }
    }
    fn canonical_hash(&self) -> Hash {
        self.clone()
    }
}

/// `JSON.stringify(new Map([["a", 1]]))` is `"{}"` — a `Map` has no own
/// enumerable properties. So is a `Set`'s.
impl<K, V> Json for Map<K, V> {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

impl<T> Json for Set<T> {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

/// A `Shared` is the object the JS backend spells `{ v: value }` (see
/// [`Js for Shared`]), so that is its JSON too.
impl<T: Json> Json for Shared<T> {
    fn json(&self) -> String {
        format!("{{\"v\":{}}}", self.inner.value.borrow().json())
    }
}

/// `downgrade` is the identity on the JS backend, so a weak handle's JSON is
/// the cell's — and a dead one is `undefined`, which `JSON.stringify` writes as
/// `null` in every position a vilan program can put it.
impl<T: Json> Json for Weak<T> {
    fn json(&self) -> String {
        match self.upgrade() {
            Some(cell) => cell.json(),
            None => "null".to_string(),
        }
    }
}

/// The four host types the executor IS are opaque objects on the JS backend — a
/// `Task` is a `Promise` — and `JSON.stringify` of an object with no own
/// enumerable properties is `{}`. They exist as `Json` only so that a struct
/// holding one can still carry the `impl Json` the emitter writes beside every
/// `impl Js`.
impl<T> Json for executor::Task<T> {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

impl Json for executor::Nursery {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

impl Json for executor::CancelSignal {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

impl Json for executor::TimerHandle {
    fn json(&self) -> String {
        "{}".to_string()
    }
}

macro_rules! json_for_tuple {
    ($($name:ident),+) => {
        impl<$($name: Json),+> Json for ($($name,)+) {
            fn json(&self) -> String {
                #[allow(non_snake_case, reason = "the binders are the type parameters' own names")]
                let ($($name,)+) = self;
                json_array(&[$($name.json()),+])
            }
        }
    };
}

json_for_tuple!(A);
json_for_tuple!(A, B);
json_for_tuple!(A, B, C);
json_for_tuple!(A, B, C, D);
json_for_tuple!(A, B, C, D, E);
json_for_tuple!(A, B, C, D, E, F);

/// The JSON array an emitted aggregate's `impl Json` builds — `[a,b]`, with NO
/// spacing, which is where it differs from [`js_items`].
pub fn json_array(parts: &[String]) -> String {
    format!("[{}]", parts.join(","))
}

/// A JSON string literal, per ECMA-404: the two mandatory escapes, the five
/// short ones, and `\u00XX` for every other control character. `JSON.stringify`
/// leaves every other code point alone (a lone surrogate aside, which a vilan
/// `str` cannot hold).
pub fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            control if control < ' ' => {
                let _ = write!(out, "\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// `canonical_hash(value)` — the `CanonicalHash` intrinsic, as a free function
/// so the emitter can spell it without naming the trait.
pub fn canonical_hash<T: Json + ?Sized>(value: &T) -> Hash {
    value.canonical_hash()
}

/// `hashes_equal(a, b)` — the `HashEq` intrinsic. See [`Hash::strict_eq`].
pub fn hashes_equal(left: &Hash, right: &Hash) -> bool {
    left.strict_eq(right)
}

// ----------------------------------------------------------- list helpers ---

/// `List::get` — `__list_get`. Out of range is `None`, never a panic. The index
/// is a `usize` (I5), which is what a native `Vec` indexes by.
pub fn list_get<T: Clone>(list: &[T], index: usize) -> Option<T> {
    list.get(index).cloned()
}

/// `List::pop` — `__list_pop`.
pub fn list_pop<T>(list: &mut Vec<T>) -> Option<T> {
    list.pop()
}

/// `List::remove` — `remove(&mut self, index: usize): T`, so it answers the
/// ELEMENT, not an `Option`. An out-of-range index is a panic in `__at`'s
/// words, at the caller's vilan site (`[track_caller]`, debugging.md S0).
pub fn list_remove<T>(list: &mut Vec<T>, index: usize, location: Location) -> T {
    if index >= list.len() {
        out_of_bounds(list.len(), index, location);
    }
    list.remove(index)
}

/// `List::insert` — a past-the-end index appends, as the JS `splice` does.
/// `List::sort_by` — `__list_sort_by`, which is `list.slice().sort(compare)`: a
/// COPY, sorted, answered; the receiver is untouched (its vilan signature takes
/// `own self`).
///
/// The comparator answers an `Ordering`, which natively is its BACKING value —
/// `-1`, `0`, `1` — exactly as it is the number JS `sort` reads. Both sorts are
/// stable, so equal elements keep their order on both backends, which is what a
/// byte differential over a sorted list turns on.
pub fn list_sort_by<T: Clone>(list: &[T], compare: impl Fn(T, T) -> i32) -> Vec<T> {
    let mut sorted = list.to_vec();
    sorted.sort_by(|left, right| compare(left.clone(), right.clone()).cmp(&0));
    sorted
}

pub fn list_insert<T>(list: &mut Vec<T>, index: usize, value: T, location: Location) {
    // `__insert_at`'s rule: `index == len` appends, anything past it panics
    // in `__at`'s words (it used to clamp natively, answering a different
    // program than the JS build).
    if index > list.len() {
        out_of_bounds(list.len(), index, location);
    }
    list.insert(index, value);
}

/// `list[index]` — the checked subscript every index lowers to (debugging.md
/// S0): out of bounds panics in the JS helper's words, at the vilan site.
///
/// A METHOD rather than a free function taking `&mut list`, so the place
/// reaches it the way `list[index]` did: through auto-reborrow and auto-deref.
/// A `&mut Vec` parameter that is not itself `mut`, a `RefMut` out of a cell
/// and a fixed array all answer `list.vilan_at_mut(..)`, where
/// `at_mut(&mut list, ..)` would borrow the binding rather than its target.
pub trait Subscript<T> {
    fn vilan_at(&self, index: usize, location: Location) -> &T;
    fn vilan_at_mut(&mut self, index: usize, location: Location) -> &mut T;
}

impl<T> Subscript<T> for [T] {
    #[inline]
    fn vilan_at(&self, index: usize, location: Location) -> &T {
        match self.get(index) {
            Some(element) => element,
            None => out_of_bounds(self.len(), index, location),
        }
    }

    #[inline]
    fn vilan_at_mut(&mut self, index: usize, location: Location) -> &mut T {
        let length = self.len();
        match self.get_mut(index) {
            Some(element) => element,
            None => out_of_bounds(length, index, location),
        }
    }
}

#[cold]
fn out_of_bounds(length: usize, index: usize, location: Location) -> ! {
    panic_at(
        &format!("index out of bounds: the length is {length} but the index is {index}"),
        location,
    )
}

// ---------------------------------------------------------- str intrinsics --

pub fn str_len(text: &str) -> usize {
    // JavaScript's `.length` counts UTF-16 code units. `char::len_utf16`
    // answers exactly that per Unicode scalar value — 1 within the BMP, 2 for
    // a character JS stores as a surrogate pair — so this agrees with `.length`
    // for any valid string, not only ASCII or the BMP; `non-bmp-string-length.vl`
    // pins a surrogate-pair character identical on both backends (N106). The
    // one string JS can hold that this cannot is one with an UNPAIRED
    // surrogate: Rust's `char` (and so `str`) admits no such code point, and
    // no vilan source can spell one either, so it is not a program either
    // backend need answer for.
    text.chars().map(char::len_utf16).sum()
}

pub fn str_trim(text: &str) -> Str {
    Rc::from(text.trim())
}

pub fn str_to_lowercase(text: &str) -> Str {
    Rc::from(text.to_lowercase().as_str())
}

pub fn str_to_uppercase(text: &str) -> Str {
    Rc::from(text.to_uppercase().as_str())
}

pub fn str_contains(text: &str, needle: &str) -> bool {
    text.contains(needle)
}

pub fn str_starts_with(text: &str, prefix: &str) -> bool {
    text.starts_with(prefix)
}

pub fn str_ends_with(text: &str, suffix: &str) -> bool {
    text.ends_with(suffix)
}

pub fn str_replace(text: &str, from: &str, to: &str) -> Str {
    Rc::from(text.replace(from, to).as_str())
}

pub fn str_repeat(text: &str, times: usize) -> Str {
    Rc::from(text.repeat(times).as_str())
}

pub fn str_split(text: &str, separator: &str) -> Vec<Str> {
    if separator.is_empty() {
        return text
            .chars()
            .map(|c| Rc::from(c.to_string().as_str()))
            .collect();
    }
    text.split(separator).map(Rc::from).collect()
}

/// `str::substring` — the checked slice, by UTF-16 code unit, as the JS
/// backend's `__substring` is: `0 <= start <= end <= len()` or a panic with the
/// same sentence, never a clamp or a swap.
///
/// B695 (strings.md, "A cut inside a surrogate pair"): a bound that falls
/// between the two UTF-16 halves of one character moves back to that
/// character's start — the half is not a `char`, so it cannot be answered here,
/// and the JS backend floors the same way. `s.substring(0, k) +
/// s.substring(k, s.len())` is `s` at every `k`.
pub fn str_substring(text: &str, start: usize, end: usize) -> Str {
    let length = str_len(text);
    if !(start <= end && end <= length) {
        panic_with(&format!(
            "substring out of range: the length is {length} but the range is {start}..{end} — substring requires 0 <= start <= end <= len and never clamps or swaps; to drop a known affix use strip_prefix/strip_suffix, and for the rest of the string pass s.len() as the end"
        ));
    }
    Rc::from(&text[code_point_floor(text, start)..code_point_floor(text, end)])
}

/// The byte offset of the character that UTF-16 position `unit` falls in (its
/// start, when `unit` is between a pair's halves), or the text's end.
fn code_point_floor(text: &str, unit: usize) -> usize {
    let mut units = 0;
    for (offset, character) in text.char_indices() {
        let width = character.len_utf16();
        if unit < units + width {
            return offset;
        }
        units += width;
    }
    text.len()
}

/// `Math.round` — JavaScript's, which rounds a half UP (toward `+∞`) where
/// Rust's `f64::round` rounds a half AWAY FROM ZERO.
///
/// `Math.round(-2.5)` is `-2` and `(-2.5f64).round()` is `-3`. The differential
/// compares bytes, so the divergence is a wrong answer and not a nuance; this
/// is the one arm of the `Math` family that cannot be a method call.
pub fn js_math_round(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `Math.sign` — `-1`, `0` or `1`, with `NaN` and both zeros passed THROUGH.
///
/// `f64::signum` answers `1.0` for `+0.0` and `-1.0` for `-0.0`, which is a
/// different function: JavaScript's `Math.sign(0)` is `0`.
pub fn js_math_sign(value: f64) -> f64 {
    if value.is_nan() || value == 0.0 {
        return value;
    }
    value.signum()
}

/// `str::code_at` — JavaScript's `charCodeAt`, which indexes UTF-16 CODE
/// UNITS, not characters and not bytes.
///
/// [`str_len`] counts the same units, so the two agree about what "within
/// `len()`" means, which is the contract `string.vl` states at the binding.
/// Out of range is `NaN` in JavaScript, which is not a `u32`; the binding is
/// declared `u32` and the vilan side documents the index as the caller's
/// contract, so `0` is the answer here — the one value a hash or a parser
/// treats as "nothing", and the same thing `NaN | 0` gives on the other side
/// wherever the result is used arithmetically.
pub fn str_code_at(text: &str, index: usize) -> u32 {
    let mut remaining = index;
    for character in text.chars() {
        let width = character.len_utf16();
        if remaining < width {
            let mut units = [0u16; 2];
            let encoded = character.encode_utf16(&mut units);
            return encoded[remaining] as u32;
        }
        remaining -= width;
    }
    0
}

/// `indexOf` — the UTF-16 code-unit position of the FIRST occurrence of
/// `needle`, or `-1` (F156). `std::string`'s `index_of` promises the unit
/// `substring` and `len` count, so the byte offset Rust's `find` answers is
/// converted: the units of every character before it. An empty needle is at
/// `0`, as it is in JavaScript. A match can only start on a character
/// boundary in a valid string (no vilan string holds a lone surrogate — see
/// [`str_len`]), so the conversion is exact.
pub fn str_index_of(text: &str, needle: &str) -> i64 {
    match text.find(needle) {
        Some(offset) => str_len(&text[..offset]) as i64,
        None => -1,
    }
}

/// `lastIndexOf` — [`str_index_of`] from the other end. An empty needle is at
/// the text's length, where JavaScript puts it (`rfind("")` is the byte
/// length, which converts to exactly that).
pub fn str_last_index_of(text: &str, needle: &str) -> i64 {
    match text.rfind(needle) {
        Some(offset) => str_len(&text[..offset]) as i64,
        None => -1,
    }
}

pub fn parse_i32(text: &str) -> Option<i32> {
    text.trim().parse::<i32>().ok()
}

pub fn parse_f64(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok()
}

#[cfg(test)]
mod tests {

    /// E345: a `Location` in a struct field renders as the JS backend's
    /// `JSON.stringify` writes its text — a quoted, escaped string — and keys
    /// as that text, as a `str` does.
    #[test]
    fn a_location_renders_and_keys_as_its_text() {
        let site = Location("src/main.vl:3:7");
        assert_eq!(site.json(), "\"src/main.vl:3:7\"");
        assert_eq!(Location("a\"b").json(), "\"a\\\"b\"");
        assert_eq!(site.canonical_hash(), "src/main.vl:3:7".canonical_hash());
        // A tracker's `Option<Location>`: the enum's array form, as for a `str`.
        assert_eq!(Some(site).json(), "[0,\"src/main.vl:3:7\"]");
    }

    /// F136: a map of closures compares as std's `HashMap` does — the same
    /// keys, in ANY order — each value by reference; a key compares by value.
    #[test]
    fn a_map_of_closures_compares_its_values_by_reference_in_any_order() {
        let double: Rc<dyn Fn(i32) -> i32> = Rc::new(|x| x * 2);
        let square: Rc<dyn Fn(i32) -> i32> = Rc::new(|x| x * x);
        let other_double: Rc<dyn Fn(i32) -> i32> = Rc::new(|x| x * 2);
        let mut first: Map<i32, Rc<dyn Fn(i32) -> i32>> = Map::new();
        first.insert(1, double.clone());
        first.insert(2, square.clone());
        let mut reordered: Map<i32, Rc<dyn Fn(i32) -> i32>> = Map::new();
        reordered.insert(2, square.clone());
        reordered.insert(1, double.clone());
        assert!(first.reference_eq(&reordered));
        let mut swapped = Map::new();
        swapped.insert(1, other_double);
        swapped.insert(2, square.clone());
        assert!(
            !first.reference_eq(&swapped),
            "an equal-looking closure is another closure"
        );
        let mut shorter = Map::new();
        shorter.insert(1, double.clone());
        assert!(!first.reference_eq(&shorter));
        let entry = (str_new("double"), double.clone());
        assert!(entry.reference_eq(&(str_new("double"), double.clone())));
        assert!(!entry.reference_eq(&(str_new("twice"), double)));
    }

    /// F39: a read of a cell under a live `&mut` of it dies with the
    /// runtime's sentence (and, through `panic_with`, a `String` payload
    /// `guarded` can hand back), not with Rust's `BorrowError`.
    #[test]
    fn a_reentrant_read_of_a_cell_names_itself() {
        let cell = Shared::new(vec![1]);
        let alias = cell.clone();
        let _write = cell.borrow_mut();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| alias.get()));
        let payload = caught.expect_err("a reentrant read must not answer");
        assert_eq!(
            payload.downcast_ref::<String>().map(String::as_str),
            Some(REENTRANT_READ)
        );
    }
    use super::*;

    #[test]
    fn math_round_and_math_sign_are_javascripts_and_not_rusts() {
        // Rust's `round` would answer -3 and -2 here.
        assert_eq!(js_math_round(-2.5), -2.0);
        assert_eq!(js_math_round(-1.5), -1.0);
        assert_eq!(js_math_round(2.5), 3.0);
        assert_eq!(js_math_round(2.4), 2.0);
        assert!(js_math_round(f64::NAN).is_nan());
        // Rust's `signum` would answer 1 and -1 for the two zeros.
        assert_eq!(js_math_sign(0.0), 0.0);
        assert_eq!(js_math_sign(-0.0), -0.0);
        assert_eq!(js_math_sign(-3.0), -1.0);
        assert_eq!(js_math_sign(3.0), 1.0);
        assert!(js_math_sign(f64::NAN).is_nan());
    }

    #[test]
    fn code_at_indexes_utf16_code_units_the_way_char_code_at_does() {
        assert_eq!(str_code_at("abc", 0), 97);
        assert_eq!(str_code_at("abc", 2), 99);
        // A code point outside the BMP is TWO units, and both are readable —
        // which is also why `str_len` counts units rather than characters.
        assert_eq!(str_len("\u{1f600}"), 2);
        assert_eq!(str_code_at("\u{1f600}", 0), 0xd83d);
        assert_eq!(str_code_at("\u{1f600}", 1), 0xde00);
        assert_eq!(str_code_at("abc", 3), 0, "past the end");
    }

    /// M91: a map that churned keeps no more slots than twice what it holds,
    /// so a walk is bounded by its live entries — and it walks them in
    /// INSERTION order through every compaction, a re-inserted key at the end
    /// (a JS `Map`'s order, which `native_differential` holds the program-level
    /// walk to).
    #[test]
    fn a_churned_map_compacts_and_keeps_insertion_order() {
        let mut map: Map<i32, i32> = Map::new();
        map.insert(-1, -1);
        for key in 0..200_000 {
            map.insert(key, key * 2);
            map.remove(&key);
            assert!(
                map.entries.len() <= 2 * map.len() + 1,
                "{} slots for {} live entries after removing {key}",
                map.entries.len(),
                map.len()
            );
        }
        assert_eq!(map.len(), 1);
        assert!(
            map.entries.capacity() <= 16,
            "the churned storage is released"
        );
        for key in 0..10 {
            map.insert(key, key);
        }
        for key in [3, 0, 7, 8, 1] {
            map.remove(&key);
        }
        map.insert(3, 33);
        map.insert(9, 99);
        let walked: Vec<(i32, i32)> = map.iter().map(|(key, value)| (*key, *value)).collect();
        assert_eq!(
            walked,
            vec![(-1, -1), (2, 2), (4, 4), (5, 5), (6, 6), (9, 99), (3, 33)]
        );
        for (key, value) in &walked {
            assert_eq!(map.get(key), Some(value), "the index follows each move");
        }
        let mut set: Set<i32> = Set::new();
        for value in 0..1_000 {
            set.insert(value);
        }
        for value in 0..999 {
            set.remove(&value);
        }
        assert_eq!(set.values(), vec![999]);
        assert!(set.entries.entries.len() <= 3);
    }

    fn h(key: i32) -> Hash {
        canonical_hash(&key)
    }

    /// M191: `lend` reads the stored `Option<V>` IN PLACE — the very slot,
    /// not a copy — and `&None` for an absent key, calling its reader once.
    #[test]
    fn lend_reads_the_stored_slot_in_place_and_none_when_absent() {
        let mut map: NativeMap<i32, Vec<i32>> = NativeMap::new();
        map.insert(h(1), 1, vec![1, 2, 3]);
        let stored = map.get(&h(1)).map(|list| list.as_ptr());
        let lent = map.lend(&h(1), |slot| slot.as_ref().map(|list| list.as_ptr()));
        assert_eq!(lent, stored, "the reader sees the stored list itself");
        let mut calls = 0;
        let absent = map.lend(&h(2), |slot| {
            calls += 1;
            slot.is_none()
        });
        assert!(absent);
        assert_eq!(calls, 1);
        map.remove(&h(1));
        assert!(
            map.lend(&h(1), |slot| slot.is_none()),
            "a removed key reads None"
        );
    }

    /// M191 (hash-map-lend.md §10): `slot` — a write lands in place and a
    /// present key keeps its position; a slot left `None` is a tombstone that
    /// `len`, `contains_key`, `get` and every walk skip at once, and the next
    /// write deletes its key; a slot under an absent key goes LAST; a `None`
    /// left under an absent key inserts nothing.
    #[test]
    fn slot_writes_in_place_and_a_none_is_a_tombstone_until_the_next_write() {
        let mut map: NativeMap<i32, Vec<i32>> = NativeMap::new();
        map.insert(h(1), 1, vec![10]);
        map.insert(h(2), 2, vec![20]);
        map.insert(h(3), 3, vec![30]);
        if let Some(list) = map.slot(h(1), 1) {
            list.push(11);
        }
        assert_eq!(map.keys(), vec![1, 2, 3], "a present key keeps its place");
        assert_eq!(map.get(&h(1)), Some(&vec![10, 11]));
        assert_eq!(map.len(), 3);

        *map.slot(h(2), 2) = None;
        assert_eq!(map.len(), 2, "the tombstone is not counted");
        assert!(!map.contains_key(&h(2)));
        assert_eq!(map.get(&h(2)), None);
        assert_eq!(map.keys(), vec![1, 3]);
        assert_eq!(map.values(), vec![vec![10, 11], vec![30]]);
        assert_eq!(map.hashes(), vec![h(1), h(3)]);

        let fresh = map.slot(h(4), 4);
        assert!(fresh.is_none(), "an absent key lends None");
        *fresh = Some(vec![40]);
        *map.slot(h(2), 2) = Some(vec![22]);
        assert_eq!(map.keys(), vec![1, 3, 4, 2], "new and re-made keys go last");
        assert_eq!(map.len(), 4);

        let _ = map.slot(h(9), 9);
        assert!(
            !map.contains_key(&h(9)),
            "a None under an absent key is no insert"
        );
        assert_eq!(map.len(), 4);
        map.insert(h(5), 5, vec![50]);
        assert_eq!(map.keys(), vec![1, 3, 4, 2, 5], "settled: 9 is gone");

        *map.slot(h(3), 3) = Some(vec![33]);
        assert_eq!(
            map.entries(),
            vec![
                (1, vec![10, 11]),
                (3, vec![33]),
                (4, vec![40]),
                (2, vec![22]),
                (5, vec![50]),
            ],
            "a replaced value keeps its key's place"
        );

        // Emptied and refilled through one view: the key never left.
        let held = map.slot(h(1), 1);
        let taken = held.take();
        *held = taken;
        map.insert(h(6), 6, vec![60]);
        assert_eq!(map.keys(), vec![1, 3, 4, 2, 5, 6]);

        // Emptied, then written again by `insert`: removed, so it goes last.
        let _ = map.slot(h(1), 1).take();
        assert_eq!(map.len(), 5);
        map.insert(h(1), 1, vec![100]);
        assert_eq!(map.keys(), vec![3, 4, 2, 5, 6, 1]);
        assert_eq!(map.len(), 6);
    }

    /// The tombstone on the value: removals through `remove` AND through a
    /// slot left `None` count against `live` and trip M91's compaction alike,
    /// the walk keeps insertion order through it, and the index follows.
    #[test]
    fn removals_through_a_slot_compact_like_remove_and_keep_the_order() {
        let mut map: NativeMap<i32, i32> = NativeMap::new();
        for key in 0..10 {
            map.insert(h(key), key, key);
        }
        for key in [0, 2, 4] {
            map.remove(&h(key));
        }
        for key in [6, 8] {
            *map.slot(h(key), key) = None;
        }
        map.remove(&h(99));
        assert_eq!(map.len(), 5);
        assert_eq!(map.live, 5);
        assert!(
            map.entries.len() <= 2 * map.len(),
            "{} slots for {} live after five removals: compacted",
            map.entries.len(),
            map.len()
        );
        assert_eq!(map.keys(), vec![1, 3, 5, 7, 9]);
        for key in [1, 3, 5, 7, 9] {
            assert_eq!(map.lend(&h(key), |slot| *slot), Some(key), "index follows");
        }
        let copy = {
            *map.slot(h(1), 1) = None;
            map.clone()
        };
        assert_eq!(copy.len(), 4, "a copy carries the pending tombstone");
        map.insert(h(1), 1, 100);
        assert_eq!(
            map.keys(),
            vec![3, 5, 7, 9, 1],
            "a key removed and re-made goes last"
        );
        let mut churned: NativeMap<i32, i32> = NativeMap::new();
        for key in 0..100_000 {
            *churned.slot(h(key), key) = Some(key);
            *churned.slot(h(key), key) = None;
            assert!(
                churned.entries.len() <= 2 * churned.len() + 2,
                "{} slots for {} live after emptying {key}",
                churned.entries.len(),
                churned.len()
            );
        }
        assert!(churned.is_empty());
    }

    /// Node's rendering of the JS layout: each hash to its `[ key, slot ]`.
    #[test]
    fn a_native_map_prints_its_js_layout() {
        let mut map: NativeMap<Str, i32> = NativeMap::new();
        assert_eq!(map.js(), "Map(0) {}");
        map.insert(canonical_hash(&str_new("a")), str_new("a"), 1);
        assert_eq!(map.js(), "Map(1) { 'a' => [ 'a', [ 0, 1 ] ] }");
    }

    #[test]
    fn numbers_print_the_way_javascript_prints_them() {
        assert_eq!(js_number(2.0), "2");
        assert_eq!(js_number(1.5), "1.5");
        assert_eq!(js_number(-0.0), "0");
        assert_eq!(js_number(f64::INFINITY), "Infinity");
        assert_eq!(js_number(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(js_number(f64::NAN), "NaN");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1e-7), "1e-7");
    }

    #[test]
    fn a_list_prints_with_the_inner_spaces_node_writes() {
        assert_eq!(Vec::<i32>::new().js(), "[]");
        assert_eq!(vec![1, 2, 3].js(), "[ 1, 2, 3 ]");
    }

    #[test]
    fn a_string_is_bare_at_the_top_and_quoted_inside_a_list() {
        let text: Str = str_new("hi");
        assert_eq!(text.js(), "hi");
        assert_eq!(vec![text].js(), "[ 'hi' ]");
    }

    #[test]
    fn a_map_keeps_insertion_order_and_a_reinsert_keeps_its_slot() {
        let mut map: Map<i32, i32> = Map::new();
        map.insert(2, 20);
        map.insert(1, 10);
        map.insert(2, 22);
        assert_eq!(map.keys(), vec![2, 1]);
        assert_eq!(map.values(), vec![22, 10]);
        map.remove(&2);
        assert_eq!(map.keys(), vec![1]);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn guarded_catches_a_panic_and_hands_back_its_message() {
        let caught = guarded(|| panic_with("boom"));
        assert_eq!(
            caught.err().map(|m| m.to_string()),
            Some("boom".to_string())
        );
        assert!(guarded(|| {}).is_ok());
    }

    #[test]
    fn with_finally_runs_after_a_panic_too() {
        let ran = Rc::new(RefCell::new(false));
        let flag = Rc::clone(&ran);
        let caught =
            guarded(move || with_finally(|| panic_with("boom"), || *flag.borrow_mut() = true));
        assert!(caught.is_err());
        assert!(*ran.borrow());
    }

    /// F156: `indexOf`/`lastIndexOf` count UTF-16 code units, as node does —
    /// a two-byte `é` is one unit, an emoji two — and answer `-1` for absence,
    /// `0` and the length for an empty needle.
    #[test]
    fn index_of_counts_utf16_units_the_way_index_of_does() {
        let text = "héllo wörld 😀 wörld";
        assert_eq!(str_index_of(text, "wörld"), 6);
        assert_eq!(str_last_index_of(text, "wörld"), 15);
        assert_eq!(str_index_of(text, "😀"), 12);
        assert_eq!(str_index_of(text, "zz"), -1);
        assert_eq!(str_last_index_of(text, "zz"), -1);
        assert_eq!(str_index_of(text, ""), 0);
        assert_eq!(str_last_index_of(text, ""), 20);
        assert_eq!(str_last_index_of("abc", "c"), 2);
        assert_eq!(str_index_of("", ""), 0);
        assert_eq!(str_last_index_of("", "a"), -1);
    }

    #[test]
    fn substring_indexes_utf16_units_and_floors_inside_a_pair() {
        assert_eq!(str_substring("abcdef", 1, 3).to_string(), "bc");
        // B695: units, not characters — the emoji is two of them.
        assert_eq!(str_substring("a\u{1f600}b", 3, 4).to_string(), "b");
        assert_eq!(str_substring("a\u{1f600}b", 1, 3).to_string(), "\u{1f600}");
        // A bound between the halves moves back to the pair's start.
        assert_eq!(str_substring("\u{1f600}", 0, 1).to_string(), "");
        assert_eq!(str_substring("\u{1f600}", 1, 2).to_string(), "\u{1f600}");
        assert_eq!(str_substring("a\u{1f600}b", 2, 4).to_string(), "\u{1f600}b");
        for cut in 0..=4 {
            let joined = format!(
                "{}{}",
                str_substring("a\u{1f600}b", 0, cut),
                str_substring("a\u{1f600}b", cut, 4)
            );
            assert_eq!(joined, "a\u{1f600}b", "recombined at {cut}");
        }
    }

    #[test]
    fn substring_refuses_a_range_past_the_length_or_inverted() {
        for (start, end) in [(3, 1), (0, 99)] {
            let refused = std::panic::catch_unwind(|| str_substring("abc", start, end));
            let message = refused
                .expect_err("refused")
                .downcast::<String>()
                .expect("a message");
            assert!(
                message.starts_with("substring out of range: the length is 3"),
                "{message}"
            );
        }
    }

    // -- F20: the canonical key --

    /// `__hash`'s two branches: a primitive keys as ITSELF, an aggregate as the
    /// string `JSON.stringify` made of it.
    #[test]
    fn a_primitive_keys_as_itself_and_an_aggregate_as_its_json() {
        assert_eq!(canonical_hash(&7i32), Hash::Number(7.0));
        assert_eq!(canonical_hash(&1.5f64), Hash::Number(1.5));
        assert_eq!(canonical_hash(&true), Hash::Bool(true));
        assert_eq!(canonical_hash(&str_new("a")), Hash::Text(str_new("a")));
        assert_eq!(canonical_hash(&vec![1i32, 2]), Hash::Text(str_new("[1,2]")));
        // The collapse JavaScript itself performs: a list key and the string of
        // its JSON really are one key there, so they are one key here.
        assert_eq!(
            canonical_hash(&vec![1i32, 2]),
            canonical_hash(&str_new("[1,2]"))
        );
    }

    /// The number `1` and the string `"1"` are two different JS primitives, so
    /// they are two different keys — the case a canonicalise-everything-to-text
    /// representation would silently merge.
    #[test]
    fn a_number_key_and_a_string_key_that_render_alike_stay_distinct() {
        assert_ne!(canonical_hash(&1i32), canonical_hash(&str_new("1")));
        let mut map: Map<Hash, i32> = Map::new();
        map.insert(canonical_hash(&1i32), 10);
        map.insert(canonical_hash(&str_new("1")), 20);
        assert_eq!(map.len(), 2);
    }

    /// The two equalities, which differ at exactly one value. A JS `Map` keys by
    /// SameValueZero (`NaN` matches `NaN`, `-0` matches `0`); `hashes_equal` is
    /// `===`, under which `NaN` matches nothing.
    #[test]
    fn the_maps_key_equality_and_strict_equality_part_company_at_nan() {
        let nan = canonical_hash(&f64::NAN);
        assert_eq!(nan, canonical_hash(&f64::NAN), "SameValueZero keys NaN");
        assert!(
            !hashes_equal(&nan, &canonical_hash(&f64::NAN)),
            "`===` does not"
        );
        let mut map: Map<Hash, i32> = Map::new();
        map.insert(nan, 1);
        map.insert(canonical_hash(&f64::NAN), 2);
        assert_eq!(map.len(), 1, "one NaN key, as a JS `Map` has");

        assert_eq!(canonical_hash(&0.0f64), canonical_hash(&-0.0f64));
        assert!(hashes_equal(
            &canonical_hash(&0.0f64),
            &canonical_hash(&-0.0f64)
        ));
    }

    /// `JSON.stringify` is not `console.log`: no spacing, always-quoted strings,
    /// `null` for a non-finite number, `{}` for a `Map`.
    #[test]
    fn json_is_not_the_console_log_rendering() {
        assert_eq!(vec![str_new("a"), str_new("b")].json(), "[\"a\",\"b\"]");
        assert_eq!(vec![str_new("a"), str_new("b")].js(), "[ 'a', 'b' ]");
        assert_eq!(f64::INFINITY.json(), "null");
        assert_eq!(f64::INFINITY.js(), "Infinity");
        assert_eq!(f64::NAN.json(), "null");
        let map: Map<Hash, i32> = Map::new();
        assert_eq!(map.json(), "{}");
        // An `Option` is a vilan ENUM, so its JS value is `[index, ...data]`.
        assert_eq!(Some(5i32).json(), "[0,5]");
        assert_eq!(None::<i32>.json(), "[1]");
        assert_eq!(str_new("q\"\n\t\u{1}").json(), "\"q\\\"\\n\\t\\u0001\"");
    }

    /// Node's own `Map` / `Set` rendering, which is not an array's.
    #[test]
    fn a_map_and_a_set_print_the_way_node_prints_them() {
        let mut map: Map<Hash, i32> = Map::new();
        assert_eq!(map.js(), "Map(0) {}");
        map.insert(canonical_hash(&str_new("a")), 1);
        map.insert(canonical_hash(&str_new("b")), 2);
        assert_eq!(map.js(), "Map(2) { 'a' => 1, 'b' => 2 }");
        let mut set: Set<i32> = Set::new();
        assert_eq!(set.js(), "Set(0) {}");
        set.insert(1);
        set.insert(2);
        assert_eq!(set.js(), "Set(2) { 1, 2 }");
    }

    /// `Shared::write()` used as a PLACE reaches the cell, where a read copies
    /// out of it. The two were one call on the JS backend (`cell.v`), which is
    /// how the place form came to be emitted as a write of `()`.
    #[test]
    fn a_shared_write_place_reaches_the_cell_where_a_read_copies() {
        let cell: Shared<Vec<i32>> = Shared::new(Vec::new());
        cell.get().push(1);
        assert_eq!(cell.get().len(), 0, "a read is a copy");
        cell.borrow_mut().push(1);
        assert_eq!(cell.get().len(), 1, "the place is the cell");
    }
}
