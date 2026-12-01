//! Struct keys, stage S5 (B711, `proposal/struct-keys.md` §3.8): a struct's
//! fields as a typed FAMILY. `Key::fields<S>()` answers the tuple of `S`'s
//! keys in declaration order, `(Key<S, F1>, .., Key<S, Fn>)`, each element the
//! key literal `S.f` itself; generic code walks a family it is handed through
//! a mapped tuple of keys, `fields: (U in T: Key<S, U>)`, with the pack's
//! element bound as the per-field bound. Nothing is declared for it: the
//! compiler answers the call. On the JS backend; the native twin is
//! `native_differential`'s `b711_s5_*` program.
//!
//! One subject module of the `inference` test binary; the harness it is
//! written against lives in `support.rs`.

use crate::support::*;

const PRELUDE: &str = r#"
import std::compare::PartialEq;
import std::debug::Debug;
import std::display::Display;

[derive(Debug, PartialEq)]
struct Meta { owner: str }
[derive(Debug, PartialEq)]
struct Task { title: str, done: bool, meta: Meta }
[derive(Debug, PartialEq)]
struct One { only: i32 }
[derive(Debug, PartialEq)]
struct Empty {}
[derive(Debug, PartialEq)]
struct Pair<A> { left: A, right: A }

/// Field-wise equality, written once over any struct's family.
fun fields_equal<S, T: (..: PartialEq)>(a: S, b: S, fields: (U in T: Key<S, U>)): bool {
	mut same = true;
	for key in fields {
		if a[key] != b[key] {
			same = false;
		}
	}
	same
}

/// A field-wise debug printer, written once over any struct's family.
fun debug_fields<S, T: (..: Debug)>(name: str, s: S, fields: (U in T: Key<S, U>)): str {
	mut parts: List<str> = [];
	for key in fields {
		parts.push(i"{key.name()}: {s[key].debug()}");
	}
	let joined = parts.join(", ");
	name + " { " + joined + " }"
}

/// The family's names, in order.
fun names<S, T: (..)>(fields: (U in T: Key<S, U>)): str {
	mut parts: List<str> = [];
	for key in fields {
		parts.push(key.name());
	}
	parts.join(",")
}

fun task(title: str, owner: str): Task {
	Task { title, done = false, meta = Meta { owner } }
}
"#;

fn runs(body: &str, expected_stdout: &str) {
    assert_compiles_and_runs(&format!("{PRELUDE}\n{body}"), expected_stdout);
}

fn fails_with(body: &str, message_part: &str) {
    assert_fails_with(&format!("{PRELUDE}\n{body}"), message_part);
}

// --- the family's elements are the literals (F1) -----------------------------

/// Each element equals the literal of its field, in declaration order, and
/// reaches the same place: read, write and `&mut`.
#[test]
fn b711_s5_each_element_is_its_fields_literal() {
    runs(
        r#"
fun main() {
	let fields = Key::fields<Task>();
	print(fields.0 == Task.title);
	print(fields.1 == Task.done);
	print(fields.2 == Task.meta);
	print(fields.2.name());
	mut t = task("a", "ada");
	print(t[fields.0]);
	t[fields.1] = true;
	print(t.done);
	let owner = &mut t[fields.2];
	owner.owner = "bo";
	print(t.meta.owner);
	print(t[fields.2.then(Meta.owner)]);
}
"#,
        "true\ntrue\ntrue\nmeta\na\ntrue\nbo\nbo\n",
    );
}

/// The family's type is the ordinary tuple of keys: it can be annotated,
/// and a position of it is a `Key` of that field's type.
#[test]
fn b711_s5_the_family_is_a_tuple_of_keys() {
    runs(
        r#"
fun main() {
	let fields: (Key<Task, str>, Key<Task, bool>, Key<Task, Meta>) = Key::fields<Task>();
	let title: Key<Task, str> = fields.0;
	print(title.name());
}
"#,
        "title\n",
    );
}

