//! Struct keys, stage S3c (B711, `proposal/struct-keys.md` §3.4, §3.5): the
//! PARTIAL door. A `[field_syntax]` method may take a `MaybeKey<T, _>`; a
//! handle type has at most one such door beside its total one. Field syntax
//! continues through it past a variant step or a subscript — the member
//! before the step FOLDS into the door's key: `app.owner::Some` is
//! `app.reach(App.owner::Some)`, `app.scores["ada"]` is
//! `app.reach(App.scores["ada"])` — and every partial step of a key literal
//! handed to a partial door is held to the bounds the door's impl puts on its
//! key's root, at the type the step leaves.
//!
//! std's store handles take it (`reach`): a handle made through a `MaybeKey`
//! reaches the SAME slot node as the one the old steps make (`.some()`, the
//! derive's `online()`, `.at(k).some()`), with the same identity, the same
//! gate and the same wakes (K4) — pinned here in both directions.
//!
//! One subject module of the `inference` test binary; the harness it is
//! written against lives in `support.rs`.

use crate::support::*;

/// A store over every partial step the store maps: an `Option` field, a
/// derived enum with a one-slot and a two-slot payload, a nested option, a
/// map; and a list and an array, which it does not.
const STORE: &str = r#"
import std::io::print;
import std::hash_map::HashMap;
import std::reactive::{ Flow, Owner, Signal, Source, run_with_owner };
import std::reactive::store::{ Storable, Store, StoreSome, store_census };
import std::shared::Shared;

let woke = Shared::new([""]);

fun mark(name: str) {
	woke.write().push(name);
}

/// What woke since the last call.
fun drained(): str {
	mut out = "";
	for name in woke.read() {
		if out != "" {
			out = out + " ";
		}
		out = out + name;
	}
	woke.write() = [];
	if out == "" { "[-]" } else { i"[{out}]" }
}

fun census<T>(store: Store<T>): str {
	let (slots, nodes) = store_census(store);
	i"slots={slots} nodes={nodes}"
}

[derive(Storable, PartialEq)]
struct Person {
	name: str,
	nick: Option<str>,
}

[derive(Storable, PartialEq)]
enum Shape {
	Circle(f64),
	Rect(f64, f64),
	Empty,
}

[derive(Storable)]
struct App {
	owner: Option<Person>,
	shape: Shape,
	depth: Option<Option<i32>>,
	scores: HashMap<str, i32>,
	rows: List<i32>,
	grid: [i32; 3],
	title: str,
}

fun app(): Store<App> {
	mut scores: HashMap<str, i32> = HashMap::new();
	scores.insert("ada", 3);
	Store::new(App {
		owner = Some(Person { name = "ann", nick = Some("a") }),
		shape = Shape::Rect(1.0, 2.0),
		depth = Some(Some(4)),
		scores,
		rows = [1, 2],
		grid = [1, 2, 3],
		title = "t",
	})
}

/// `app()`, for a body whose `app` names a store.
fun fresh(): Store<App> {
	app()
}
"#;

fn store_program(body: &str) -> String {
    format!("{STORE}\nfun main() {{\n{body}\n}}\n\nmain();\n")
}

fn store_runs(body: &str, expected_stdout: &str) {
    assert_compiles_and_runs(&store_program(body), expected_stdout);
}

fn store_refused(body: &str, message_part: &str) {
    assert_fails_with(&store_program(body), message_part);
}

// --- what reads through ------------------------------------------------------

