# std::reactive::store reference

The fine-grained version of a type, generated from its shape. A
`SignalCell<User>` wakes every reader on every write — a new city reruns the
binding that shows the user's name. A **store** wakes exactly the readers whose
value changed, and nobody writes a reactive twin of `User` to get that.
Concepts: the [reactive guide](../guide/reactive.md); the traits a store
implements: [std::reactive](reactive.md).

```vilan,fragment
import std::reactive::store::{ Storable, Store, StoreSome, StoreFlag };
```

## At a glance

| Item | Kind | One line |
|---|---|---|
| `[derive(Storable)]` | derive | a struct's or an enum's store surface: its diff, and for a struct the opt-in to field syntax |
| `Store<T>` | struct | a root plus a path: a `Source<T>` and a `Signal<T>`, the root and every handle below it alike |
| `Store::new(value)` | constructor | a root holding `value` |
| `StoreSome<P>` | struct | a handle *through* an `Option` (or an enum variant): a `Source<Option<P>>` plus `patch` |
| `StoreFlag` | struct | a discriminant as a read-only `Source<bool>` (`is_some()`, `is_online()`) |
| `app.user`, `.field(key)` | on a struct handle | the handle on a field (or a path of fields), through the handle's one `[field_syntax]` door |
| `app.nick::Some`, `app.scores["ada"]`, `.reach(key)` | on a handle | the `StoreSome` on a place that may not be there, through the handle's partial door — the handle `.some()`, a variant's handle or `.at(k).some()` makes |
| `[reactive(coarse)]` | field attribute | the field is one slot, compared whole |
| `when_live(handle, body)` | `std::web::ui` | a variant as content: rebuilt only when the variant changes, the payload's `Store<P>` in hand |
| `when_remote_live(handle, body)` | `std::web::remote` | `when_live` for a mirrored store's handle (`RemoteStoreSome<P>`), the payload's `RemoteStore<P>` in hand |
| `.at(key)` | on a `HashMap` field | one key's value as a `Store<Option<V>>` that wakes for that key only |
| `.contains(x)` | on a `HashSet` field | one member's presence as a `Store<bool>` |
| `.by_key(k)` | on a keyed `List` field | one element, found by its `Keyed` key, as a `Store<Option<T>>` |
| `.push(x)`, `.splice(..)`, … | on a `List` field | the `SequenceCell` writes, landed in place |
| `.keys()`, `.map(..)`, `each_by(..)` | on a collection field | the shape's operators, told per-key or per-span ops |

## A store

```vilan
import std::reactive::{ Owner, Signal, Source, run_with_owner };
import std::reactive::store::{ Storable, Store };

[derive(PartialEq, Storable)]
struct Address {
	city: str,
	zip: str,
}

[derive(Storable)]
struct User {
	name: str,
	address: Address,
}

fun main() {
	let user = Store::new(User { name = "Alice", address = Address { city = "Oslo", zip = "0150" } });
	let city: Store<str> = user.address.city;   // a handle, not a value
	let page = Owner::new();
	run_with_owner(page, || {
		user.name.effect(|name| print(i"name: {name}"));
		city.effect(|now| print(i"city: {now}"));
	});
	city.set("Bergen");                           // prints "city: Bergen" — and not the name
	print(user.address.zip.get());                // 0150
	page.dispose();
}
```

`Store::new(value)` makes a ROOT and hands back the handle to it. Every field
of a derived struct is reached the way the value spells it: `user.address.city`
is a `Store<str>`, another handle cut from its parent. A handle below the root
reads, writes, subscribes and reaches further exactly as the root does, so there
is one type for both.

The value lives in the root, in place. `get()` copies out only the value at the
handle's path — a read of `city` copies the city, never the whole user — and
`set(v)` assigns in place through the root.

**Field syntax.** Each handle type has one door, the `[field_syntax]` method
`field`, which takes a [key](key.md): `user.address` is `user.field(User.address)`,
and `user.address.city` is `user.field(User.address).field(Address.city)`. A
PATH key reaches the same handle in one call — `user.field(User.address.city)` is
the same slot, wakes the same subscribers and reads the same place as the chain:

```vilan
import std::reactive::{ Signal, Source };
import std::reactive::store::{ Storable, Store };

[derive(Storable)]
struct Address {
	city: str,
}

[derive(Storable)]
struct User {
	name: str,
	address: Address,
}

fun main() {
	let user = Store::new(User { name = "Alice", address = Address { city = "Oslo" } });
	user.address.city.set("Bergen");
	print(user.field(User.address.city).get());      // Bergen: the same handle
	print(user.address.city.identity() == user.field(User.address.city).identity());   // true
}
```

A field read is a handle, so it is written through, never over:
`user.name = "Bob"` is refused with the `.set(..)` that writes it. A field is
not a method, so `user.name()` is refused with the field syntax that reads it
(v0.56 and earlier generated one projection METHOD per field; `vilan check --fix`
rewrites every such call). A struct that does not derive `Storable` is a leaf of
the store, read and written whole: `app.settings.theme` through a non-deriving
`Settings` is refused with the derive that opens it.

The handle's own members win: a field named like one — `get`, `set`, `derive`,
`patch`, … — is reached by the written call, `request.field(Request.get)`, and
the plain `request.get` is refused with both spellings. The handle's own fields
are std's `[internal]` machinery and are not members outside std, so a field of
`T` named `path` or `root` reads `T`'s field. The door is the same one a library
handle opens (std::key §"Field syntax on a handle"): the compiler knows no store
type by name.

A handle is data: copying it allocates nothing, a step below it allocates one
step of its path (a path key one per field), and it has no owner. It is a `Source<T>`, so every pipe, effect
and binding takes one (`city.derive(..)`, `<p>{city}</p>`), and a `Signal<T>`,
so anything that writes a signal writes it (`set_with`, `optimistic`,
`bind_value`). Every handle to one path of one store has one `identity()`, so
a body that `track()`s a handle on every run keeps one edge on it.

## What a write wakes

> A write wakes exactly the live slots whose value changed.

A **slot** is one path's subscriber list. It is made by the first subscription
at its path, counts its subscriptions, and goes with the last one, taking every
level of the tree it leaves empty. A read allocates nothing.

- **A whole-value write** (`user.set(next)`) compares old against new, but only
  where a slot is live — or where a whole-value slot above needs to know whether
  anything changed. A write into a store nobody watches compares nothing.
- **A handle write** (`city.set("Bergen")`) diffs only the handle's own value,
  then wakes the whole-value slots of its ancestors — `address`, then `user` —
  if it changed. Siblings are never looked at: the path is static. This is the
  fast path; a whole write is the compat path, for a fetch result or a snapshot
  arriving at a boundary.
- **A write of the value already held wakes nothing.** Unlike
  `SignalCell::set`, which never compares, a store write always does: that is
  the layer's whole job.
- **`notify()`** wakes the handle's slot and its ancestors' without comparing —
  the escape hatch for a change the store cannot see.

The wakes go through one turn, so an observer of two changed fields — a
`combine`, a tracked `derive` reading both — runs once, after the write has
fully landed.

## [derive(Storable)]

The derive is the opt-in, and it is also the boundary: vilan has no private
fields, so a struct's store reads its fields one by one only if its author
derived `Storable`. Per struct the derive writes the diff, one line per field,
and `StoreFields`, the marker the handles' door is bounded by; the handles' field
reads are the door's, one generic method per handle type, so the derive writes
nothing per field on the handles. Every other type is a **leaf**: one slot holding
the whole value, compared with `==` when it has `PartialEq`, and counted as
changed on every write that covers it when it has not (a closure, an opaque
handle). `Option` needs no derive (see below).

A field named like a member of the handle is reached through the door by name:

```vilan
import std::reactive::{ Signal, Source };
import std::reactive::store::{ Storable, Store };

[derive(Storable)]
struct Request {
	get: str,
}

fun main() {
	let request = Store::new(Request { get = "/" });
	request.field(Request.get).set("/index");
	print(request.field(Request.get).get());
}
```

`[reactive(name = "..")]` renamed a field's projection until v0.56; there are no
projections to rename, and the derive refuses it on a struct field with the
written call that replaces it.

`[reactive(coarse)]` makes a field ONE slot, compared whole with `==`, even when
its type derives `Storable` — an `Address` that is always edited as a whole:

```vilan,fragment
[derive(Storable)]
struct User {
	name: str,
	[reactive(coarse)]
	address: Address,     // one comparison per covering write, not one per field
}
```

## Through an Option

`Option` is structural: a handle on an `Option` reaches through its `Some`.

```vilan
import std::reactive::{ Signal, Source };
import std::reactive::store::{ Storable, Store, StoreSome };

[derive(Storable)]
struct Profile {
	nick: Option<str>,
}

fun main() {
	let profile = Store::new(Profile { nick = None });
	let nick: StoreSome<str> = profile.nick.some();
	print(nick.patch("al"));                 // false: the option is None, nothing lands
	profile.nick.set(Some("ally"));
	print(nick.patch("al"));                 // true
	print(nick.get().unwrap_or("-"));        // al
	print(profile.nick.is_some().get());   // true
}
```

`some()` is a `StoreSome<P>`: a `Source<Option<P>>` that reads `None` while the
option is `None`, and `patch(value)`, which writes only while it is `Some` and
answers whether it landed. It is not a `Signal` — `set(None)` would mean
nothing there. Making the option `None` (or `Some`) is a write to the option's
own handle. A subscription through the `Some` survives a write that only
changes what the payload holds. `is_some()` is a `StoreFlag`, the
discriminant: it wakes when the option comes or goes, and never on a write
inside it.

## Through a partial key

Each handle type also has a PARTIAL door, `reach`, which takes a
[`MaybeKey`](keys.md), and field syntax reads on through it past a variant
step or a map's entry: the member and the step are one key.

```vilan
import std::hash_map::HashMap;
import std::reactive::{ Signal, Source };
import std::reactive::store::{ Storable, Store, StoreSome };

[derive(PartialEq, Storable)]
struct Device {
	label: str,
}

[derive(PartialEq, Storable)]
enum Presence {
	Offline,
	Online(Device),
	Away(str, i32),
}

[derive(Storable)]
struct Profile {
	nick: Option<str>,
	presence: Presence,
	scores: HashMap<str, i32>,
}

fun main() {
	let profile = Store::new(Profile {
		nick = Some("al"),
		presence = Presence::Away("lunch", 30),
		scores = HashMap::new(),
	});
	let nick: StoreSome<str> = profile.nick::Some;            // profile.reach(Profile.nick::Some)
	print(nick.identity() == profile.nick.some().identity());  // true: one handle
	print(profile.presence::Away.1.get());                     // Some(30): one slot of the payload
	print(profile.presence::Online.label.patch("phone"));      // false: not online
	print(profile.scores["ada"].patch(3));                     // false: no such entry, none made
	profile.scores.insert("ada", 1);
	print(profile.scores["ada"].patch(3));                     // true
	let key = Profile.nick::Some;
	print(profile.reach(key).get().unwrap_or("-"));            // al: a held key, the written call
}
```

The handle is a `StoreSome`, and it is the handle the old steps make, at the
same node: `profile.nick::Some` is `profile.nick.some()`, `presence::Online` is
`presence.online()`, `scores["ada"]` is `scores.at("ada").some()` — one
identity, one slot, and a write through either wakes a watcher on the other
once. Its read and write go through the key's own place, in place. Reaching
one slot of a payload of several (`presence::Away.1`) is new: the slot is its
own node, so a write to it wakes its watchers and the payload's, not the
other slot's.

- **It never creates a place.** `patch` through a variant that is not live, or
  an entry the map does not hold, lands nothing and answers `false`; inserting
  a key is `at(key).set(Some(v))` (or `insert`), which a partial key never does.
- **A list's position is refused.** A store has no node for a position — it
  shifts under a splice — so `profile.tags[2]` is refused where it is written
  (the door is bounded by `StoreThrough`, which a `List` and a fixed array do not
  implement); a keyed list's element is `.by_key(key)`. A position in a key HELD
  in a value reaches `reach` at run time, which panics by name.
- **On a remote handle** `reach` takes field and variant steps, and the wire is
  byte-identical to the old steps' (the same paths, frame for frame). A map's
  entry on the wire is a demand boundary made from the key's value, which a key
  holds only as its hash, so `remote.scores["ada"]` is refused
  (`RemoteThrough`); write `remote.scores.at("ada").some()`.