// --- walking it: arity 0, 1, 2 and more --------------------------------------

/// Field-wise equality and a field-wise debug printer, written once as
/// generic functions over the family, at structs of arity 3, 1 and 0 and at a
/// generic struct's instances.
#[test]
fn b711_s5_generic_code_walks_families_of_every_arity() {
    runs(
        r#"
fun main() {
	print(fields_equal(task("a", "x"), task("a", "x"), Key::fields<Task>()));
	print(fields_equal(task("a", "x"), task("a", "y"), Key::fields<Task>()));
	print(fields_equal(One { only = 1 }, One { only = 1 }, Key::fields<One>()));
	print(fields_equal(One { only = 1 }, One { only = 2 }, Key::fields<One>()));
	print(fields_equal(Empty {}, Empty {}, Key::fields<Empty>()));
	print(fields_equal(Pair { left = "a", right = "b" }, Pair { left = "a", right = "c" }, Key::fields<Pair<str>>()));
	print(debug_fields("Task", task("a", "x"), Key::fields<Task>()));
	print(debug_fields("One", One { only = 3 }, Key::fields<One>()));
	print(debug_fields("Empty", Empty {}, Key::fields<Empty>()));
	print(debug_fields("Pair", Pair { left = 1, right = 2 }, Key::fields<Pair<i32>>()));
}
"#,
        "true\nfalse\ntrue\nfalse\ntrue\nfalse\n\
         Task { title: \"a\", done: false, meta: Meta { owner = \"x\" } }\n\
         One { only: 3 }\nEmpty {  }\nPair { left: 1, right: 2 }\n",
    );
}

/// The generic forms agree with the derives they could replace.
#[test]
fn b711_s5_the_generic_walk_agrees_with_the_derive() {
    runs(
        r#"
fun main() {
	let a = task("a", "x");
	for b in [task("a", "x"), task("b", "x"), task("a", "y")] {
		print((a == b) == fields_equal(a, b, Key::fields<Task>()));
	}
}
"#,
        "true\ntrue\ntrue\n",
    );
}

/// The family walked with `std::tuple`'s methods inside generic code.
#[test]
fn b711_s5_a_family_is_walked_by_a_comprehension() {
    runs(
        r#"
import std::tuple::Tuple;

fun first_name<S, T: (2..)>(fields: (U in T: Key<S, U>)): str {
	let names = (key in fields => key.name());
	mut out = "";
	for name in names {
		out = out + name + ";";
	}
	out + i"{fields.len()}"
}

fun main() {
	print(first_name(Key::fields<Task>()));
	print(first_name(Key::fields<Pair<i32>>()));
}
"#,
        "title;done;meta;3\nleft;right;2\n",
    );
}

// --- generic structs (F4) and where `S` is written ----------------------------

/// A generic struct's family at an instance; `Self` and the impl's own
/// parameters inside an impl; a generic function's parameter as the
/// argument; each key equal to the R8 literal.
#[test]
fn b711_s5_a_generic_structs_family_at_an_instance() {
    runs(
        r#"
impl Pair<type A> {
	fun family(): (Key<Pair<A>, A>, Key<Pair<A>, A>) {
		Key::fields<Self>()
	}
	fun written(): (Key<Pair<A>, A>, Key<Pair<A>, A>) {
		Key::fields<Pair<A>>()
	}
}

fun keys_of<A>(): (Key<Pair<A>, A>, Key<Pair<A>, A>) {
	Key::fields<Pair<A>>()
}

fun main() {
	let p = Pair { left = 1, right = 2 };
	print(p[Pair<i32>::family().1]);
	print(p[Pair<i32>::written().0]);
	print(p[keys_of<i32>().1]);
	print(keys_of<str>().0 == Pair.left);
	print(names(Key::fields<Pair<List<str>>>()));
}
"#,
        "2\n1\n2\ntrue\nleft,right\n",
    );
}

// --- the fields a family holds -----------------------------------------------