/// A variant step after a member reads as the partial door's call with the
/// member and the step folded into one key: the same handle — the same
/// identity — as the old steps make, for an `Option`, a derived enum's
/// one-slot payload, a nested option, a step continuing past one, and a map
/// entry. A held `MaybeKey` through the written call is the same handle too.
#[test]
fn partial_door_field_syntax_reaches_the_handle_the_old_steps_make() {
    store_runs(
        r#"
        let app = app();
        let owner: StoreSome<Person> = app.owner::Some;
        print(owner.identity() == app.owner.some().identity());
        print(app.owner::Some.name.identity() == app.owner.some().name.identity());
        print(app.owner::Some.nick::Some.identity() == app.owner.some().nick.some().identity());
        print(app.depth::Some::Some.identity() == app.depth.some().some().identity());
        print(app.shape::Circle.identity() == app.shape.circle().identity());
        print(app.scores["ada"].identity() == app.scores.at("ada").some().identity());
        let held = App.owner::Some.name;
        print(app.reach(held).identity() == app.owner.some().name.identity());
        print(app.reach(App.owner::Some).name.identity() == owner.name.identity());
        print(app.owner::Some.identity() == app.shape::Circle.identity());
        print(app.owner::Some.name.get());
        print(app.owner::Some.nick::Some.get());
        print(app.depth::Some::Some.get());
        print(app.scores["ada"].get());
        print(app.scores["bob"].get());
        print(app.shape::Circle.get());
        "#,
        "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\nfalse\nSome(\"ann\")\nSome(\"a\")\nSome(4)\nSome(3)\nNone\nNone\n",
    );
}

/// A payload of several slots is reached one slot at a time (R4): the slot's
/// node is the payload node's child by position, which the derive's diff
/// wakes, so a write to slot 1 wakes slot 1's watcher and the payload's, and
/// not slot 0's.
#[test]
fn partial_door_a_payload_slot_is_its_own_node() {
    store_runs(
        r#"
        let app = app();
        print(app.shape::Rect.0.get());
        print(app.shape::Rect.1.get());
        let watching = Owner::new();
        run_with_owner(watching, || {
            app.shape::Rect.0.effect_on_change(|_x| mark("slot0"));
            app.shape::Rect.1.effect_on_change(|_x| mark("slot1"));
            app.shape.rect().effect_on_change(|_x| mark("payload"));
            app.shape.is_rect().effect_on_change(|_x| mark("flag"));
        });
        print(app.shape::Rect.1.patch(5.0));
        print(drained());
        app.shape.set(Shape::Rect(1.0, 5.0));
        print(drained());
        app.shape.set(Shape::Rect(7.0, 5.0));
        print(drained());
        app.shape.set(Shape::Empty);
        print(drained());
        print(app.shape::Rect.1.patch(6.0));
        print(app.shape::Rect.1.get());
        print(drained());
        watching.dispose();
        print(census(app));
        "#,
        "Some(1.0)\nSome(2.0)\ntrue\n[slot1 payload]\n[-]\n[slot0 payload]\n[slot0 slot1 payload flag]\nfalse\nNone\n[-]\nslots=0 nodes=1\n",
    );
}

/// K4 in both directions, for each mapped kind: a write through the handle a
/// `MaybeKey` makes wakes a watcher on the handle the old steps make exactly
/// once, and the other way round; a sibling's watcher is not woken; the
/// ancestor's is; and one subscription through either stands on ONE slot.
#[test]
fn partial_door_a_write_through_either_handle_wakes_the_other_once() {
    store_runs(
        r#"
        let app = app();
        let watching = Owner::new();
        run_with_owner(watching, || {
            app.owner.some().name.effect_on_change(|_n| mark("old-name"));
            app.owner::Some.name.effect_on_change(|_n| mark("new-name"));
            app.owner::Some.nick::Some.effect_on_change(|_n| mark("nick"));
            app.owner.effect_on_change(|_o| mark("owner"));
            app.scores.at("ada").some().effect_on_change(|_s| mark("old-ada"));
            app.scores["ada"].effect_on_change(|_s| mark("new-ada"));
            app.scores["bob"].effect_on_change(|_s| mark("bob"));
            app.depth.some().some().effect_on_change(|_d| mark("old-depth"));
            app.depth::Some::Some.effect_on_change(|_d| mark("new-depth"));
        });
        print(census(app));
        print(app.owner::Some.name.patch("bo"));
        print(drained());
        print(app.owner.some().name.patch("cy"));
        print(drained());
        print(app.scores["ada"].patch(9));
        print(drained());
        print(app.scores.at("ada").some().patch(10));
        print(drained());
        app.scores.at("bob").set(Some(1));
        print(drained());
        print(app.depth::Some::Some.patch(5));
        print(drained());
        print(app.depth.some().some().patch(6));
        print(drained());
        watching.dispose();
        print(census(app));
        // The same subscriptions made only one way or only the other stand on
        // the same slots and nodes.
        let old = fresh();
        let new = fresh();
        let both = Owner::new();
        run_with_owner(both, || {
            old.owner.some().nick.some().effect_on_change(|_n| {});
            old.scores.at("ada").some().effect_on_change(|_s| {});
            old.shape.circle().effect_on_change(|_s| {});
            new.owner::Some.nick::Some.effect_on_change(|_n| {});
            new.scores["ada"].effect_on_change(|_s| {});
            new.reach(App.shape::Circle).effect_on_change(|_s| {});
        });
        print(i"{census(old)} / {census(new)}");
        both.dispose();
        "#,
        "slots=6 nodes=14\ntrue\n[old-name new-name owner]\ntrue\n[old-name new-name owner]\ntrue\n[old-ada new-ada]\ntrue\n[old-ada new-ada]\n[bob]\ntrue\n[old-depth new-depth]\ntrue\n[old-depth new-depth]\nslots=0 nodes=1\nslots=3 nodes=10 / slots=3 nodes=10\n",
    );
}

