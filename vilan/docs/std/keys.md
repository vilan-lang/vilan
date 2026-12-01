# std::key reference

Typed paths into a struct (B711; the rules are the spec's, types §5.13).
`Task.title` is a `Key<Task, str>`, and `task[key]` is the field it names, as a
place. A path through a place that may not be there — an `Option`'s payload,
`Doc.title::Some`, a variant's payload slot, `Doc.shape::Rect.0`, a list's
position, `Doc.tags[i]`, or a map's entry, `Doc.scores["ada"]` — is a
`MaybeKey<Doc, F>`, reached by continuation (`get`, `view`, `change`, `put`).
`Key` and `MaybeKey` are in the prelude; `KeyPath` and `KeyStep` are imported
by name where a program writes their types:

```vilan,fragment
import std::key::{ KeyPath, KeyStep };
```

Keys work on both backends, with the same output. One shape is still
refused by the native backend (`--backend rust`), by name: a call handed two
loans into one value where one reaches through a key held in a value,
`both(&mut s[j], &mut s[k])`. Rust cannot see that two run-time places are
apart, so the build names the shape rather than failing in rustc. A key
literal there is its field chain, so `both(&mut s[S.a], &mut s[S.b])` builds,
as `both(&mut s.a, &mut s.b)` does.

## At a glance

| Item | Kind | One line |
|---|---|---|
| `S.x`, `S.a.b` | expression | a `Key<S, F>`: the field `x` of `S`, or a path of fields, at the leaf's type |
| `s[k]` | place | the field `k` names: read, assign, `&s[k]`, `&mut s[k]`, a `borrows` return |
| `Key<S, F>` | struct | a field (or path) of `S` whose type is `F`; `PartialEq`, `Hashable`; no constructor |
| `k.then(next)` | method | `Key<S, M>` then `Key<M, F>` is a `Key<S, F>` |
| `k.path()` | method | the key with its types erased, a `KeyPath` |
| `k.name()` | method | the field names joined with `.`: `"meta.owner"` |
| `k.starts_with(prefix)` | method | whether `prefix`'s path starts this key's (a key starts with itself) |
| `KeyPath` | struct | an erased path: `name()`, `steps()`, `starts_with(p)`, `then(p)`; `PartialEq`, `Hashable` |
| `KeyStep` | struct | one step: `name()`, `index()` (a field's, a variant's or a list position's), `owner()` (the declaring struct or enum, `src/model.vl::Task`, for display; `""` for a value step), `position()` (a variant step's payload slot), `may_miss()` |
| `[field_syntax]` | attribute | on a handle's `fun at<U>(self, key: Key<T, U>)`: `handle.name` reads as `handle.at(T.name)`; on its `fun maybe<U>(self, key: MaybeKey<T, U>)`, the partial door: `handle.name::Some` reads as `handle.maybe(T.name::Some)` |
| `S.x::Some`, `S.x::V.0` | expression | a `MaybeKey<S, F>`: an `Option`'s payload, or one slot of a variant's payload |
| `MaybeKey<S, F>` | struct | a path of `S` to a place of type `F` that may not be there; `PartialEq`, `Hashable`, `Debug`; no constructor |
| `k.get(&s)` | method | the place copied out, `Option<F>` |
| `k.view(&s, \|place\| ..)` | method | lends the place when it is there; answers whether it was |
| `k.change(&mut s, \|place\| ..)` | method | lends the place for writing when it is there; answers whether it was |
| `k.put(&mut s, v)` | method | writes the place when it is there, never creating it; answers whether it was |
| `k.maybe()` | method | a `Key` held in a value as a `MaybeKey` (a literal needs no call) |
| `k.some()` | method | on a key (either kind) whose field is an `Option<T>`: the key of its `Some` payload |
| `S.xs[i]`, `S.m[key]` | expression | a `MaybeKey<S, F>`: a `List`'s or a `[T; n]`'s position, or a `HashMap`'s entry, holding the value |
| `k.at(i)` | method | on a key (either kind) whose field is a `List<E>` or a `[E; n]`: the key of position `i` |
| `k.entry(key)` | method | on a key (either kind) whose field is a `HashMap<K, V>`: the key of the entry under `key` |
| `AnyKey<S>` | struct (`std::key::erased`) | a path known to name a place of `S`, made from run-time data; `PartialEq`, `Hashable`, `Debug`, `Wire`, `Json`; no constructor |
| `AnyKey<S>::parse(text)` | function | the key `name()` spells, or `None` for text that names no place of `S` |
| `AnyKey<S>::all()` | function | the fields of `S`, one key each, in declaration order |
| `AnyKey<S>::of(key)`, `of_maybe(key)` | function | a typed key's path, erased |
| `any.typed<F>()` | method | the `Key<S, F>` of a total path ending at an `F`, equal to the literal; else `None` |
| `any.maybe_typed<F>()` | method | the `MaybeKey<S, F>` of a path ending at an `F`, equal to the literal; else `None` |
| `Key::fields<S>()` | function | the struct `S`'s keys in declaration order, a tuple `(Key<S, F1>, .., Key<S, Fn>)`, each element the literal `S.f` |

## Reading and writing through a key

```vilan
struct Meta { owner: str, stars: i32 }
struct Task { title: str, meta: Meta }

fun at<F>(task: &mut Task, key: Key<Task, F>): &mut F borrows task {
	task[key]
}

fun main() {
	mut task = Task { title = "a", meta = Meta { owner = "ada", stars = 1 } };
	task[Task.meta.owner] = "bob";
	task[Task.meta.stars] += 2;
	at(&mut task, Task.title) = "b";
	at(&mut task, Task.meta).owner = "cy";
	print(task.title);       // b
	print(task.meta.stars);  // 3
	print(task.meta.owner);  // cy
}
```

A key over a generic struct takes the struct's arguments from where it lands:

```vilan
struct Pair<T> { left: T, right: T }

fun main() {
	let pair = Pair { left = 1, right = 2 };
	let left: Key<Pair<i32>, i32> = Pair.left;
	print(pair[left]);        // 1
	print(pair[Pair.right]);  // 2: the subject gives the arguments
}
```

## What a key costs

A key is a plain value with no cycles: copying one is cheap, and storing one
keeps nothing else alive.

- **A subscript through a literal** (`task[Task.meta.owner]`) is the field
  access itself, on both backends: no key value is built.
- **A key held in a value** reaches its field through the steps it carries on
  the JS backend. Natively it carries the field's two accessors, one to read
  and one to write, beside its path.
- **A literal as a value** is one constant per distinct literal, copied where
  it is written. Natively a copy allocates the path's list once. The step
  names are shared, and a literal's accessors are two plain functions.
- **`then`** builds the joined path and, natively, one shared allocation for
  the composed accessors. A copy of the result shares that allocation.

## Identity

Keys compare and hash by their paths, so a table keyed by keys has one entry
per field however each key was written:

```vilan
import std::hash_map::HashMap;

struct Meta { owner: str }
struct Task { title: str, meta: Meta }

fun main() {
	mut labels: HashMap<Key<Task, str>, str> = HashMap::new();
	labels.insert(Task.meta.owner, "owner");
	print(labels.get(Task.meta.then(Meta.owner)).unwrap_or("none"));  // owner
	print(Task.meta.owner.starts_with(Task.meta));                     // true
	print(Task.meta.owner.path().name());                              // meta.owner
}
```

A step is the field of one struct declaration: `Left.x` and `Right.x` are
different steps even when both are their struct's first field, and
`Pair<i32>.left` and `Pair<str>.left` are the same step.

`KeyStep::owner()` names that declaration for a reader: the declaring file, the
items it sits inside, and the struct (`src/model.vl::Task`,
`src/app.vl::render::Row`, a `#2` where one function declares two of a name).
It is for display and debugging, NOT a stable storage format: it moves when the
file is renamed or its declarations move. Data that outlives a build stores a
key by `name()` (`"meta.owner"`), which `AnyKey<S>::parse` reads back (below).

## Debug

`Key`, `KeyPath` and `KeyStep` implement `Debug`, so `[derive(Debug)]` takes a
struct holding one. A key debugs as it is written — `Task.meta.owner`, its root
struct's name and its fields' — a path as `KeyPath(Task.meta.owner)` and a step
as `KeyStep(Meta.owner)`. `print` and `dbg` show a key's layout instead.
A key's encodings — by step index on the wire, by name in stored data — are
`std::key::erased`'s, so `[derive(Json)]` and `[derive(Wire)]` take a struct
with a key field where that module is imported (below), and refuse it, naming
the import, where it is not.

## Field syntax on a handle

A handle that reaches a struct's fields by key — a cursor into shared state, an
optic, a lens's slot — declares ONE method `[field_syntax]`, and a member that
names a field of the struct then reads as that method's call with the field's
key: `user.address.city` is `user.at(User.address).at(Address.city)`. The read
is checked, typed and built as the call, so a chain follows from each call's
result type.

```vilan
import std::shared::Shared;

struct Address { city: str }
struct User { name: str, address: Address }

/// A read/write cursor at one place inside a shared root.
struct Cursor<S, T> { root: Shared<S>, key: Key<S, T> }

impl Cursor<type S, type T> {
	fun get(self): T {
		self.root.read()[self.key]
	}

	fun set(self, value: T) {
		self.root.write()[self.key] = value;
	}

	[field_syntax]
	fun at<U>(self, key: Key<T, U>): Cursor<S, U> {
		Cursor { root = self.root, key = self.key.then(key) }
	}
}

fun main() {
	let state = Shared::new(User { name = "ada", address = Address { city = "london" } });
	let address = Cursor { root = state, key = User.address };
	let city = address.city;              // address.at(Address.city)
	city.set("paris");
	print(state.read().address.city);     // paris
	print(address.city.key.name());       // address.city
}
```

The rule, for a receiver whose type has a `[field_syntax]` method taking a
`Key<T, U>`:

- **What reads through.** A member that is NOT a member of the receiver and
  names a field of `T`. `T` is the struct at the receiver's arguments — a
  generic struct's key takes its arguments from the method's parameter, as any
  key literal does. Where `T` is a type parameter at the receiver, or no
  struct, nothing reads through and the plain "no field" refusal stands.
- **The receiver's own members win.** Its own fields are read as fields. A
  field of `T` named like one of the receiver's methods (`get` above) is
  shadowed: a bare `.get` is no method reference, so the read is refused with
  both written forms, `address.get()` for the method and `address.at(Address.get)`
  for the field.
- **What a key refuses, field syntax refuses.** A field `T.name` cannot name
  — std's `[internal]` one, a field of a resource or of an `external` struct —
  is refused at the member with the key literal's own reason.
- **A value, not a place.** The read is the method's result: `user.name = v`
  is refused with the call it stands for and the type it answers (write through
  what the method returns; when that type has a `set` method, the message says
  `.set(..)`).
- **A field is not a method.** `user.name()`, where `name` is a field of `T`
  and no method of the receiver, is refused with the field syntax that reads it
  (`vilan check --fix` rewrites it).

The declaration has one shape, checked where it is written: `fun at<U>(self,
key: Key<T, U>): R`, the receiver taken as `self` or `&self` (not `&mut self`:
a chain's next step reads through a call's result, which is never a place; not
`own self`, which would move the handle on a read that looks like a field), one
plain key parameter whose field type is the method's only type parameter, and
`T` a struct or a type parameter of the impl. It labels a bodied method of an
inherent `impl` on a struct — not a trait's method or a trait impl's — and a
handle type has one: a second `[field_syntax]` method on the same struct is
refused by name. The name of the method is the author's; `at` is the
convention.

Keys have no identity key yet (`Key<S, S>`), so a handle at the ROOT of its
state is its own type, whose `[field_syntax]` method starts a cursor:
`fun at<U>(self, key: Key<S, U>): Cursor<S, U> { Cursor { root = self.state,
key } }` on a `Root<S>`.

std's store handles read their fields through exactly this door: `Store`,
`StoreSome`, `RemoteStore` and `RemoteStoreSome` each declare one
`[field_syntax] fun field<U>(self, key: Key<T, U>)`, so `app.user.name` is
`app.field(App.user).field(User.name)` (the **Field syntax** paragraph of
[std::store](store.md)). Their impls bound `T` by `StoreFields`, which
`[derive(Storable)]` implements: a door whose impl bounds the struct it reads
through refuses a struct that misses the bound at the member, quoting the
first paragraph of the bound trait's doc comment as the steer.

### The partial door

A handle may declare a second `[field_syntax]` method, its PARTIAL door,
taking a `MaybeKey<T, U>` in place of the `Key<T, U>`. Field syntax then reads
on past a partial step: the member before the step and the step itself are ONE
key, handed to the partial door.

```vilan
import std::hash_map::HashMap;
import std::shared::Shared;

struct Device { label: str }
enum Presence { Online(Device), Away(str, i32) }
struct Profile { nick: Option<str>, presence: Presence, tags: List<str>, scores: HashMap<str, i32> }

/// A cursor at a place that may not be there.
struct Lens<S, T> { root: Shared<S>, key: MaybeKey<S, T> }

impl Lens<type S, type T> {
	fun get(self): Option<T> {
		self.key.get(&self.root.read())
	}

	[field_syntax]
	fun at<U>(self, key: Key<T, U>): Lens<S, U> {
		Lens { root = self.root, key = self.key.then(key.maybe()) }
	}

	[field_syntax]
	fun maybe<U>(self, key: MaybeKey<T, U>): Lens<S, U> {
		Lens { root = self.root, key = self.key.then(key) }
	}
}

/// The root of the state, whose doors start a cursor.
struct Root<S> { state: Shared<S> }

impl Root<type S> {
	[field_syntax]
	fun at<U>(self, key: Key<S, U>): Lens<S, U> {
		Lens { root = self.state, key = key.maybe() }
	}

	[field_syntax]
	fun maybe<U>(self, key: MaybeKey<S, U>): Lens<S, U> {
		Lens { root = self.state, key }
	}
}

fun main() {
	mut scores: HashMap<str, i32> = HashMap::new();
	scores.insert("ada", 3);
	let root = Root { state = Shared::new(Profile {
		nick = Some("al"),
		presence = Presence::Online(Device { label = "phone" }),
		tags = ["a", "b"],
		scores,
	}) };
	print(root.nick::Some.get());                   // Some("al")   root.maybe(Profile.nick::Some)
	print(root.presence::Online.label.get());       // Some("phone")
	print(root.presence::Away.1.get());             // None: the variant is not live
	print(root.tags[1].get());                      // Some("b")    root.maybe(Profile.tags[1])
	print(root.scores["ada"].get());                // Some(3)
	print(root.scores["bob"].get());                // None
}
```

The rule, for a receiver whose type has a partial door over the struct `T` its
total door reads (both doors' `T` the same struct at the receiver):

- **A variant step after a member** (`h.nick::Some`, `h.presence::Away.1`,
  `h.depth::Some::Some`) reads as the partial door's call with the member's
  field and every variant step after it as one key literal:
  `h.maybe(Profile.presence::Away.1)`. Members after the steps read through
  the result's own doors (`h.presence::Online.label` is
  `h.maybe(Profile.presence::Online).at(Device.label)`). R4's syntax exactly,
  and the key literal's rules for the step: a variant of the field's enum that
  holds a value, a position for a payload of several slots.
- **A subscript after a member** (`h.tags[i]`, `h.scores["ada"]`) on such a
  receiver is the door's value step: `h.maybe(Profile.tags[i])`. ONE rule
  says when a subscript is a step: it is written directly on a field-syntax
  read whose receiver has a partial door. On a handle with no partial door a
  subscript indexes the total door's result, as it always did (a door that
  answers a `List` is indexed).