/// A tuple-typed field, a closure-typed field (R12) and a recursive struct
/// are ordinary members of the family.
#[test]
fn b711_s5_tuple_closure_and_recursive_fields() {
    runs(
        r#"
struct Shape { at: (f64, f64), name: str, on_click: |i32| i32 }
struct Node { label: str, children: List<Node> }

fun main() {
	mut s = Shape { at = (1.0, 2.0), name = "s", on_click = |x| x + 1 };
	let f = Key::fields<Shape>();
	s[f.0] = (3.0, 4.0);
	print(s.at.0);
	print((s[f.2])(4));
	print(names(Key::fields<Shape>()));
	let n = Node { label = "r", children = [Node { label = "c", children = [] }] };
	print(n[Key::fields<Node>().1].len());
}
"#,
        "3\n5\nat,name,on_click\n1\n",
    );
}

/// Erased in order, the family is `AnyKey<S>::all()` (F2), and a std struct
/// whose fields are all `[internal]` has the empty family outside std (F3),
/// as `all()` and `S.x` leave them out.
#[test]
fn b711_s5_the_family_erased_is_all_and_internal_fields_are_left_out() {
    runs(
        r#"
import std::key::KeyPath;
import std::key::erased::AnyKey;

fun erased_in_order<S, T: (..)>(sample: S, fields: (U in T: Key<S, U>)): bool {
	let all = AnyKey<S>::all();
	mut index: usize = 0;
	mut same = true;
	for key in fields {
		if AnyKey<S>::of(key) != all[index] {
			same = false;
		}
		index += 1;
	}
	same && index == all.len()
}

fun main() {
	print(erased_in_order(task("a", "x"), Key::fields<Task>()));
	print(erased_in_order(One { only = 1 }, Key::fields<One>()));
	print(erased_in_order(Empty {}, Key::fields<Empty>()));
	print(names<KeyPath>(Key::fields<KeyPath>()) == "");
	print(AnyKey<KeyPath>::all().len());
}
"#,
        "true\ntrue\ntrue\ntrue\n0\n",
    );
}

/// A family key goes through a `[field_syntax]` door and a store handle's
/// `field`, as a literal does.
#[test]
fn b711_s5_a_family_key_opens_doors() {
    assert_compiles_and_runs(
        r#"
import std::shared::Shared;
import std::reactive::store::Store;

[derive(Storable)]
struct Address { city: str, zip: str }
[derive(Storable)]
struct User { name: str, address: Address }

struct Cursor<S, T> { root: Shared<S>, key: Key<S, T> }
impl Cursor<type S, type T> {
	fun set(self, value: T) {
		self.root.write()[self.key] = value;
	}
	[field_syntax]
	fun at<U>(self, key: Key<T, U>): Cursor<S, U> {
		Cursor { root = self.root, key = self.key.then(key) }
	}
}

fun main() {
	let user = Key::fields<User>();
	let address = Key::fields<Address>();
	let state = Shared::new(User { name = "ada", address = Address { city = "london", zip = "1" } });
	Cursor { root = state, key = user.1 }.at(address.0).set("paris");
	print(state.read().address.city);
	let store = Store::new(User { name = "Alice", address = Address { city = "Oslo", zip = "0150" } });
	print(store.field(user.0).get());
	store.field(user.1).field(address.1).set("9");
	print(store.address.zip.get());
}
"#,
        "paris\nAlice\n9\n",
    );
}

// --- what is refused ---------------------------------------------------------

/// A type parameter has no family a generic body can type: the refusal names
/// the parameter form generic code takes instead.
#[test]
fn b711_s5_a_type_parameters_family_is_refused() {
    fails_with(
        "fun f<S>(s: S) { let fields = Key::fields<S>(); }\nfun main() {}",
        "`Key::fields<S>()`: `S` is a type parameter, and the type of its field family is not \
         known while a generic body is checked. Take the family as a parameter, `fields: (U in \
         T: Key<S, U>)` with `T: (..)`",
    );
}