## Enums

A derived enum's store diffs its discriminant first, then the live variant's
payload. Per variant the derive writes `is_<variant>()`, the discriminant as a
`StoreFlag`, and per variant WITH a payload a handle through it, named after the
variant in snake case (`Online(Device)` gives `online()`, a `StoreSome<Device>`;
`Away(str, i32)` gives `away()`, a `StoreSome<(str, i32)>`):

```vilan
import std::reactive::{ Owner, Signal, Source, run_with_owner };
import std::reactive::store::{ Storable, Store, StoreSome };

[derive(PartialEq, Storable)]
struct Device {
	name: str,
	since: i32,
}

[derive(PartialEq, Storable)]
enum Presence {
	Offline,
	Online(Device),
}

fun main() {
	let presence = Store::new(Presence::Online(Device { name = "laptop", since = 1 }));
	let name: StoreSome<str> = presence.online().name;
	let page = Owner::new();
	run_with_owner(page, || {
		presence.is_online().effect(|live| print(i"online: {live}"));
	});
	print(name.patch("phone"));                  // true — and `is_online` does not wake
	presence.set(Presence::Offline);             // online: false
	print(name.patch("ghost"));                  // false: the variant is not live
	print(name.get().unwrap_or("-"));            // -
	page.dispose();
}
```

- **A same-variant write patches the payload.** `Online(d1)` to `Online(d2)`
  with only `since` changed wakes `since` and the enum's own slot — not `name`,
  not the discriminant. Subscriptions into the payload survive, because slots
  hang off the type's paths, not off the value.
- **A different variant** moves every live slot under either payload between
  `Some` and `None`, so all of them wake, and so do the two variants' flags
  (`is_offline()`, `is_online()`). A third variant's flag does not: its answer
  did not change.
- **A handle through a variant writes only while the variant is live**: `patch`
  answers whether it landed. A write cannot choose the variant; switching it is a
  write to the enum's own handle (`presence.set(..)`).