- **What the door steps through, its bound says.** Every partial step of a key
  literal handed to a partial door — written, or minted by field syntax — is
  held to the bounds the door's impl puts on its key's root `T`, at the type
  the step LEAVES: the door steps through each partial step as field syntax
  would. A step out of a type that misses the bound is refused where it is
  written, quoting the bound trait's first doc paragraph as the steer. A door
  with no bound takes every step.
- **The receiver's own members win**, as for the total door: a field of the
  handle itself is a value (a variant step after it is a step on a value), and
  a method of the handle shadows a field it is named like.
- A handle type has at most one partial door beside its one total door: a
  second is refused by name. The shape is the total door's, with the key a
  `MaybeKey<T, U>`.

std's store handles have one, `reach` (the **Through a partial key** section
of [std::store](store.md)): `app.owner::Some` is `app.reach(App.owner::Some)`,
the handle `.some()` makes.

## Places that may not be there: `MaybeKey`

A VARIANT STEP, `::Variant`, reaches into an `Option` or another enum's
payload: `Doc.title::Some` over `title: Option<str>` is a `MaybeKey<Doc, str>`.
A payload of several slots is reached one slot at a time, by position:
`Doc.shape::Rect.0`. The position may be left out of a one-slot payload
(`Doc.shape::Circle` and `Doc.shape::Circle.0` are one key). Steps continue
past a variant step — a field of the payload struct, another variant step —
and a path with any variant step is partial: total then total is total,
anything with a partial step is a `MaybeKey`.