/// `Self` in a trait's default body names no one struct: the refusal says so
/// and steers to the parameter form, as a type parameter's does. A trait
/// written as the type is refused where it is written, as anywhere.
#[test]
fn b711_s5_a_traits_self_has_no_field_family() {
    fails_with(
        "trait Listed {\n\tfun count(): usize {\n\t\tlet family = Key::fields<Self>();\n\t\t0\n\t}\n}\n\
         fun main() {}",
        "`Key::fields<Self>()`: inside the trait `Listed`, `Self` is whichever type implements \
         it, and the type of its field family is not known while the trait's body is checked. \
         Take the family as a parameter, `fields: (U in T: Key<Self, U>)` with `T: (..)`",
    );
    fails_with(
        "trait Listed { fun count(): usize; }\nfun main() { let f = Key::fields<Listed>(); }",
        "'Listed' is a trait, not a type",
    );
}

#[test]
fn b711_s5_an_enum_has_no_field_family() {
    fails_with(
        "enum Color { Red, Green }\nfun main() { let f = Key::fields<Color>(); }",
        "`Key::fields<Color>()`: `Color` is an enum, and a field family lists a struct's fields",
    );
}

#[test]
fn b711_s5_a_resource_has_no_field_family() {
    let message = "`Handle` is a resource, and a key cannot reach into a resource's fields";
    fails_with(
        "[resource] struct Handle { fd: i32 }\nfun main() { let f = Key::fields<Handle>(); }",
        message,
    );
    // A struct that holds a resource is one.
    fails_with(
        "[resource] struct Fd { n: i32 }\nstruct Handle { fd: Fd }\n\
         fun main() { let f = Key::fields<Handle>(); }",
        message,
    );
}

#[test]
fn b711_s5_a_type_with_no_fields_a_key_can_name_is_refused() {
    for written in ["str", "i32", "List<i32>", "(i32, str)"] {
        fails_with(
            &format!("fun main() {{ let f = Key::fields<{written}>(); }}"),
            &format!("`Key::fields<{written}>()`: `{written}` has no fields a key can name"),
        );
    }
}

#[test]
fn b711_s5_a_generic_struct_needs_its_arguments() {
    fails_with(
        "fun main() { let f = Key::fields<Pair>(); }",
        "`Pair` takes 1 type argument, 0 given",
    );
}

#[test]
fn b711_s5_the_call_takes_one_type_argument_and_no_value() {
    fails_with(
        "fun main() { let f = Key::fields(); }",
        "`Key::fields` takes one type argument, the struct whose fields it lists, and was given 0",
    );
    fails_with(
        "fun main() { let f = Key::fields<Task, One>(); }",
        "and was given 2",
    );
    fails_with(
        "fun main() { let f = Key::fields<Task>(1); }",
        "`Key::fields<S>()` takes no arguments",
    );
}

#[test]
fn b711_s5_key_fields_is_no_function_value() {
    fails_with(
        "fun main() { let f = Key::fields; }",
        "`Key::fields` is no function value",
    );
}

/// Only the bare `Key` head answers: an applied head is an ordinary static
/// path, as before the stage.
#[test]
fn b711_s5_an_applied_key_head_is_no_family() {
    fails_with(
        "fun main() { let f = Key<Task, str>::fields(); }",
        "cannot find 'fields' in Key<Task, str>",
    );
}

/// No accepted program changes meaning: a struct's own `fields` is untouched,
/// and so is a field named `fields` (whose key is `S.fields`).
#[test]
fn b711_s5_a_structs_own_fields_member_is_untouched() {
    assert_compiles_and_runs(
        r#"
struct Form { fields: List<str> }
impl Form {
	fun fields(): str {
		"own"
	}
}
fun main() {
	print(Form::fields());
	let f = Form { fields = ["a"] };
	print(f[Form.fields].len());
	print(Key::fields<Form>().0 == Form.fields);
}
"#,
        "own\n1\ntrue\n",
    );
}