/// Liveness agrees with the old handles: while the variant (or the entry) is
/// not there, `get` is `None`, `patch` answers `false` and writes nothing —
/// nothing is created (an absent map key stays absent) — and `live()` reads
/// and wakes as `.some()`'s does.
#[test]
fn partial_door_liveness_agrees_with_the_old_handles() {
    store_runs(
        r#"
        let app = app();
        let watching = Owner::new();
        run_with_owner(watching, || {
            app.owner::Some.live().effect_on_change(|live| mark(i"new-live {live}"));
            app.owner.some().live().effect_on_change(|live| mark(i"old-live {live}"));
        });
        print(app.owner::Some.live().get());
        app.owner.set(None);
        print(drained());
        print(app.owner::Some.get().is_none());
        print(app.owner::Some.name.patch("x"));
        print(app.owner.get().is_none());
        print(app.owner::Some.live().get());
        app.owner.set(Some(Person { name = "di", nick = None }));
        print(drained());
        print(app.owner::Some.nick::Some.patch("d"));
        print(app.owner.some().nick.get());
        print(app.scores["bob"].patch(1));
        print(app.scores.len());
        print(app.scores["bob"].live().get());
        print(app.scores["ada"].live().get());
        watching.dispose();
        "#,
        "true\n[new-live false old-live false]\ntrue\nfalse\ntrue\nfalse\n[new-live true old-live true]\nfalse\nSome(None)\nfalse\n1\nfalse\ntrue\n",
    );
}

/// A handle through a partial step is a `StoreSome` like any other: it reads
/// further through the total door, `assume`s inside an owner, and copies only
/// what it reads.
#[test]
fn partial_door_a_handle_through_a_step_assumes_and_reads_on() {
    store_runs(
        r#"
        let app = app();
        let page = Owner::new();
        run_with_owner(page, || {
            let owner = app.owner::Some.assume();
            print(owner.name.get());
            owner.name.set("eve");
        });
        print(app.owner::Some.name.get());
        page.dispose();
        "#,
        "ann\nSome(\"eve\")\n",
    );
}

// --- what is refused ---------------------------------------------------------

/// A list's position has no node of its own in a store (Q11), and the store's
/// partial door is bounded by `StoreThrough`, which a `List` (and a fixed
/// array) does not implement: the step is refused where it is written —
/// through field syntax and as a literal handed to `reach` — with the bound
/// trait's steer, which names `.by_key(key)`.
#[test]
fn partial_door_a_store_refuses_a_position_where_it_is_written() {
    store_refused(
        "let app = app(); let r = app.rows[0];",
        "`app.rows[0]` reads through `[field_syntax]` as `.reach(App.rows[0])`, and its step `[0]` \
         leaves a `List<i32>`: `reach` steps through each partial step of its key as field syntax \
         would, and its impl needs `List<i32>: StoreThrough`, which `List<i32>` does not implement",
    );
    store_refused(
        "let app = app(); let r = app.rows[0];",
        "read an element of a keyed list with `.by_key(key)`",
    );
    store_refused(
        "let app = app(); let g = app.grid[1];",
        "its step `[1]` leaves a `[i32; 3]`",
    );
    store_refused(
        "let app = app(); let r = app.reach(App.rows[0]);",
        "this call is `.reach(App.rows[0])`, and its step `[0]` leaves a `List<i32>`",
    );
}