```vilan
enum Shape { Circle(f64), Rect(f64, f64), Dot }
struct User { name: str, age: i32 }
struct Doc { title: Option<str>, owner: Option<User>, shape: Shape }

fun main() {
	mut d = Doc {
		title = Some("a"),
		owner = Some(User { name = "ada", age = 3 }),
		shape = Shape::Rect(1.0, 2.0),
	};
	print(Doc.title::Some.get(&d));             // Some("a")
	print(Doc.shape::Circle.get(&d));           // None: another variant
	print(Doc.owner::Some.age.put(&mut d, 4));  // true
	print(Doc.shape::Rect.1.change(&mut d, |h| {
		h = *h * 10.0;
	}));                                         // true
	d.title = None;
	print(Doc.title::Some.put(&mut d, "b"));    // false: put never creates
	print(d.title);                             // None
}
```

A `MaybeKey` has no `s[k]`: its place is not always there, so it is reached
by CONTINUATION, and each form answers whether the place was there.

- `k.get(&s)` copies the place out as an `Option<F>`.
- `k.view(&s, |place| ..)` lends `place: &F` to the closure when the place is
  there.
- `k.change(&mut s, |place| ..)` lends `place: &mut F`, to write in place.
- `k.put(&mut s, value)` is `change` with an assignment. It never creates a
  missing place: a `None` stays `None`, another variant stays as it was.