A payload variant's handle also has `live()`, its discriminant as a `StoreFlag`,
and `assume()`, the payload as a `Store<P>` for code that only runs while the
variant is live. `assume()` needs an owner — it stands a keeper on the variant
that goes with the ambient owner, as an `on_cleanup` does — so a call outside
every owner is refused at compile time ("context `owner_scope` is read here,
but this code can be reached without an enclosing `run`"); `when_live` calls it
inside its body's owner, and code of your own wraps it in `run_with_owner` or
`comp`.

### when_live — rebuild only on the variant

`when_some` hands its body a cell of the WHOLE payload, so every binding in the
body reruns on every write to any of its fields. `when_live` follows only the
discriminant, and hands the body the payload's own `Store<P>`:

```vilan,fragment
<aside>{when_live(presence.online(), |device| device_panel(device))}</aside>
```

The body is built under a fresh owner when the variant goes live and disposed
when it goes away; a write inside the payload wakes only the bindings that read
what changed. Should a derivation in the body run in the turn that ends the
variant — a derivation settles before the effect that tears the body down — it
reads the payload as it stood when the variant ended — a message edited and
then deleted shows its edit, never the text the body was built over — and a
write then lands nowhere. The handle keeps nothing on a read: a read below it
lends the payload in place, and the payload is copied once, by the write that
ends the variant, for that fallback — released with the body's owner. On the
server it renders the live payload once.

## Collections

A collection field takes its declared shape — no derive to write:

- a **`HashMap<K, V>`** is a KEYED node. `at(key)` is a `Store<Option<V>>` whose
  slot is that key's alone: a write to key 7 wakes the readers of key 7 and
  nobody else. `at(key).set(None)` removes the key, and `.some()` reaches into
  a present value. `insert(key, value)` and `remove(key)` are the same two
  writes. The step lends the map's slot IN PLACE on both backends
  (`HashMap::peek` / `slot`): a read of one field through
  `at(key).some().title` copies only that field, however large the value it
  sits in, and a write through `at(key)` lands where the value is — no copy out
  and back in.
- a **`HashSet<T>`** likewise: `contains(x)` is a `Store<bool>`, and
  `set(true)`/`set(false)` (or `insert`/`remove`) add and remove `x`.
- a **`List<T>`** is a SEQUENCE node. Every `SequenceCell` write — `push`,
  `prepend`, `insert_at`, `remove_at`, `splice`, `clear`, … — lands in place.
  A list of `Keyed` values reads one element with `by_key(k)`. There is no
  `at(index)`: a position shifts under a splice, and the handle would silently
  change which element it names.

```vilan
import std::reactive::delta::SequenceCell;
import std::hash_map::HashMap;
import std::reactive::{ Owner, Signal, Source, run_with_owner };
import std::reactive::store::{ Storable, Store };

[derive(PartialEq, Storable)]
struct Channel {
	name: str,
	messages: List<i32>,
}

[derive(Storable)]
struct Global {
	channels: HashMap<i32, Channel>,
}

fun main() {
	let global = Store::new(Global { channels = HashMap::new() });
	global.channels.insert(1, Channel { name = "general", messages = [] });
	global.channels.insert(2, Channel { name = "random", messages = [] });
	let page = Owner::new();
	run_with_owner(page, || {
		global.channels.at(1).some().name.effect(|name| print(i"1 is {name.unwrap_or("-")}"));
		global.channels.at(2).effect(|channel| print(i"2 has {channel.map(|held| held.messages.len()).unwrap_or(0)}"));
	});
	global.channels.at(2).some().messages.push(40);   // "2 has 1" — channel 1 does not wake
	let _renamed = global.channels.at(1).some().name.patch("lobby");   // "1 is lobby"
	global.channels.remove(2);                          // "2 has 0"
	page.dispose();
}
```

A whole write of a collection diffs by key — a list by its common prefix and
suffix, as `ListCell::reconcile_to` does — and wakes only the keys whose value
changed. A map is never compared with `==`.

A collection handle is also the shape's FLOW. `global.channels.keys()`,
`.values()`, `log.map(..)`, `each_by(log, ..)` start from it and are told OPS —
a `MapOp` per changed key, a `SetOp` per member, a `SeqOp` per splice (`SetAt`
for an element changed in place) — never handed a copy to diff. A push builds
one row. Each flow keeps its own op log at the collection, recorded only while
the flow is open.

## Over the wire

A store is MIRRORED over a service's socket by path (`std::rpc::mirror`): the
server describes the value at a path below a handle it handed out, and the
client applies what arrives at the same path of its replica. `[derive(Storable)]`
writes what that needs beside the diff — `StoreWire`: describe the value a path
reaches, apply a frame at a path, and read a subscription path off a frame at
the types it walks through. `Option`, `HashMap`, `HashSet` and `List` answer by
their shape, and every other type crosses whole through its `Wire` impl.

What crosses is `Wire`'s own format, call for call, with one exception: a
keyed collection inside a described value — a `HashMap` or a `HashSet` field —
is described EMPTY. Its keys are boundaries of their own, each subscribed and
seeded on its own (`at(k)`, `contains(x)`), so a root that holds a database
never ships it whole.

```vilan
import std::display::Display;
import std::hash::Hashable;
import std::hash_map::HashMap;
import std::json::json_codec;
import std::reactive::store::{ Storable, StoreStep, StoreWire };
import std::wire::{ Frame, Wire };

[derive(Storable, Wire)]
struct Message {
	author: str,
	content: str,
}

[derive(Storable, Wire)]
struct Global {
	motd: str,
	messages: HashMap<u53, Message>,
}

fun described(global: Global, path: List<StoreStep>): str {
	let codec = json_codec();
	let (record, finish) = (codec.writer)();
	mut serializer = record;
	let _reach = global.store_describe_at(&path, 0, &mut serializer, true);
	match finish() {
		Frame::Text(let written) => written,
		Frame::Binary(let _bytes) => "",
	}
}

fun main() {
	mut messages: HashMap<u53, Message> = HashMap::new();
	messages.insert(7, Message { author = "bob", content = "hello" });
	let id: u53 = 7;
	let global = Global { motd = "hi", messages };
	print(described(global, []));                       // {"motd":"hi","messages":[]}
	print(described(global, [StoreStep::Field(1), StoreStep::Key(id.hash())]));
	// {"author":"bob","content":"hello"} — key 7's value, its own boundary
}
```

On the server, a reply into a store opens one channel per store root per
connection and adds a GRANT for the handle's path; the reply carries the
grant's base slot and its seed. The client subscribes the boundaries it
watches under a grant, and each turn's writes reach it as ONE patch: a write
inside a boundary as a `Set` at the writer's own path, a write at or above it as
a fresh `Seed`, an unreachable boundary as `Gone`. A store nobody mirrors
records nothing for the wire.

The client holds a REPLICA of what it was seeded with and reads it through a
read-only face — `RemoteStore<T>`, `RemoteStoreSome<P>` and `RemoteStoreFlag`,
the three handle shapes of a local store, with the same projections (the derive
writes both). A subscription on a face holds its nearest BOUNDARY: the grant's
base, or a map key reached with `at(k)`. The first hold on a key puts that key's
slot on the wire with the turn's one `Subscribe`; the last one takes it off, and
the key leaves the replica (the server answers the release with the slot's
`Gone`, after which nothing names it). A frame lands in the replica as an ordinary
comparing write, so a client observer wakes only when its own value changed.

A service method returning a store hands the client a `RemoteStoreSome<T>`
minted UNLEASED, as every handle stub is: nothing is asked until something
holds it, the first hold issues the call, and the root reads `None` until its
seed lands — it is a maybe at the client, whatever the server wrote.

```vilan,fragment
[service(BoardClient)]
struct Board {}

impl Board {
	[rpc]
	fun global(self): Store<Global> {
		shared
	}
}

// at the client
let global: RemoteStoreSome<Global> = client.global();
global.messages.at(7).some().content.effect(|content| print(content.unwrap_or("")));
```

A list field crosses by its splices — a push is the one element and a count,
never the list again — and a map's or a set's KEY SET is a boundary of its own:
`keys()` on a remote map or set is a `RemoteStoreKeys<K>`, a `Source<List<K>>`
told its keys when one comes or goes. `each` over it, each row on its own key,
is the map leased as a collection:

```vilan,fragment
<ul>{each(global.channels.keys(), |id| id, |id| {
	<li>{when_remote_live(global.channels.at(id).some(), |channel| <b>{channel.name}</b>)}</li>
})}</ul>
```

A frame's ops land in ONE client turn, so an observer never sees half a patch.

A reconnect keeps the replica. While the socket is down every handle holds its
last value; the replay asks each held root's method again, once, re-subscribes
every boundary still held in one `Subscribe`, and lands the re-seeds as
comparing writes — only what changed while the connection was down wakes.

A handle through a variant or a key is a transient, as a `RemoteSource` is: its
value is `None` both before its boundary's seed lands and after the server says
there is nothing there, and `states()` tells the two apart — `Pending`, then
`Ready(value)` or `Absent`; `Refreshing(value)` while a fresher value is owed
(a re-mint, a re-subscribe); `Failed(error, last)` when the minting call failed
(`TransientSource<P, RpcError>`). A boundary's value as content is
`std::web::remote::when_remote_live` — `when_live`'s twin for a remote handle,
whose body gets the payload's `RemoteStore<P>`, its fields plain and seeded:

```vilan,fragment
import std::web::remote::when_remote_live;

<li>{when_remote_live(global.messages.at(id).some(), |message| <span>{message.content}</span>)}</li>
```

## What it costs

- **A derive line per type**, and a knob per coarse field.
- **A handle is four fields** — the root's slot tree, its path, and an in-place
  read and write — and it allocates nothing until something subscribes.
- **A whole write costs one comparison per live slot.** A handle write costs
  the comparisons under the handle.
- **A field read is one call of the handle's door**: `user.address.city` is
  `user.field(User.address).field(Address.city)`, each step one path node and
  two closures over the key's place (natively the key's two accessors; on JS
  its field position, resolved once per handle). A path key is one call that
  makes one path node per field.
- **A write through a variant lands in place** for a single payload and an
  `Option`'s `Some` (a `match &mut` capture is a writable view); a variant
  with several payloads copies its tuple out and back. A write under a map key
  copies that key's value out and back: a map lends no value in place.
- **A `by_key` read scans the list** for the first element under its key.

On the native backend a store builds, wakes and is observed as it does on JS.