/// A held key carrying a position reaches the door at run time, where the
/// store refuses it by name: a panic, never a handle on a node nothing wakes.
#[test]
fn partial_door_a_held_key_with_a_position_panics_by_name() {
    assert_run_panics(
        &store_program(
            r#"
            let app = app();
            let i: usize = 0;
            let key: MaybeKey<App, i32> = App.rows[i];
            let _r = app.reach(key);
            "#,
        ),
        "a store handle cannot follow the list position in `rows[0]`",
    );
}

/// A variant step on a field whose type has no variants is refused as the key
/// literal's step is; a store over a struct that does not derive `Storable`
/// is refused at the door's bound, with `StoreThrough`'s steer.
#[test]
fn partial_door_a_step_the_key_refuses_is_refused_at_the_read() {
    store_refused(
        "let app = app(); let t = app.title::Some;",
        "a variant step reaches into an `Option` or an enum's payload: `App.title` has type \
         `str`, which has no variants",
    );
    assert_fails_with(
        r#"
        import std::reactive::store::{ Store };
        struct Plain { nick: Option<str> }
        fun main() {
            let plain = Store::new(Plain { nick = None });
            let n = plain.reach(Plain.nick::Some);
        }
        "#,
        "'Plain' does not implement trait 'StoreThrough'",
    );
}

/// A remote handle's map entry is a demand boundary made from the key's
/// value, which a key holds only as its hash: `reach` on a remote handle is
/// bounded by `RemoteThrough`, which a map does not implement, so an entry
/// step is refused where it is written (the steer names `.at(key)`).
#[test]
fn partial_door_a_remote_handle_refuses_a_map_entry() {
    assert_fails_with(
        r#"
        import std::hash_map::HashMap;
        import std::reactive::store::{ RemoteStore, Storable };
        import std::wire::Wire;
        [derive(Storable, Wire)]
        struct Global { scores: HashMap<str, i32>, motd: Option<str> }
        fun read(g: RemoteStore<Global>) {
            let ok = g.motd::Some;
            let ada = g.scores["ada"];
        }
        fun main() {}
        "#,
        "its step `[\"ada\"]` leaves a `HashMap<str, i32>`: `reach` steps through each partial \
         step of its key as field syntax would, and its impl needs `HashMap<str, i32>: \
         RemoteThrough`",
    );
    assert_fails_once_with(
        r#"
        import std::hash_map::HashMap;
        import std::reactive::store::{ RemoteStore, Storable };
        import std::wire::Wire;
        [derive(Storable, Wire)]
        struct Global { scores: HashMap<str, i32>, motd: Option<str> }
        fun read(g: RemoteStore<Global>) {
            let ok = g.motd::Some;
            let ada = g.scores["ada"];
        }
        fun main() {}
        "#,
        "reach it with `.at(key)`",
    );
}

// --- a library's doors -------------------------------------------------------

/// A library handle with both doors: a lens over a shared root, its key a
/// `MaybeKey` composed with `then`. Field syntax reads through the partial
/// door past every step the key machinery has, a list position included —
/// the library's door takes it (no bound).
const LENS: &str = r#"
import std::hash_map::HashMap;
import std::shared::Shared;

enum Shape { Circle(f64), Rect(f64, f64) }
struct Device { label: str }
struct Profile {
	nick: Option<str>,
	tags: List<str>,
	scores: HashMap<str, i32>,
	shape: Shape,
	device: Option<Device>,
}

struct Lens<S, T> { root: Shared<S>, key: MaybeKey<S, T> }

impl Lens<type S, type T> {
	fun get(self): Option<T> { self.key.get(&self.root.read()) }
	fun put(self, value: T): bool { self.key.put(&mut self.root.write(), value) }
	[field_syntax]
	fun at<U>(self, key: Key<T, U>): Lens<S, U> { Lens { root = self.root, key = self.key.then(key.maybe()) } }
	[field_syntax]
	fun maybe<U>(self, key: MaybeKey<T, U>): Lens<S, U> { Lens { root = self.root, key = self.key.then(key) } }
}