A variant step is refused by name where it names no place: an unknown
variant (with a near spelling), a UNIT variant (`Doc.shape::Dot` holds no
value; test for it with `is Shape::Dot`), a multi-slot payload without its
position or with one out of range, a field that is no enum (`Doc.n::Some`
over an `i32`), and a variant step on a VALUE (`d.title::Some`, where `d` is
a binding: test a value's variant with `is` or `match`). A key is rooted at a
struct: an enum's name does not root one (`Shape::Rect.0` is no key).

**Composition.** `then` composes either kind: `Key` then `Key` is a `Key`, and
any partial half makes a `MaybeKey`. A total key LITERAL is a `MaybeKey` where
one is expected, so `partial.then(User.age)` needs nothing more; a total key
held in a value becomes one with `k.maybe()`, and `Key::then` takes a total
key (`k.maybe().then(partial)` composes a held total key with a partial
one). `k.some()`, on a key of either kind whose field is an `Option<T>`, is
the key of its `Some` payload, for generic code:

```vilan
struct User { name: str }
struct Doc { owner: Option<User> }

fun payload<S, T>(key: Key<S, Option<T>>, subject: &S): Option<T> {
	key.some().get(subject)
}

fun main() {
	let d = Doc { owner = Some(User { name = "ada" }) };
	print(payload(Doc.owner, &d).map(|user| user.name));              // Some("ada")
	print(Doc.owner.some().then(User.name) == Doc.owner::Some.name);   // true
}
```

**Identity.** A `MaybeKey` compares, hashes and debugs by its path, as a
total key does, and the laws K3 to K5 hold for it: keys with equal paths
reach the same place, and keys where neither path starts with the other
reach disjoint places — the slots of one variant (`::Rect.0`, `::Rect.1`)
among them, and different variants (`::Rect.0`, `::Circle`). A variant step's `name()`
is written as the literal writes it: `"shape::Rect.0"`, `"title::Some"`,
`"owner::Some.name"` (the position only for a payload of more than one
slot). Its `KeyStep` names the variant, `index()` is the variant's position
in its enum, `position()` the payload slot, and `may_miss()` is true.

**Cost.** A literal is one constant, as a `Key`'s is. On the JS backend a
continuation through a key LITERAL is a call of one function per literal and
continuation, whose body is the `match` the literal spells (a tag test per
variant step), so `get` and `put` through a literal cost what the
hand-written `match` does; a key held in a value walks its steps at run
time. Natively a `MaybeKey` carries two projections answering `Option`; a
literal's are plain functions, one `match` per variant step, and `then`
shares one allocation as `Key`'s does. `view` and `change` take a closure,
which costs what a closure costs. The continuations keep nothing they are
handed, so the closure may capture a view.

A handle's total `[field_syntax]` door takes a `Key`; a variant step written
through a handle that has no PARTIAL door (`handle.title::Some`) is a step on
the read's VALUE, and refused as one. A partial door is below.

## Steps that hold a value: lists and maps

A VALUE STEP, `[..]` after a key's step, reaches into the collection that
step reached: a `List`'s or a fixed array's POSITION (a `usize`), or a
`HashMap`'s ENTRY (the map's key type). The bracket is any expression,
evaluated once where the literal is written, and the key holds its value.
Either step may miss, so the literal is a `MaybeKey`; steps continue past
it.

```vilan
import std::hash_map::HashMap;

struct Row { name: str, note: Option<str> }
struct Doc { rows: List<Row>, scores: HashMap<str, i32>, grid: [i32; 4] }

fun main() {
	mut scores: HashMap<str, i32> = HashMap::new();
	scores.insert("ada", 3);
	mut d = Doc { rows = [Row { name = "a", note = Some("n") }], scores, grid = [1, 2, 3, 4] };
	mut at: usize = 0;
	let first = Doc.rows[at].name;       // holds 0
	at = 5;
	print(first.get(&d));                 // Some("a")
	print(Doc.rows[at].name.get(&d));     // None: past the end
	print(Doc.rows[0].note::Some.get(&d)); // Some("n")
	print(Doc.scores["ada"].change(&mut d, |s| {
		s += 1;
	}));                                   // true
	print(Doc.scores["bo"].put(&mut d, 9)); // false: nothing is inserted
	print(Doc.grid[3].put(&mut d, 40));     // true
	print(d.scores.len());                 // 1
	print(Doc.scores["ada"].name());       // scores["ada"]
}
```

- **A position, never an item.** `Doc.tags[2]` names whatever sits at 2. It
  misses past the end. A row that follows its item across an insert is the
  lens's slot, a different thing.
- **An entry by its key's hash.** The step holds `key.hash()`, the map's own
  lookup, so a struct key with a hand-written `Hashable` reaches the entry
  any key hashing the same does. It misses where the map holds no such key.