struct Root<S> { state: Shared<S> }

impl Root<type S> {
	[field_syntax]
	fun at<U>(self, key: Key<S, U>): Lens<S, U> { Lens { root = self.state, key = key.maybe() } }
	[field_syntax]
	fun maybe<U>(self, key: MaybeKey<S, U>): Lens<S, U> { Lens { root = self.state, key } }
}

fun profile(): Root<Profile> {
	mut scores: HashMap<str, i32> = HashMap::new();
	scores.insert("ada", 3);
	Root { state = Shared::new(Profile {
		nick = Some("n"),
		tags = ["a", "b"],
		scores,
		shape = Shape::Rect(1.0, 2.0),
		device = Some(Device { label = "phone" }),
	}) }
}
"#;

#[test]
fn partial_door_a_librarys_handle_reads_through_every_step() {
    assert_compiles_and_runs(
        &format!(
            r#"{LENS}
            fun main() {{
                let r = profile();
                print(r.nick::Some.get());
                print(r.tags[1].get());
                print(r.tags[5].get());
                print(r.scores["ada"].get());
                print(r.scores["bob"].put(1));
                print(r.shape::Rect.1.get());
                print(r.device::Some.label.get());
                print(r.nick::Some.put("m"));
                print(r.nick.get());
                let i: usize = 0;
                print(r.tags[i].put("z"));
                print(r.tags.get());
                print(r.maybe(Profile.device::Some.label).key == r.device::Some.label.key);
            }}
            main();
            "#
        ),
        "Some(\"n\")\nSome(\"b\")\nNone\nSome(3)\nfalse\nSome(2.0)\nSome(\"phone\")\ntrue\n\
         Some(Some(\"m\"))\ntrue\nSome([\"z\", \"b\"])\ntrue\n",
    );
}

/// The declaration: a partial door is accepted beside a total one, a second
/// partial door on one handle is refused by name, and the partial door's
/// shape is the total door's (its field type the method's own parameter).
#[test]
fn partial_door_the_declaration_admits_one_partial_door() {
    assert_compiles(
        r#"
        struct A { x: Option<i32> }
        struct B {}
        impl B {
            [field_syntax]
            fun at<U>(self, key: Key<A, U>): i32 { 1 }
            [field_syntax]
            fun maybe<U>(self, key: MaybeKey<A, U>): i32 { 2 }
        }
        fun main() {}
        "#,
    );
    assert_fails_with(
        r#"
        struct A { x: Option<i32> }
        struct B {}
        impl B {
            [field_syntax]
            fun maybe<U>(self, key: MaybeKey<A, U>): i32 { 1 }
        }
        impl B {
            [field_syntax]
            fun other<U>(self, key: MaybeKey<A, U>): i32 { 2 }
        }
        fun main() {}
        "#,
        "`B` already has a partial `[field_syntax]` method, `maybe`: a handle type has one taking \
         a `MaybeKey`, so that `handle.name::Some` means one call - read through `other` by \
         calling it",
    );
    assert_fails_with(
        r#"
        struct A { x: Option<i32> }
        struct B {}
        impl B {
            [field_syntax]
            fun maybe<U>(self, key: MaybeKey<A, i32>): i32 { 1 }
        }
        fun main() {}
        "#,
        "this one's key does not end at the method's own type parameter",
    );
}