- **Nothing is created.** `put` past the end pushes nothing, `put` under an
  absent key inserts nothing, and a miss never panics (unlike `list[i]`). An
  inserting step is not part of this stage.
- **Only in a literal's path.** `d.tags[1]` on a VALUE is the ordinary
  subscript. On a key HELD in a value, the step is a method: `k.at(i)` where
  the key's field is a `List` or a fixed array, `k.entry(key)` where it is a
  `HashMap`, on a `Key` or a `MaybeKey`, for generic code:

```vilan
import std::hash_map::HashMap;

struct Doc { tags: List<str>, scores: HashMap<str, i32> }

fun nth<S>(key: Key<S, List<str>>, at: usize, subject: &S): Option<str> {
	key.at(at).get(subject)
}

fun main() {
	let d = Doc { tags = ["a", "b"], scores = HashMap::new() };
	print(nth(Doc.tags, 1, &d));                              // Some("b")
	print(Doc.tags.at(1) == Doc.tags[1]);                     // true
	print(Doc.scores.entry("ada") == Doc.scores["ada"]);      // true
}
```

**Identity.** A position step is its index, an entry step its key's `Hash`;
a position and an entry are never the same step. `Doc.tags[1]` and
`Doc.tags[2]` are disjoint places, and `Doc.rows[1].name` starts with
`Doc.rows[1]` and with `Doc.rows`. `name()` spells a position as written,
`tags[2]`, and an entry by its key's `Hash` as JSON text, `scores["ada"]`,
`by_n[7]` (a struct key's canonical text is quoted, `by_id["[1]"]`), since
the key itself is not kept. `Debug` writes the whole key, `Doc.rows[0].name`.
A value step's `KeyStep` has `owner()` and `name()` empty, `index()` the
position (`0` for an entry), `position()` `None`, and `may_miss()` true.

**Refusals**, each saying the rule and the fix: a position that is no
`usize` (with the conversion), an entry key of another type than the map's,
an array position the type proves out of range, a value step into anything
but a `List`, a fixed array or a `HashMap` (a `HashSet`, a tuple, a reactive
cell, a struct, a scalar: no library defines steps of its own), a map keyed
by a resource, an entry step under a generic root whose map key is the
root's parameter (step with `.entry(key)` where the type is known), and `[..]`
on a key held in a value (with `.at(i)` and `.entry(key)`).

**Cost.** A literal holding a value step is no constant: it is built where it
is written, one array of its steps (its constant steps shared) on the JS
backend. A continuation through such a literal calls one emitted accessor per
literal SHAPE with the step values as arguments — `Doc.tags[1].get(&d)` and
`Doc.tags[i].get(&d)` share one — which tests the length, or looks the hash
up in the map's table, before it descends; no key value is read. Natively the
literal's access is one shared allocation holding its two projections, which
capture the position or the hash.

## Keys from run-time data: `AnyKey`

A key from a string, the wire or a URL has no static field type. `AnyKey<S>`
is a path known to name a place of `S`: `parse` reads the text `name()` writes,
`all()` lists the fields, and `typed<F>()` turns it back into the typed key of
its path, which is the key the literal of that path is — it compares equal to
it and reaches the same place, through `s[k]`, `&mut s[k]`, a `[field_syntax]`
door or a store handle. It lives in `std::key::erased`, imported by name:

```vilan
import std::key::erased::AnyKey;

struct Meta { owner: str, stars: i32 }
struct Task { title: str, meta: Meta, tags: List<str> }

fun main() {
	mut task = Task { title = "a", meta = Meta { owner = "ada", stars = 1 }, tags = ["x", "y"] };
	let key = AnyKey<Task>::parse("meta.owner").unwrap();
	match key.typed<str>() {
		Some(let owner) => task[owner] = "bo",
		None => {},
	}
	print(task.meta.owner);                                      // bo
	print(key.typed<i32>() is None);                             // true: not an `i32`
	print(AnyKey<Task>::parse("meta.nobody") is None);           // true
	for field in AnyKey<Task>::all() {
		print(field.name());                                     // title, meta, tags
	}
	let tag = AnyKey<Task>::parse("tags[1]").unwrap().maybe_typed<str>().unwrap();
	print(tag.get(&task));                                       // Some("y")
	print(tag == Task.tags[1]);                                  // true
}
```

- **What `parse` reads.** Exactly the spellings `name()` writes: fields joined
  with `.`, `::Variant` (with `.slot` for a payload of more than one slot),
  `[2]` for a position, and `["ada"]` for an entry — the JSON text of the
  entry's key `Hash`, which is what the step holds and what the map is looked up
  by. So an entry under a struct key (`by_id["[1,\"x\"]"]`) reads back too, as
  the same step. Any other text is `None`, including a place under another
  spelling (`tags[02]`, `by_n[7.0]`), so `AnyKey<S>::parse(text)` answers a key
  whose `name()` is `text`.
- **What it refuses.** A name that is no field, a variant with no payload or a
  slot past the payload, a position past a fixed array's length, an `[internal]`
  std field, any step into a resource, an external type or a tuple, an entry of
  a kind the map's key type never makes (a number under a `str` map; a type the
  program declares may hash to any kind, so its map takes each), and the entry
  `null`: a `NaN` and an infinite float key both spell it, so it names no one
  entry.