/// R9 and the receiver's own members: a field of the handle itself is a
/// value, so a variant step after it is a step on a value, refused as before;
/// a method of the handle shadows the field it is named like, as for the
/// total door. A handle with only a total door keeps a variant step refused.
#[test]
fn partial_door_the_receivers_own_members_win() {
    assert_fails_with(
        &format!(
            "{LENS}\nstruct Own {{ nick: Option<str>, state: Shared<Profile> }}\n\
             impl Own {{\n\t[field_syntax]\n\tfun maybe<U>(self, key: MaybeKey<Profile, U>): Lens<Profile, U> {{ Lens {{ root = self.state, key }} }}\n}}\n\
             fun main() {{ let o = Own {{ nick = None, state = profile().state }}; let n = o.nick::Some; }}"
        ),
        "a variant step (`::Some`) stands only in a key literal's path, rooted at a struct type \
         (`Doc.title::Some`), and `o.nick` is a value",
    );
    assert_fails_with(
        &format!(
            "{LENS}\nstruct Shadow {{ state: Shared<Profile> }}\n\
             impl Shadow {{\n\tfun nick(self): i32 {{ 1 }}\n\t[field_syntax]\n\tfun at<U>(self, key: Key<Profile, U>): Lens<Profile, U> {{ Lens {{ root = self.state, key = key.maybe() }} }}\n\t[field_syntax]\n\tfun maybe<U>(self, key: MaybeKey<Profile, U>): Lens<Profile, U> {{ Lens {{ root = self.state, key }} }}\n}}\n\
             fun main() {{ let s = Shadow {{ state = profile().state }}; let n = s.nick::Some; }}"
        ),
        "`nick` is a method of `Shadow`",
    );
}

/// A subscript on a field-syntax read keeps its meaning on a handle with no
/// partial door: the total door's result is indexed (the door answers a
/// `List`). With a partial door, the same subscript is the door's step — the
/// one rule, said in the docs.
#[test]
fn partial_door_a_subscript_is_a_step_only_on_a_handle_with_a_partial_door() {
    assert_compiles_and_runs(
        r#"
        import std::shared::Shared;
        struct Doc { tags: List<str> }
        struct Plain { state: Shared<Doc> }
        impl Plain {
            [field_syntax]
            fun at<U>(self, key: Key<Doc, U>): U { self.state.read()[key] }
        }
        fun main() {
            let p = Plain { state = Shared::new(Doc { tags = ["a", "b"] }) };
            print(p.tags[1]);
            print(p.tags.len());
        }
        main();
        "#,
        "b\n2\n",
    );
    assert_compiles_and_runs(
        r#"
        import std::shared::Shared;
        struct Doc { tags: List<str> }
        struct Both { state: Shared<Doc> }
        impl Both {
            [field_syntax]
            fun at<U>(self, key: Key<Doc, U>): U { self.state.read()[key] }
            [field_syntax]
            fun maybe<U>(self, key: MaybeKey<Doc, U>): Option<U> { key.get(&self.state.read()) }
        }
        fun main() {
            let b = Both { state = Shared::new(Doc { tags = ["a", "b"] }) };
            print(b.tags[1]);
            print(b.tags[7]);
            print(b.tags.len());
        }
        main();
        "#,
        "Some(\"b\")\nNone\n2\n",
    );
}

/// M211: a program whose only key mention is a partial step on a handle
/// loads `std::key` on demand — the step's own seed — and runs.
#[test]
fn partial_door_a_partial_step_alone_loads_std_key() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::reactive::store::{ Storable, Store };
        [derive(Storable)]
        struct App { nick: Option<str> }
        fun main() {
            let app = Store::new(App { nick = Some("n") });
            print(app.nick::Some.get());
        }
        main();
        "#,
        "Some(\"n\")\n",
    );
}

/// An assignment to a folded read is told the call it stands for: the partial
/// door's, on the chain's receiver, with the whole key — as a total read's
/// refusal names its door's call — and never the step's own text as a
/// receiver.
#[test]
fn partial_door_an_assignment_to_a_folded_read_names_its_call() {
    store_refused(
        r#"
        let app = app();
        app.owner::Some = Person { name = "x", nick = None };
        "#,
        "`app.owner::Some` reads through `[field_syntax]` as `app.reach(App.owner::Some)`, a \
         call, which answers a `StoreSome<Person>`: a value, not a place",
    );
    store_refused(
        r#"
        let app = app();
        app.scores["ada"] = 5;
        "#,
        "`app.scores[\"ada\"]` reads through `[field_syntax]` as \
         `app.reach(App.scores[\"ada\"])`, a call",
    );
    store_refused(
        r#"
        let app = app();
        app.owner::Some.nick::Some = "x";
        "#,
        "`app.owner::Some.nick::Some` reads through `[field_syntax]` as \
         `app.owner::Some.reach(Person.nick::Some)`, a call",
    );
}