- **Partial paths.** `typed<F>()` answers only for a TOTAL path (field steps);
  `maybe_typed<F>()` answers for any path ending at an `F`, a total one
  included.
- **Generic code.** `AnyKey<T>` and `typed<F>` read the root and field types at
  each instance, on both backends.

## Keys on the wire and in stored data

With `std::key::erased` imported, `Key<S, F>`, `MaybeKey<S, F>` and `AnyKey<S>`
are `Wire` and `Json`. On the WIRE a key goes by its steps' positions: a list of
steps, each a list led by its kind — `[0, field]`, `[1, variant, slot]`,
`[2, position]`, `[3, "hash as JSON"]` — and no owner or name rides, so
`Task.meta.owner` is `[[0,1],[0,0]]` in JSON. A decode is untrusted input: every
step is checked against `S`, a `Key<S, F>` must be total and end at an `F`, a
`MaybeKey<S, F>` must end at an `F`, and anything else is a decode error, never a
key to another place. A position rides the wire's `i32` lane: one at or past
2^31 - 1 (which no list holds) is written as `-1` and fails its decode, where
wrapping would have named another position. The positions mean the same thing at both ends because
the contract hash covers each struct's fields in order with their types.

In STORED DATA — a JSON file, a database row, a URL — a key is its `name()`, and
reading it back is `parse` (then `typed`), so a renamed field fails loudly rather
than reaching another one:

```vilan
import std::json::{ FromJson, Json, decode_json, encode_json };
import std::key::erased::AnyKey;

struct Meta { owner: str }
struct Task { title: str, meta: Meta }

[derive(Json)]
struct View { sort: Key<Task, str> }

fun main() {
	print(encode_json(Task.meta.owner));                         // [[0,1],[0,0]]
	let back: Key<Task, str> = decode_json("[[0,1],[0,0]]").unwrap();
	print(back == Task.meta.owner);                              // true
	let wrong: Result<Key<Task, str>, str> = decode_json("[[0,1]]");
	print(wrong is Err(_));                                      // true: a `Meta`, not a `str`
	print(View { sort = Task.title }.to_json());                 // {"sort":"title"}
	print(View::from_json("{\"sort\":\"nobody\"}") is Err(_));  // true
}
```

A program that puts a key on the wire without importing the module is told the
one line it needs: `import std::key::erased;`.

**Cost.** Nothing for a program that does not import `std::key::erased`: the
module loads only where it is imported. Where it is, each root type a program
reads keys of from run-time data gets one table of its places (a constant on
JS); natively the key `typed` answers carries an access that walks that table
(one shared allocation per key), so a read through it costs a few dynamic steps
where a literal's is the field access itself.

## A struct's fields as a family: `Key::fields<S>()`

`Key::fields<S>()` is the tuple of the struct `S`'s keys, one per field in
declaration order: `Key::fields<Task>()` is `(Task.title, Task.done,
Task.meta)`, of type `(Key<Task, str>, Key<Task, bool>, Key<Task, Meta>)`.
Each element IS the literal of its field — it compares equal to it and reaches
the same place through `s[k]`, `&mut s[k]`, a `[field_syntax]` door or a store
handle. Nothing is imported and nothing is declared for it: the compiler
answers the call, so a program that never writes it pays nothing.

Generic code walks a family it is HANDED. The family's type is a mapped tuple
of keys over the pack of field types, `(U in T: Key<S, U>)`, and the pack's
element bound is the per-field bound; a `for` over it checks its body once,
with `key` a `Key<S, U>`:

```vilan
import std::compare::PartialEq;
import std::debug::Debug;

[derive(PartialEq)]
struct Meta { owner: str }
[derive(PartialEq)]
struct Task { title: str, done: bool, meta: Meta }
[derive(PartialEq)]
struct One { only: i32 }
struct Empty {}

[derive(PartialEq, Debug)]
struct Pair<A> { left: A, right: A }

/// Field-wise equality, written once for every struct.
fun fields_equal<S, T: (..: PartialEq)>(a: S, b: S, fields: (U in T: Key<S, U>)): bool {
	for key in fields {
		if a[key] != b[key] {
			ret false;
		}
	}
	true
}

/// A field-wise debug printer.
fun debug_fields<S, T: (..: Debug)>(s: S, fields: (U in T: Key<S, U>)): str {
	mut out = "";
	for key in fields {
		out = out + i"{key.name()}={s[key].debug()};";
	}
	out
}

fun main() {
	let fields = Key::fields<Task>();
	print(fields.0 == Task.title);                                  // true
	let a = Task { title = "a", done = false, meta = Meta { owner = "ada" } };
	mut b = a;
	b[fields.1] = true;
	print(fields_equal(a, b, fields));                               // false
	print(fields_equal(One { only = 1 }, One { only = 1 }, Key::fields<One>())); // true
	print(fields_equal(Empty {}, Empty {}, Key::fields<Empty>()));   // true
	print(debug_fields(Pair { left = 1, right = 2 }, Key::fields<Pair<i32>>())); // left=1;right=2;
}
```

- **Every arity.** An empty struct's family is the empty tuple, and a
  one-field struct's the one-slot tuple; a family parameter bounded `T: (..)`
  takes both. (`std::tuple`'s `Tuple` methods are for arity two or more.)
- **Generic structs** are written with their arguments,
  `Key::fields<Pair<i32>>()`; inside `impl Pair<type A>` the family of
  `Self` (or `Pair<A>`) is `(Key<Pair<A>, A>, Key<Pair<A>, A>)`.
- **A concrete family is read by position** (`fields.0`) or handed to a
  generic function: a `for` over a CONCRETE tuple is refused, as for any tuple.
- **Fields it holds.** Every field a key literal can name: a tuple-typed or a
  closure-typed field, and a recursive struct's. An `[internal]` std field is
  left out outside std, as `S.x` refuses it there; erased in order, the family
  is `AnyKey<S>::all()`.
- **Refused by name:** a type parameter (a generic body cannot type its
  family: take it as a parameter, as above), a trait's `Self` (the same
  steer), an enum, a resource or a struct holding one, an external type, a tuple, `List` and `HashMap`; and
  `Key::fields` used as a value, or called with a value argument or with other
  than one type argument.

**Cost.** None where it is not written. On JS a family is a tuple of the same
hoisted constants its literals are; natively each element is the literal's
field projections. A `for` over a family is emitted per instance, one arm per
position.

## What a key does not reach

A key's FIELD steps reach the fields of structs the program declares; an
`Option` or another enum is stepped into with a variant step, a `List`, a
fixed array or a `HashMap` with a value step. A tuple position, a type
parameter, a host (`external`) type or a resource is refused by name.
