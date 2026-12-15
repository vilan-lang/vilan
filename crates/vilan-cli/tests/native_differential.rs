//! The native backend's exit test (tracker F1, slice S1a; `native-apps.md`
//! §5-S1): every program the Rust emitter ACCEPTS prints, as a native binary,
//! byte-identical stdout to the same program compiled by the JS backend.
//!
//! # Why this is the right gate
//!
//! It needs no new oracle. `ssr_differential` proves a second `std::web::ui`
//! implementation by compiling one program two ways and comparing bytes; this
//! is the same shape applied to a BACKEND rather than to a platform, and the
//! corpus it runs over is the one the whole project already trusts to say what
//! a program means (`vilan/test/`, whose rule is that a program terminates and
//! its output is its claim).
//!
//! # The three verdicts, and why a REFUSAL is one of them
//!
//! S1a's emitter is a first cut. Over the corpus, a program lands in exactly
//! one of three places:
//!
//! * **refused** — the emitter names a construct it does not reach (a generic
//!   function, a module-level binding, `async`, a host binding) and answers an
//!   error. Recorded, not failed: naming the gap is what turns it into S1b's
//!   work list, and [`the_refusals_are_named_and_counted`] prints the census.
//! * **identical** — compiled both ways, same bytes. The claim.
//! * **anything else** — a program the emitter accepted and then got wrong, or
//!   emitted Rust that rustc will not build. **That is a failure**, and it is
//!   the only thing this file lets through as one. A backend that quietly
//!   prints a different number is worse than a backend that refuses.
//!
//! # Cost
//!
//! rustc is ~1 s per program even in debug, so the default suite runs a handful
//! and `VILAN_NATIVE_DIFFERENTIAL=1` runs the whole corpus (the seal does). The
//! `vilan-rt` build is shared through one `CARGO_TARGET_DIR` under
//! `CARGO_TARGET_TMPDIR`, so the runtime compiles ONCE for the whole sweep
//! rather than once per program.
//!
//! # No assertion in this suite reads a clock (N116)
//!
//! Nothing here times anything, and that is deliberate — but a probe program
//! that SLEEPS is the same mistake wearing a different hat. The comparison is
//! over bytes, and if the ordering of those bytes depends on two deadlines
//! that a busy box can let expire together, the pin measures the box.
//!
//! So a probe whose claim is an ORDER states it with a gap no scheduling stall
//! on this machine closes: **the later deadline is at least ten times the
//! earlier one and at least 200 ms in absolute terms**, so the runtime has to
//! reach its timer phase at least that late before the two can tie. Where the
//! order is not the claim, a probe does not sleep at all. The alternative — a
//! virtual clock injected into `vilan-rt`'s deadline list — cannot reach here:
//! this suite compares two REAL processes, one of them `node`, and node's
//! clock is not ours to move.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../vilan-core/tests/stdin_fixture/mod.rs"]
mod stdin_fixture;
#[path = "../../vilan-core/tests/test_pool/mod.rs"]
mod test_pool;

const B473_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "trait Base<T> {\n",
    "\tfun name(self, value: T): str {\n",
    "\t\t\"the default\"\n",
    "\t}\n",
    "}\n",
    "\n",
    "trait Sub<T> with Base<T> {\n",
    "\tfun tag(self): i32;\n",
    "}\n",
    "\n",
    "trait Deeper with Sub<i32> {}\n",
    "\n",
    "struct Mine {}\n",
    "\n",
    "impl Mine with Sub<i32> {\n",
    "\tfun tag(self): i32 {\n",
    "\t\t7\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Mine with Base<i32> {\n",
    "\tfun name(self, value: i32): str {\n",
    "\t\ti\"the override {value}\"\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Mine with Deeper {}\n",
    "\n",
    "struct Plain {}\n",
    "\n",
    "impl Plain with Base<i32> {}\n",
    "\n",
    "impl Plain with Sub<i32> {\n",
    "\tfun tag(self): i32 {\n",
    "\t\t8\n",
    "\t}\n",
    "}\n",
    "\n",
    "trait Walk {\n",
    "\tfun next(&mut self): Option<i32> {\n",
    "\t\tNone\n",
    "\t}\n",
    "}\n",
    "\n",
    "trait SubWalk with Walk {}\n",
    "\n",
    "struct Count { n: i32 }\n",
    "\n",
    "impl Count with Walk {\n",
    "\tfun next(&mut self): Option<i32> {\n",
    "\t\tif self.n >= 3 {\n",
    "\t\t\tret None;\n",
    "\t\t}\n",
    "\t\tself.n += 1;\n",
    "\t\tSome(self.n)\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Count with SubWalk {}\n",
    "\n",
    "fun through_sub<S: Sub<i32>>(value: S): str {\n",
    "\tvalue.name(1)\n",
    "}\n",
    "\n",
    "fun through_deeper<S: Deeper>(value: S): str {\n",
    "\tvalue.name(2)\n",
    "}\n",
    "\n",
    "fun qualified<S: Sub<i32>>(value: S): str {\n",
    "\tSub::name(value, 3)\n",
    "}\n",
    "\n",
    "fun walk<W: SubWalk>(mut walker: W): i32 {\n",
    "\tmut total = 0;\n",
    "\tfor value in walker {\n",
    "\t\ttotal += value;\n",
    "\t}\n",
    "\ttotal\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(through_sub(Mine {}));\n",
    "\tprint(through_deeper(Mine {}));\n",
    "\tprint(qualified(Mine {}));\n",
    "\tprint(Sub::name(Mine {}, 4));\n",
    "\tprint(through_sub(Plain {}));\n",
    "\tprint(walk(Count { n = 0 }));\n",
    "}\n",
);

/// B532's program, `inference::dyn_objects`' `B532_PROGRAM`: objects over
/// SUB-traits of a trait implemented at two instantiations.
/// B489 + opaque-returns.md find 2: a bare-trait return's arguments reach the
/// body, and a generic one instantiated twice returns each instantiation's type.
const B489_PROBE: &str = concat!(
    "import std::reactive::{ Source, SignalCell };\n",
    "import std::option::Option::{ self, None, Some };\n",
    "\n",
    "fun nothing(): Source<Option<i32>> { SignalCell::new(None) }\n",
    "\n",
    "fun chosen(flag: bool): Source<Option<str>> {\n",
    "    if flag { SignalCell::new(None) } else { SignalCell::new(Some(\"x\")) }\n",
    "}\n",
    "\n",
    "fun wrap<T>(value: T): Source<T> { SignalCell::new(value) }\n",
    "\n",
    "fun main() {\n",
    "    print(nothing().get().is_none());\n",
    "    print(chosen(false).get().is_none());\n",
    "    print(wrap(1).get());\n",
    "    print(wrap(\"s\").get());\n",
    "}\n",
);

const B539_PROBE: &str = concat!(
    "import std::reactive::{ Source, SignalCell };\n",
    "import std::option::Option::{ self, None, Some };\n",
    "\n",
    "fun main() {\n",
    "    let a: Source<Option<i32>> = SignalCell::new(None);\n",
    "    print(a.get().is_none());\n",
    "    let b: Source<List<str>> = SignalCell::new([]);\n",
    "    print(b.get().len());\n",
    "    let flag = false;\n",
    "    let c: Source<Option<str>> = if flag { SignalCell::new(None) } else { SignalCell::new(Some(\"x\")) };\n",
    "    print(c.get().is_none());\n",
    "}\n",
);

const B540_PROBE: &str = concat!(
    "import std::option::Option::{ self, Some, None };\n",
    "\n",
    "enum Maybe<T> {\n",
    "    Nothing,\n",
    "    Just(T),\n",
    "}\n",
    "\n",
    "impl Maybe<type T> {\n",
    "    fun empty(self): bool {\n",
    "        match self {\n",
    "            Maybe::Nothing => true,\n",
    "            Maybe::Just(_) => false,\n",
    "        }\n",
    "    }\n",
    "}\n",
    "\n",
    "fun last<T>(items: List<T>): Maybe<T> {\n",
    "    mut found = Maybe::Nothing;\n",
    "    for item in items {\n",
    "        found = Maybe::Just(item);\n",
    "    }\n",
    "    found\n",
    "}\n",
    "\n",
    "fun first<T>(items: List<T>): Maybe<T> {\n",
    "    mut found = Maybe::Nothing;\n",
    "    for item in items {\n",
    "        if found.empty() {\n",
    "            found = Maybe::Just(item);\n",
    "        }\n",
    "    }\n",
    "    found\n",
    "}\n",
    "\n",
    "fun first_some<T>(items: List<T>): Option<T> {\n",
    "    mut found = None;\n",
    "    for item in items {\n",
    "        if found.is_none() {\n",
    "            found = Some(item);\n",
    "        }\n",
    "    }\n",
    "    found\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "    let l = last([\"x\", \"y\"]);\n",
    "    match l {\n",
    "        Maybe::Just(let v) => print(v),\n",
    "        Maybe::Nothing => print(\"none\"),\n",
    "    }\n",
    "    let f = first([4, 5]);\n",
    "    print(f.empty());\n",
    "    print(first_some([6, 7]).unwrap());\n",
    "}\n",
);

const B532_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "trait Shape<T> {\n",
    "    fun area(self): T;\n",
    "}\n",
    "\n",
    "trait Named<T> with Shape<T> {}\n",
    "\n",
    "trait Titled<T> with Named<T> {}\n",
    "\n",
    "trait Big with Shape<str> {}\n",
    "\n",
    "struct Square {\n",
    "    side: i32,\n",
    "}\n",
    "\n",
    "impl Square with Shape<i32> {\n",
    "    fun area(self): i32 {\n",
    "        self.side * self.side\n",
    "    }\n",
    "}\n",
    "\n",
    "impl Square with Shape<str> {\n",
    "    fun area(self): str {\n",
    "        \"big\"\n",
    "    }\n",
    "}\n",
    "\n",
    "impl Square with Named<str> {}\n",
    "\n",
    "impl Square with Named<i32> {}\n",
    "\n",
    "impl Square with Titled<str> {}\n",
    "\n",
    "impl Square with Big {}\n",
    "\n",
    "fun through_bound<S: Named<str>>(shape: S): str {\n",
    "    shape.area()\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "    let titled: dyn Named<str> = Square { side = 2 };\n",
    "    print(titled.area());\n",
    "    let counted: dyn Named<i32> = Square { side = 3 };\n",
    "    print(counted.area());\n",
    "    let deeper: dyn Titled<str> = Square { side = 4 };\n",
    "    print(deeper.area());\n",
    "    let big: dyn Big = Square { side = 5 };\n",
    "    print(big.area());\n",
    "    print(through_bound(Square { side = 6 }));\n",
    "}\n",
);

const B502_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "trait Shape<T> {\n",
    "\tfun area(self): T;\n",
    "}\n",
    "\n",
    "struct Square {\n",
    "\tside: i32,\n",
    "}\n",
    "\n",
    "impl Square with Shape<i32> {\n",
    "\tfun area(self): i32 {\n",
    "\t\tself.side * self.side\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Square with Shape<str> {\n",
    "\tfun area(self): str {\n",
    "\t\t\"big\"\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun measure<T, S: Shape<T>>(shape: S): T {\n",
    "\tshape.area()\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet named: dyn Shape<str> = Square { side = 4 };\n",
    "\tlet counted: dyn Shape<i32> = Square { side = 5 };\n",
    "\tprint(measure(named));\n",
    "\tprint(measure(counted));\n",
    "\tlet again: dyn Shape<str> = Square { side = 1 };\n",
    "\tprint(measure(again));\n",
    "\tlet shapes: List<dyn Shape<i32>> = [Square { side = 3 }];\n",
    "\tfor shape in shapes {\n",
    "\t\tprint(measure(shape));\n",
    "\t}\n",
    "}\n",
);

const B510_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "trait Obs<T> {\n",
    "\tfun start(own self): T;\n",
    "\tfun observe(own self, observer: |T| void) {\n",
    "\t\tobserve_flow(self, |value| observer(value), true)\n",
    "\t}\n",
    "\tfun first(own self): T {\n",
    "\t\tfirst_of(self)\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun observe_flow<U, F: Obs<U>>(own flow: F, observer: |U| void, immediately: bool) {\n",
    "\tlet value = flow.start();\n",
    "\tif immediately {\n",
    "\t\tobserver(value);\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun first_of<U, F: Obs<U>>(own flow: F): U {\n",
    "\tflow.start()\n",
    "}\n",
    "\n",
    "trait Wrap<T> with Obs<T> {\n",
    "\tfun wrapped(own self): T {\n",
    "\t\tthrough_sub(self)\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun through_sub<U, W: Wrap<U>>(own wrap: W): U {\n",
    "\twrap.start()\n",
    "}\n",
    "\n",
    "struct Thing {\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "impl Thing with Obs<i32> {\n",
    "\tfun start(own self): i32 {\n",
    "\t\tself.n\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Thing with Wrap<i32> {}\n",
    "\n",
    "struct Word {\n",
    "\ts: str,\n",
    "}\n",
    "\n",
    "impl Word with Obs<str> {\n",
    "\tfun start(own self): str {\n",
    "\t\tself.s\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tThing { n = 5 }.observe(|n| print(n + 1));\n",
    "\tWord { s = \"w\" }.observe(|s| print(s));\n",
    "\tprint(Thing { n = 6 }.first());\n",
    "\tprint(Word { s = \"v\" }.first());\n",
    "\tprint(Thing { n = 7 }.wrapped());\n",
    "}\n",
);

const B498_PROBE: &str = concat!(
    "import std::default::Default;\n",
    "import std::reactive::delta::IntoFlow;\n",
    "import std::io::print;\n",
    "\n",
    "trait Fresh<T> {\n",
    "\tfun fresh(self): T;\n",
    "}\n",
    "\n",
    "struct Stage<S, R> {\n",
    "\ts: S,\n",
    "\tr: R,\n",
    "}\n",
    "\n",
    "impl Stage<type S, type R: IntoFlow<type N: Default>> with Fresh<N> {\n",
    "\tfun fresh(self): N {\n",
    "\t\tN::default()\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun through<F: Fresh<T>, T>(f: F): T {\n",
    "\tf.fresh()\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(Stage { s = \"x\", r = 1 }.fresh());\n",
    "\tprint(through(Stage { s = \"x\", r = \"y\" }) == \"\");\n",
    "\tprint(through(Stage { s = 1, r = 5 }) + 1);\n",
    "\tprint(Fresh::fresh(Stage { s = 1, r = true }));\n",
    "}\n",
);

const B514_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct P {\n",
    "\tx: i32,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet n = 4;\n",
    "\tlet m = 5;\n",
    "\tprint(*if n < m { &n } else { &m });\n",
    "\tlet s = \"a\";\n",
    "\tlet t = \"b\";\n",
    "\tprint(*if n > m { &s } else { &t });\n",
    "\tlet picked = *if n < m { &n } else { &m };\n",
    "\tprint(picked + 1);\n",
    "\tprint(*match n {\n",
    "\t\t4 => &m,\n",
    "\t\t_ => &n,\n",
    "\t});\n",
    "\tprint(*if n > m { &n } else if n == 4 { &m } else { &n });\n",
    "\tlet flag = n < m;\n",
    "\tprint(*if flag { &true } else { &false });\n",
    "\tlet p = P { x = 1 };\n",
    "\tlet q = P { x = 2 };\n",
    "\tlet r = *if n < m { &q } else { &p };\n",
    "\tprint(r.x);\n",
    "}\n",
);

const B511_PROBE: &str = concat!(
    "import std::compare::PartialEq;\n",
    "import std::io::print;\n",
    "\n",
    "trait Same {\n",
    "\tfun same(&self, other: &Self): bool;\n",
    "\tfun differs(&self, other: &Self): bool {\n",
    "\t\t!self.same(other)\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl type T: PartialEq with Same {\n",
    "\tfun same(&self, other: &T): bool {\n",
    "\t\t*self == *other\n",
    "\t}\n",
    "}\n",
    "\n",
    "trait Swap {\n",
    "\tfun swapped(self): Self;\n",
    "}\n",
    "\n",
    "impl (type A, type B) with Swap {\n",
    "\tfun swapped(self): (A, B) {\n",
    "\t\tself\n",
    "\t}\n",
    "}\n",
    "\n",
    "[derive(PartialEq)]\n",
    "struct Pair {\n",
    "\ta: i32,\n",
    "\tb: i32,\n",
    "}\n",
    "\n",
    "fun through<T: PartialEq>(a: T, b: T): bool {\n",
    "\tSame::same(&a, &b)\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet x = Pair { a = 1, b = 2 };\n",
    "\tlet y = Pair { a = 1, b = 2 };\n",
    "\tlet z = Pair { a = 1, b = 3 };\n",
    "\tprint(Same::same(&x, &y));\n",
    "\tprint(Same::same(x, &z));\n",
    "\tprint(Same::same(&1, &1));\n",
    "\tprint(Same::same(&\"x\", &\"y\"));\n",
    "\tprint(Same::differs(&x, &z));\n",
    "\tprint(through(x, z));\n",
    "\tprint(through(\"a\", \"a\"));\n",
    "\tlet pair = Swap::swapped((1, \"one\"));\n",
    "\tprint(pair.1);\n",
    "}\n",
);
const B467_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Holder {\n",
    "\tf: |&mut str| void,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet h = Holder { f = |&mut p| {\n",
    "\t\tp = \"direct ok\";\n",
    "\t} };\n",
    "\tmut s = \"old\";\n",
    "\t(h.f)(&mut s);\n",
    "\tprint(s);\n",
    "\tmut edits: List<|&mut List<i32>| void> = [];\n",
    "\tedits.push(|&mut list| list.push(7));\n",
    "\tprint(edits.len());\n",
    "}\n",
);
const RC_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "import std::reactive::delta::ListCell;\n",
    "\n",
    "struct P { x: i32, tags: List<i32> }\n",
    "\n",
    "struct Address { city: str, zip: str }\n",
    "\n",
    "fun copy_out(v: &P): P {\n",
    "\tmut c: P = *v;\n",
    "\tc.x = 99;\n",
    "\tc.tags.push(5);\n",
    "\tc\n",
    "}\n",
    "\n",
    "fun returned(v: &P): P {\n",
    "\t*v\n",
    "}\n",
    "\n",
    "fun snapshot(v: &mut P): Option<P> {\n",
    "\tlet snap = Some(*v);\n",
    "\tv.x = 7;\n",
    "\tv.tags.push(8);\n",
    "\tsnap\n",
    "}\n",
    "\n",
    "fun with_city(a: Address, f: |&str| void) {\n",
    "\tf(&a.city);\n",
    "}\n",
    "\n",
    "fun with_flag(f: |&bool| void) {\n",
    "\tlet flag = true;\n",
    "\tf(&flag);\n",
    "}\n",
    "\n",
    "fun with_point(p: P, f: |&P| void) {\n",
    "\tf(&p);\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet xs: List<i32> = [1, 2];\n",
    "\tlet cell = Shared::new(xs);\n",
    "\tcell.write().push(3);\n",
    "\tprint(i\"shared {xs.len()} {cell.read().len()}\");\n",
    "\tlet ys: List<i32> = [1, 2];\n",
    "\tlet list = ListCell::of(ys);\n",
    "\tlist.push(3);\n",
    "\tprint(i\"list {ys.len()} {list.get().len()}\");\n",
    "\tlet zs: List<i32> = [1];\n",
    "\tlet limited = ListCell::with_limit(zs, 4);\n",
    "\tlimited.push(2);\n",
    "\tprint(i\"limited {zs.len()} {limited.get().len()}\");\n",
    "\tlet p = P { x = 1, tags = [] };\n",
    "\tlet c = copy_out(&p);\n",
    "\tprint(i\"deref {p.x} {p.tags.len()} {c.x} {c.tags.len()}\");\n",
    "\tmut r = returned(&p);\n",
    "\tr.tags.push(1);\n",
    "\tprint(i\"returned {p.tags.len()} {r.tags.len()}\");\n",
    "\tmut q = P { x = 2, tags = [] };\n",
    "\tlet snap = snapshot(&mut q);\n",
    "\tmatch snap {\n",
    "\t\tSome(let s) => print(i\"snapshot {s.x} {s.tags.len()} {q.x} {q.tags.len()}\"),\n",
    "\t\tNone => print(\"none\"),\n",
    "\t}\n",
    "\tlet home = Address { city = \"Oslo\", zip = \"1\" };\n",
    "\tmut out = \"\";\n",
    "\twith_city(home, |c| {\n",
    "\t\tout = *c;\n",
    "\t});\n",
    "\tprint(out);\n",
    "\tmut seen = false;\n",
    "\twith_flag(|b| {\n",
    "\t\tseen = *b;\n",
    "\t});\n",
    "\tprint(seen);\n",
    "\tmut total = 0;\n",
    "\twith_point(p, |point| {\n",
    "\t\ttotal = point.x;\n",
    "\t});\n",
    "\tprint(total);\n",
    "}\n",
);
const B474_PROBE: &str = concat!(
    "import std::json::json_codec;\n",
    "import std::io::print;\n",
    "import std::option::Option::{ None, Some, self };\n",
    "import std::reactive::{ Signal, SignalCell, Source };\n",
    "import std::rpc::{ ReactiveClient, ReactiveServer, RemoteSource, duplex_pair };\n",
    "\n",
    "fun through_the_trait<T, S: Source<T>>(source: S, observe: |T| void) {\n",
    "\tlet live = source.sub(|value| observe(value));\n",
    "\tlive.dispose();\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet (client_end, server_end) = duplex_pair();\n",
    "\tlet counter: SignalCell<i32> = Signal::new(9);\n",
    "\tlet channel = ReactiveServer::new(server_end, json_codec()).expose(counter);\n",
    "\tlet remote: RemoteSource<i32> = ReactiveClient::new(client_end, json_codec()).source(channel);\n",
    "\tthrough_the_trait(remote, |value: Option<i32>| match value {\n",
    "\t\tSome(let n) => print(i\"trait:{n}\"),\n",
    "\t\tNone => print(\"trait:none\"),\n",
    "\t});\n",
    "\tlet present = remote.sub(|value: i32| print(i\"inherent:{value}\"));\n",
    "\tcounter.set(10);\n",
    "\tpresent.dispose();\n",
    "}\n",
);
const B453_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun bump(slot: &mut i32) {\n",
    "\tslot += 10;\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut pair = (1, 2);\n",
    "\tlet v = &mut pair.1;\n",
    "\tv = 3;\n",
    "\tprint(pair.1);\n",
    "\tbump(&mut pair.0);\n",
    "\tprint(pair.0);\n",
    "\tmut triple: (str, i32, bool) = (\"a\", 5, false);\n",
    "\tlet flag = &mut triple.2;\n",
    "\tflag = true;\n",
    "\tprint(i\"{triple.0} {triple.1} {triple.2}\");\n",
    "}\n",
);
const B444_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Box2 { n: i32, label: str }\n",
    "\n",
    "fun first(xs: &List<i32>): &i32 borrows xs {\n",
    "\t&xs[0]\n",
    "}\n",
    "\n",
    "fun label_of(b: &Box2): &str borrows b {\n",
    "\t&b.label\n",
    "}\n",
    "\n",
    "fun twice(n: i32): i32 {\n",
    "\tn * 2\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet xs = [7, 8];\n",
    "\tprint(i\"{first(&xs)}\");\n",
    "\tlet v = first(&xs);\n",
    "\tprint(i\"v={v}\");\n",
    "\tprint(v + 1);\n",
    "\tprint(twice(first(&xs)));\n",
    "\tprint(first(&xs));\n",
    "\tlet b = Box2 { n = 1, label = \"lab\" };\n",
    "\tprint(i\"{label_of(&b)}!\");\n",
    "\tprint(*v);\n",
    "}\n",
);
const B464_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct A { x: i32, s: str }\n",
    "\n",
    "fun apply(f: sync |&mut str| void) {\n",
    "\tmut a = A { x = 1, s = \"old\" };\n",
    "\tf(&mut a.s);\n",
    "\tprint(a.s);\n",
    "\tmut s = \"old\";\n",
    "\tf(&mut s);\n",
    "\tprint(s);\n",
    "\tmut xs = [\"old\"];\n",
    "\tf(&mut xs[0]);\n",
    "\tprint(xs[0]);\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tapply(|&mut p| {\n",
    "\t\tp = \"new\";\n",
    "\t});\n",
    "}\n",
);
const B504_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun show(v: &i32) {\n",
    "\tprint(*v);\n",
    "}\n",
    "\n",
    "fun show_str(v: &str) {\n",
    "\tprint(*v);\n",
    "}\n",
    "\n",
    "fun lend_match(held: Option<str>, f: |&str| void) {\n",
    "\tmatch held {\n",
    "\t\tSome(let payload) => {\n",
    "\t\t\tf(&payload);\n",
    "\t\t\tprint(payload);\n",
    "\t\t},\n",
    "\t\tNone => {},\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun lend_generic<T>(held: Option<T>, f: |&T| void) {\n",
    "\tmatch held {\n",
    "\t\tSome(let payload) => f(&payload),\n",
    "\t\tNone => {},\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlend_match(Some(\"ally\"), |&v: &str| print(*v));\n",
    "\tlend_generic(Some(\"ally\"), |&v: &str| print(*v));\n",
    "\tlend_generic(Some(7), |&v: &i32| print(*v));\n",
    "\tlet (a, b) = (4, \"five\");\n",
    "\tshow(&a);\n",
    "\tshow_str(&b);\n",
    "\tprint(a + 1);\n",
    "\tfor i in [6, 7] {\n",
    "\t\tshow(&i);\n",
    "\t\tprint(i * 10);\n",
    "\t}\n",
    "\tif Some(9) is Some(let nine) {\n",
    "\t\tshow(&nine);\n",
    "\t\tprint(nine);\n",
    "\t}\n",
    "\tmatch Some(10) {\n",
    "\t\tSome(let q) => {\n",
    "\t\t\tlet w = &q;\n",
    "\t\t\tprint(*w + q);\n",
    "\t\t},\n",
    "\t\tNone => {},\n",
    "\t}\n",
    "}\n",
);
const B506_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Pair<T> {\n",
    "\tleft: T,\n",
    "}\n",
    "\n",
    "fun first<T>(xs: &List<T>): &T borrows xs {\n",
    "\t&xs[0]\n",
    "}\n",
    "\n",
    "fun left_of<T>(pair: &Pair<T>): &T borrows pair {\n",
    "\t&pair.left\n",
    "}\n",
    "\n",
    "fun lend<T>(pair: &Pair<T>, f: |&T| void) {\n",
    "\tf(&pair.left);\n",
    "}\n",
    "\n",
    "fun lend_through_binding<T>(pair: &Pair<T>, f: |&T| void) {\n",
    "\tlet v = &pair.left;\n",
    "\tf(v);\n",
    "}\n",
    "\n",
    "fun lend_parameter<T>(x: T, f: |&T| void) {\n",
    "\tf(&x);\n",
    "}\n",
    "\n",
    "fun read_back<T>(x: T): T {\n",
    "\tlet v = &x;\n",
    "\t*v\n",
    "}\n",
    "\n",
    "fun lend_transient<T>(x: T, f: |&T| void) {\n",
    "\tmatch Some(&x) {\n",
    "\t\tSome(let v) => f(v),\n",
    "\t\tNone => {},\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun bump_generic<T>(mut x: T, f: |&mut T| void): T {\n",
    "\tf(&mut x);\n",
    "\tx\n",
    "}\n",
    "\n",
    "fun write_left<T>(pair: &mut Pair<T>, f: |&mut T| void) {\n",
    "\tf(&mut pair.left);\n",
    "}\n",
    "\n",
    "fun relend<T>(x: &T, f: |&T| void) {\n",
    "\tf(&x);\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlend(&Pair { left = 1 }, |v: &i32| print(*v));\n",
    "\tlend(&Pair { left = \"ab\" }, |v: &str| print(*v));\n",
    "\tlend(&Pair { left = [2, 3] }, |v: &List<i32>| print(v.len()));\n",
    "\tlend_through_binding(&Pair { left = 4 }, |v: &i32| print(*v));\n",
    "\tlend_parameter(5, |v: &i32| print(*v));\n",
    "\tlend_parameter(true, |v: &bool| print(*v));\n",
    "\tprint(read_back(6));\n",
    "\tprint(read_back(\"seven\"));\n",
    "\tlend_transient(8, |v: &i32| print(*v));\n",
    "\tprint(bump_generic(9, |v: &mut i32| { v = *v + 1; }));\n",
    "\tprint(*first(&[11, 12]));\n",
    "\tprint(*left_of(&Pair { left = 13 }));\n",
    "\tmut pair = Pair { left = 1 };\n",
    "\twrite_left(&mut pair, |v: &mut i32| { v = *v + 41; });\n",
    "\tprint(pair.left);\n",
    "\tmut words = Pair { left = \"a\" };\n",
    "\twrite_left(&mut words, |v: &mut str| { v = *v + \"b\"; });\n",
    "\tprint(words.left);\n",
    "\trelend(&pair.left, |v: &i32| print(*v));\n",
    "}\n",
);
const B505_PROBE: &str = concat!(
    "import std::compare::PartialEq;\n",
    "import std::io::print;\n",
    "\n",
    "trait Same {\n",
    "\tfun same(&self, other: &Self): bool;\n",
    "}\n",
    "\n",
    "impl type T: PartialEq with Same {\n",
    "\tfun same(&self, other: &T): bool {\n",
    "\t\t*self == *other\n",
    "\t}\n",
    "}\n",
    "\n",
    "trait Bump {\n",
    "\tfun bump(&mut self);\n",
    "\tfun peek(&self): i32;\n",
    "}\n",
    "\n",
    "impl i32 with Bump {\n",
    "\tfun bump(&mut self) {\n",
    "\t\tself = *self + 1;\n",
    "\t}\n",
    "\tfun peek(&self): i32 {\n",
    "\t\t*self\n",
    "\t}\n",
    "}\n",
    "\n",
    "trait Flip {\n",
    "\tfun flip(&mut self);\n",
    "}\n",
    "\n",
    "impl bool with Flip {\n",
    "\tfun flip(&mut self) {\n",
    "\t\tself = !*self;\n",
    "\t}\n",
    "}\n",
    "\n",
    "struct Counter {\n",
    "\tcount: i32,\n",
    "}\n",
    "\n",
    "fun show(v: &i32) {\n",
    "\tprint(*v);\n",
    "}\n",
    "\n",
    "fun generic<T: Same>(a: T, b: T): bool {\n",
    "\ta.same(&b)\n",
    "}\n",
    "\n",
    "fun bump_twice<T: Bump>(mut x: T): T {\n",
    "\tx.bump();\n",
    "\tx.bump();\n",
    "\tx\n",
    "}\n",
    "\n",
    "fun peek_view(v: &i32): i32 {\n",
    "\tv.peek()\n",
    "}\n",
    "\n",
    "fun bump_view(v: &mut i32) {\n",
    "\tv.bump();\n",
    "}\n",
    "\n",
    "fun param(x: i32) {\n",
    "\tshow(&x);\n",
    "\tprint(x.peek());\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(1.same(&1));\n",
    "\tprint(generic(\"x\", \"x\"));\n",
    "\tprint(generic(1, 2));\n",
    "\tlet a = 1;\n",
    "\tlet b = 1;\n",
    "\tprint(a.same(&b));\n",
    "\tmut x = 1;\n",
    "\tx.bump();\n",
    "\tprint(x);\n",
    "\tprint(x.peek());\n",
    "\tprint(7.peek());\n",
    "\tprint((3 + 4).peek());\n",
    "\tshow(&11);\n",
    "\tshow(&(a + 8));\n",
    "\tparam(12);\n",
    "\tlet apply = |n: i32| show(&n);\n",
    "\tapply(13);\n",
    "\tmut counter = Counter { count = 1 };\n",
    "\tcounter.count.bump();\n",
    "\tprint(counter.count);\n",
    "\tmut xs = [10, 20];\n",
    "\txs[0].bump();\n",
    "\tprint(xs[0]);\n",
    "\tmut pair = (5, \"p\");\n",
    "\tpair.0.bump();\n",
    "\tprint(pair.0);\n",
    "\tprint(bump_twice(7));\n",
    "\tprint(peek_view(&xs[1]));\n",
    "\tbump_view(&mut xs[1]);\n",
    "\tprint(xs[1]);\n",
    "\tmut flag = false;\n",
    "\tflag.flip();\n",
    "\tprint(flag);\n",
    "}\n",
);
const B496_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct P {\n",
    "\tx: i32,\n",
    "}\n",
    "\n",
    "struct Holder {\n",
    "\tp: P,\n",
    "}\n",
    "\n",
    "fun inner(holder: &Holder): &P borrows holder {\n",
    "\t&holder.p\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut a = P { x = 1 };\n",
    "\tmut out = P { x = 0 };\n",
    "\tout = *&a;\n",
    "\tout.x = 99;\n",
    "\tprint(a.x);\n",
    "\tlet holder = Holder { p = P { x = 2 } };\n",
    "\tout = *inner(&holder);\n",
    "\tout.x = 98;\n",
    "\tprint(holder.p.x);\n",
    "\tmut n = 1;\n",
    "\tlet m = 5;\n",
    "\tn = *&m;\n",
    "\tprint(n + 1);\n",
    "}\n",
);

/// The programs the default suite runs — small, fast, and between them they
/// cover every value shape S1a claims: scalars, `str`, `bool`, a struct with an
/// `impl`, an enum with a payload, a `List`, a `match`, a loop, recursion.
///
/// Between them they cover: `bool` and `match`, recursion and mutual
/// recursion, loops, rule 1's copies and the elisions the last-use pass makes,
/// a struct with an `impl` and a field write, iteration over a `List`, `Option`
/// through `List::get`/`remove`, `Display`'s interpolation, an enum payload
/// capture, and `&`/`&mut` views through a `borrows` return.
///
/// `board.vl`, the paper's own probe, is deliberately NOT here: it does not
/// compile natively yet, and [`the_probes_board_program_names_its_own_gap`]
/// pins WHY rather than pretending otherwise.
///
/// S1b adds six rows, one per thing the slice built: monomorphisation of a
/// generic function over two instantiations (`generic-inference.vl`), a
/// generic parameter's own defaulted bound (`default-generic-param.vl`), a
/// trait default specialized per type plus an inferred return type
/// (`default.vl`), `mut` parameters (`mut-parameters.vl`), a module-level
/// binding read and WRITTEN plus B105's hoist (`compound-index.vl`), and a
/// string literal's escapes (`interpolated-multiline-string.vl` — the class
/// S1a got wrong for every escape there is).
///
/// F18 slice 2 adds the two JSON rows: `derive-json.vl` (a `[derive(Json)]`
/// struct in both directions, a nested struct, a missing field and a
/// wrong-typed one) and `json-roundtrip.vl` (the `List`/`Option` blankets,
/// which reach a scalar's `[extern("JSON.stringify")]` member through a
/// generic dispatch). They were refused for four separate reasons before
/// `vilan_rt::json` existed, and every one of them is a row of the slice: the
/// host type, the six intrinsics, the `!` assertion the derived decoders are
/// written in, and a capturing `is`-test to the left of `&&`.
///
/// F32 adds the two `BigInt` rows. `remainder.vl` and `numeric-types.vl` are
/// the corpus's only `n` literals, and both were refused by name after Order
/// 39 caught the narrowing miscompile behind them (`9007199254740993n` had been
/// emitting `…993i32`). They print `1n` and `3n` on both backends now, which is
/// the whole of what the `i128` ruling claims.
///
/// F33 adds `bytes-aliasing.vl`: the mutable `Bytes` the ruling chose, read
/// through every kind of alias a program can make.
///
/// A124 R3 adds `dyn-objects.vl`: trait objects on both backends — a
/// heterogeneous `List` behind a struct field, a supertrait member and a
/// parameterized trait through the table, a blanket and a generic over the
/// bound, printing a struct that holds one (`[ value, {} ]` on both sides),
/// and a cold node over a `dyn Source<i32>` notified through its upstream.
const DEFAULT_SUITE: &[&str] = &[
    "bool.vl",
    "recursion.vl",
    "loops.vl",
    "copy-elision.vl",
    "field-assignment.vl",
    "for-in.vl",
    "list-splice.vl",
    "display.vl",
    "match-ergonomics.vl",
    "borrows.vl",
    "generic-inference.vl",
    "default-generic-param.vl",
    "default.vl",
    "mut-parameters.vl",
    "compound-index.vl",
    "interpolated-multiline-string.vl",
    "derive-json.vl",
    "json-roundtrip.vl",
    "remainder.vl",
    "numeric-types.vl",
    // F21: a VIEW inside an enum payload (`Option<&mut T>`) — the shape behind
    // a view-returning `Arena::get`, refused by name since native-b-38. Every
    // projection in it is matched where it is built, which is the position the
    // payload view is carried through.
    "option-view.vl",
    "dyn-objects.vl",
    // I5 S1: `usize`, the index type — the platform word natively, `u53` on JS,
    // printing the same family surface on both.
    "usize.vl",
    // I5 S1 + B389: the literal law at `usize`, all 21 measured positions in one
    // program — the literals' native widths are the record B389 writes.
    "usize-literals.vl",
    // I6 (RULED): a negative converted to `u53`/`usize` saturates to 0 — the
    // JS clamp against Rust's own `f64 as u64`, every signed source width.
    "unsigned-saturate.vl",
    // F33 (RULED (a)): `Bytes` is one shared, mutable buffer behind every
    // holder — two bindings, a parameter, a struct copy, a list and a closure
    // capture all write into the same bytes, as a `Uint8Array` does; `slice`
    // and `concat` are the two that make a new one.
    "bytes-aliasing.vl",
    // F18 slice 3: `ListCell`'s writes through `SignalCell::update(|&mut
    // list| ..)` and a `Delta` pushed with a parameter its payload leaves open
    // — refused at the Order 40 seal, byte-identical now.
    "delta-law.vl",
    // F34: `map` (a default's own generic bound from its closure argument) and
    // `flatten` (a `?` lift over an `Option`), both refused at the Order 40
    // seal.
    "reactive-on-change.vl",
    "reactive-flatten.vl",
    // F35: `ListCell`, the two sequence traits and `map_each` — with a named
    // function handed where a closure stands, a trait default writing through
    // `&mut self` while reading it, a `&mut` view forwarded, and the 300-turn
    // walk whose `edited[next_random(size)] = next_random(100)` is the
    // assignment-order pin's corpus witness.
    "list-cell.vl",
    // F36: `i"{one.get()}"` — a generic call's result, interpolated, judged at
    // the type the call binds its parameter to.
    "reactive-selector.vl",
    // N106: `vilan_rt::js_number`'s four documented departures from Rust's
    // own `{}` — 1e21's exponential switch, the 1e-6 linear floor, and the
    // two infinities — pinned identical on a corpus program rather than left
    // unrecorded.
    "f64-print-boundary.vl",
    // N136: negative zero prints `0` on both backends since `print` formats a
    // number by `String(x)` on JS.
    "f64-print-negative-zero.vl",
    // N106: `str::len` counts UTF-16 code units to match JavaScript's
    // `.length`; a character outside the BMP is a surrogate pair on JS and
    // `char::len_utf16` counts it the same way natively — verified here
    // rather than left as an unverified claim in `vilan_rt::str_len`'s doc
    // comment.
    "non-bmp-string-length.vl",
    // B414 S4: every reserved word names a member — fields, methods, a trait
    // default, a `::` static, a lifted link and a `[derive(Json)]` round trip
    // over a `"type"` key — and the Rust emitter's own keywords (`type`,
    // `match`, `if`, `in`, `for`, `ret`) must survive as member names natively.
    "keyword-members.vl",
    // F62: `a.write().count = a.write().count + 1` — a field read and written
    // through a `Shared` view, refused by name until the read became a scoped
    // borrow and the place's statement settled its value first.
    "shared.vl",
    // F83: `cell.write() += 1` — a compound write through a counted cell, as
    // a statement, in a closure, on a field, in an effect run inline and from a
    // turn drain, and on a captured and a module-level `mut`. Every one died
    // natively with "a cell was read while it is being updated" until the
    // value was settled before the cell's `set` took its borrow.
    "shared-compound-write.vl",
];

/// Corpus programs that are OUTSIDE this differential by construction, named
/// with the reason (I5 ruling 2, `proposal/index-type.md` §5.2).
///
/// Not refusals and not breakages: programs whose output the language leaves
/// UNSPECIFIED, so the two backends legitimately print different things and
/// "identical" is not a claim either could make. An underflowing `usize`
/// subtraction goes negative on JS and panics in a native debug build; the
/// corpus keeps its JS golden, and
/// [`an_underflowing_usize_is_outside_the_differential_by_name`] pins the
/// native half.
const OUTSIDE_THE_DIFFERENTIAL: &[(&str, &str)] = &[(
    "usize-underflow.vl",
    "a `usize` subtracted past zero is unspecified: -1 on JS, a debug panic natively",
)];

/// The corpus's ASYNC programs (tracker J6, lane native-b-38).
///
/// They are enumerated by name rather than reached through
/// [`platform_free_programs`] because `std::task` and `std::time` are still
/// rows of [`PLATFORM_MODULES`] — the executor gives the backend an event loop,
/// not a `std::time` twin (`now_millis`, `Date`, `sleep_for`'s `Duration` path
/// still bind the host). So this list is what J6's exit is measured against,
/// and every program on it lands in one of the same three verdicts the corpus
/// sweep uses: identical, refused by NAME, or broken.
const ASYNC_SUITE: &[&str] = &[
    "async-await.vl",
    "async-promise-all.vl",
    "await-postfix.vl",
    "adapt.vl",
    "nursery.vl",
    "reactive-turns.vl",
    "time.vl",
];

/// F57: the corpus programs that reach a platform module and that the
/// backend BUILDS — the ones the platform-free sweep leaves out by
/// construction, so no gate saw them. `crypto.vl` was rustc E0382 at the
/// Order 44 seal (a host binding's by-value argument moved its `salt`) behind
/// an E0308 (a `match` literal pattern written at the arms' width over a
/// `usize`), and nothing ran it. [`every_platform_bound_program_is_identical_or_named`]
/// requires these and classifies the rest. `estate.vl` joined them with E243:
/// the JS `vilan run` printed its asset report on stdout ahead of the
/// program's output, and reports on stderr now.
const PLATFORM_BOUND_REQUIRED: &[&str] = &[
    "crypto.vl",
    "db.vl",
    "asset_bundle.vl",
    "element-syntax.vl",
    "estate.vl",
    // A173 S1 + F?4: `std::process` natively — `args`/`env`, and the stdin
    // reader over the program's `.stdin` fixture.
    "process-env.vl",
    "stdin-lines.vl",
    // A173 S2: `process::keys()` and the std `KeyDecoder` — one decoder in
    // vilan, the bytes from each backend's shared stdin pump.
    "key-decoder.vl",
    "stdin-keys.vl",
];

/// Platform-bound corpus programs whose stdout the two `vilan run`s cannot
/// agree on for a reason that is not the program's, named with the reason.
const PLATFORM_BOUND_OUTSIDE: &[(&str, &str)] = &[(
    "lens-rope.vl",
    "prints its own wall-clock timings (`std::time::now_millis`), which no two \
     runs agree on; every other line is node's natively since B709. It reaches \
     the platform list through `std::time` alone; `vilan-cli/tests/reactive_lens.rs` \
     runs it under node (A185 S2)",
)];

/// Modules whose presence in an `import` means the program reaches a platform
/// surface S1a has none of. Written as a support list so Order 38 widens the
/// corpus by deleting rows rather than by rewriting the walk.
const PLATFORM_MODULES: &[&str] = &[
    "std::web::dom",
    "std::fetch",
    "std::fs",
    "std::http",
    "std::db",
    "std::rpc",
    "std::web::ui",
    "std::web::prelude",
    "std::web::storage",
    "std::web::router",
    "std::web::dev",
    "std::canvas",
    "std::process",
    "std::web::asset",
    "std::build",
    "std::task",
    "std::time",
    "std::crypto",
    "std::random",
];

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan/test")
}

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std")
}

fn runtime_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../vilan-rt")
}

/// One shared cargo target directory for the whole sweep, so `vilan-rt` is
/// built once. Under `CARGO_TARGET_TMPDIR`, which cargo gives every integration
/// test and cleans with the rest of `target/`.
fn shared_target() -> PathBuf {
    let shared = Path::new(env!("CARGO_TARGET_TMPDIR")).join("native-differential");
    std::fs::create_dir_all(&shared).expect("create the shared cargo target directory");
    shared
}

/// Every platform-free corpus program, in a stable order.
///
/// **The enumeration is a support function on purpose** (the brief's own
/// instruction): Order 38's widening of the native corpus is an edit to
/// [`PLATFORM_MODULES`] and to what the emitter accepts, never a second walk
/// written beside this one that can disagree with it about what the corpus is.
pub fn platform_free_programs() -> Vec<String> {
    let mut programs = Vec::new();
    let entries = std::fs::read_dir(corpus_dir()).expect("read the corpus directory");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "vl") {
            let source = std::fs::read_to_string(&path).expect("read a corpus program");
            let reaches_a_platform = PLATFORM_MODULES
                .iter()
                .any(|module| source.contains(&format!("import {module}")));
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let outside = OUTSIDE_THE_DIFFERENTIAL
                .iter()
                .any(|(excluded, _)| *excluded == name);
            if !reaches_a_platform && !outside {
                programs.push(name);
            }
        }
    }
    programs.sort();
    programs
}

/// Every corpus program that reaches a platform module and is not one of
/// [`ASYNC_SUITE`]'s (which has its own gate), in a stable order — the
/// complement of [`platform_free_programs`] over the same walk.
fn platform_bound_programs() -> Vec<String> {
    let free = platform_free_programs();
    let mut programs = Vec::new();
    let entries = std::fs::read_dir(corpus_dir()).expect("read the corpus directory");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "vl") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let outside = OUTSIDE_THE_DIFFERENTIAL
                .iter()
                .chain(PLATFORM_BOUND_OUTSIDE)
                .any(|(excluded, _)| *excluded == name);
            if !free.contains(&name) && !ASYNC_SUITE.contains(&name.as_str()) && !outside {
                programs.push(name);
            }
        }
    }
    programs.sort();
    programs
}

/// A staged copy of the corpus, so a build writes its artifacts beside a copy
/// rather than into the tree. Per CALL — one per test, since every test stages
/// once. nextest runs each test of this binary in its own process, concurrently,
/// and a staging directory the four shared — each one beginning by removing it —
/// was a race the Order 37 seal lost (`cannot create ./dist/native/bool/src`: a
/// sibling test had just deleted the working directory out from under the
/// build). Keying it by the process id closed that for nextest and left it open
/// for plain `cargo test`, which runs the tests as THREADS of one process: 38 of
/// 46 failed there, each deleting the others' staging (N129). The process id
/// still leads the name, so two concurrent runs of this binary cannot meet
/// either. The shared cargo target directory stays shared on purpose; cargo
/// locks it itself.
///
/// Nothing removed the directory at the test's end, so a run that started
/// clean left every staged corpus copy behind: 2,788 of them after one day of
/// Order 42's runs, and CI's `vilan-fmt` leg — walking `./target` locally —
/// tripped on 5,556 stale `resource struct` copies from before B413 (N133).
/// `StagedDir` removes its directory on drop, at the end of the test function
/// that called `stage()`, whether the test passed, failed, or panicked.
struct StagedDir(PathBuf);

impl std::ops::Deref for StagedDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for StagedDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stage() -> StagedDir {
    static STAGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let call = STAGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staged = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "native-differential-src-{}-{call}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&staged);
    copy_tree(&corpus_dir(), &staged);
    StagedDir(staged)
}

/// Copies the corpus tree, DIRECTORIES INCLUDED.
///
/// The files-only copy was a harness defect that read as a backend one:
/// `module-dirs.vl` imports `pkg::nested::…`, whose modules live in
/// `vilan/test/nested/`, and a staging directory without it failed the native
/// leg with `cannot find 'nested' in the imported path` — which `compare`
/// classifies as BROKEN, because the message carries no refusal. The JS leg was
/// never reached, so the program looked like an emitter failure while the JS
/// backend would have failed identically. One recursive copy, and the
/// `dist/native/` a build writes still lands in the copy rather than the tree.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the staging directory");
    for entry in std::fs::read_dir(from)
        .expect("read the corpus directory")
        .flatten()
    {
        let path = entry.path();
        let name = path.file_name().expect("a corpus entry has a name");
        // `dist` is a build artifact of the tree, not a corpus input.
        if name == "dist" || name == "target" {
            continue;
        }
        if path.is_dir() {
            copy_tree(&path, &to.join(name));
        } else if path.is_file() {
            std::fs::copy(&path, to.join(name)).expect("stage a corpus program");
        }
    }
}

fn vilan(staged: &Path) -> Command {
    vilan_in(staged, &shared_target())
}

/// [`vilan`] building into `target` — a WORKER's own cargo target directory
/// ([`worker_target`]) where legs run concurrently.
fn vilan_in(staged: &Path, target: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vilan"));
    command
        .current_dir(staged)
        .env("VILAN_STD", std_dir())
        .env("VILAN_RT", runtime_dir())
        .env("CARGO_TARGET_DIR", target);
    command
}

/// N158: one worker's own cargo target directory, beside [`shared_target`],
/// keyed by the TEST (`tag`) as well as the worker. Cargo LOCKS a target
/// directory for a whole build, so legs sharing one would build one at a
/// time however many threads ran them — and the binary lands at
/// `<target>/debug/<program>`, so two tests building one corpus program into
/// one directory could run each other's binary mid-write (the reason every
/// native test builds its own program name). `vilan-rt` is built once per
/// directory (about 3 s cold), and the directories persist under
/// `CARGO_TARGET_TMPDIR` like the shared one.
fn worker_target(tag: &str, worker: usize) -> PathBuf {
    let target =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("native-differential-{tag}-w{worker}"));
    std::fs::create_dir_all(&target).expect("create a worker's cargo target directory");
    target
}

/// N158: how many legs of one test run at once — four, or fewer on a
/// smaller machine. A leg is a vilan compile, a cargo build, two runs: half
/// the cores keeps a test from starving the suite's others.
fn leg_workers() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|cores| (cores.get() / 2).clamp(1, 4))
        .unwrap_or(1);
    // N159: and no wider than the suite's pool cap (`VILAN_TEST_POOL`, two under nextest).
    test_pool::workers(cores)
}

/// N158: `leg` over every item, at most [`leg_workers`] at once
/// (`std::thread::scope`), each worker with its own cargo target directory
/// ([`worker_target`], under the test's `tag`);
/// the answers come back in the ITEMS' order, so a test's report reads as
/// the serial loop's did. A leg that panics (an assertion inside it) is
/// resumed on the test's own thread once every worker has stopped, so the
/// test fails with the leg's own message.
fn legs_in_parallel<T, R, F>(tag: &str, items: Vec<T>, leg: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(T, &Path) -> R + Sync,
{
    let count = items.len();
    let queue = std::sync::Mutex::new(items.into_iter().enumerate());
    let answers: std::sync::Mutex<Vec<Option<R>>> =
        std::sync::Mutex::new((0..count).map(|_| None).collect());
    let workers = leg_workers().min(count.max(1));
    let panics: Vec<Box<dyn std::any::Any + Send>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| {
                let (queue, answers, leg) = (&queue, &answers, &leg);
                scope.spawn(move || {
                    let target = worker_target(tag, worker);
                    loop {
                        let next = queue
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .next();
                        let Some((index, item)) = next else {
                            break;
                        };
                        let answer = leg(item, &target);
                        answers
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())[index] = Some(answer);
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().err())
            .collect()
    });
    if let Some(panic) = panics.into_iter().next() {
        std::panic::resume_unwind(panic);
    }
    answers
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .map(|answer| answer.expect("every leg answered"))
        .collect()
}

/// What one program did.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// The emitter named a construct it does not reach. The reason, verbatim.
    Refused(String),
    Identical,
    /// Accepted and wrong: the two backends printed different things, or the
    /// emitted Rust did not build. The detail is the report.
    Broken(String),
}

fn compare(staged: &Path, program: &str) -> Verdict {
    compare_in(staged, program, &shared_target())
}

/// [`compare`] building into `target` ([`legs_in_parallel`]).
fn compare_in(staged: &Path, program: &str, target: &Path) -> Verdict {
    // Each leg reads the program's stdin fixture when it has one (A173 S1),
    // opened afresh per leg: both backends must read the same lines.
    let vilan = |staged: &Path| {
        let mut command = vilan_in(staged, target);
        command.stdin(stdin_fixture::stdin_for(&staged.join(program)));
        command
    };
    let native = vilan(staged)
        .args(["run", "--backend", "rust", program])
        .output()
        .expect("run the native backend");
    // A `main` that answers its EXIT CODE (`fun main(): i32`, resource_exit.vl)
    // exits with it on both backends: a code other than 0 and 1 (node's and
    // the runtime's failure) is the program's own, and the two legs must agree
    // on it as they agree on stdout.
    let chosen_code = native.status.code().filter(|code| *code != 0 && *code != 1);
    if let Some(code) = chosen_code {
        let javascript = vilan(staged)
            .args(["run", program])
            .output()
            .expect("run the JS backend");
        if javascript.status.code() != Some(code) {
            return Verdict::Broken(format!(
                "the native leg exited {code}, the JS leg {:?}",
                javascript.status.code()
            ));
        }
        if native.stdout == javascript.stdout {
            return Verdict::Identical;
        }
        return Verdict::Broken(format!(
            "stdout differs.\n  js:   {:?}\n  rust: {:?}",
            String::from_utf8_lossy(&javascript.stdout),
            String::from_utf8_lossy(&native.stdout),
        ));
    }
    if !native.status.success() {
        let message = String::from_utf8_lossy(&native.stderr).into_owned();
        if message.contains("does not emit") {
            let reason = message
                .lines()
                .find(|line| line.contains("does not emit"))
                .unwrap_or("")
                .trim()
                .to_string();
            return Verdict::Refused(reason);
        }
        return Verdict::Broken(format!("the native leg failed:\n{message}"));
    }
    let javascript = vilan(staged)
        .args(["run", program])
        .output()
        .expect("run the JS backend");
    if !javascript.status.success() {
        return Verdict::Broken(format!(
            "the JS leg failed, so there is nothing to compare against:\n{}",
            String::from_utf8_lossy(&javascript.stderr)
        ));
    }
    if native.stdout == javascript.stdout {
        return Verdict::Identical;
    }
    Verdict::Broken(format!(
        "stdout differs.\n  js:   {:?}\n  rust: {:?}",
        String::from_utf8_lossy(&javascript.stdout),
        String::from_utf8_lossy(&native.stdout),
    ))
}

#[test]
fn the_default_suite_is_byte_identical_on_both_backends() {
    let staged = stage();
    let mut broken = Vec::new();
    let verdicts = legs_in_parallel("suite", DEFAULT_SUITE.to_vec(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in DEFAULT_SUITE.iter().zip(verdicts) {
        match verdict {
            Verdict::Identical => {}
            Verdict::Refused(reason) => broken.push(format!(
                "{program}: the default suite must be programs the backend ACCEPTS, and this one \
                 is refused — {reason}"
            )),
            Verdict::Broken(detail) => broken.push(format!("{program}: {detail}")),
        }
    }
    assert!(
        broken.is_empty(),
        "the native backend disagrees with the JS backend:\n{}",
        broken.join("\n")
    );
}

/// I5 ruling 2: `usize-underflow.vl`, which [`OUTSIDE_THE_DIFFERENTIAL`] names, does what
/// the book says on each backend — JS prints the negative value and exits 0, a
/// native debug build panics on the subtraction — and the enumeration leaves it
/// out, so the sweep cannot call it broken.
#[test]
fn an_underflowing_usize_is_outside_the_differential_by_name() {
    for (program, _) in OUTSIDE_THE_DIFFERENTIAL {
        assert!(
            corpus_dir().join(program).is_file(),
            "{program} is named outside the differential but is not a corpus program"
        );
        assert!(
            !platform_free_programs().contains(&program.to_string()),
            "{program} is named outside the differential but the sweep still enumerates it"
        );
        assert!(
            !DEFAULT_SUITE.contains(program),
            "{program} is outside the differential and cannot be in its default suite"
        );
    }
    let staged = stage();
    let javascript = vilan(&staged)
        .args(["run", "usize-underflow.vl"])
        .output()
        .expect("run the JS backend");
    assert!(
        javascript.status.success(),
        "the JS leg runs through the underflow: {}",
        String::from_utf8_lossy(&javascript.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        "-1\ntrue\ntrue\n0\n"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "usize-underflow.vl"])
        .output()
        .expect("run the native backend");
    let stderr = String::from_utf8_lossy(&native.stderr);
    assert!(
        !native.status.success() && stderr.contains("attempt to subtract with overflow"),
        "the native debug build panics on the subtraction, it does not print a value:\n\
         stdout: {}\nstderr: {stderr}",
        String::from_utf8_lossy(&native.stdout)
    );
}

/// N136 (R-g door (a)): negative zero prints `0` on BOTH backends — `print`
/// formats a number by the language's own conversion (`String(x)` on JS, the
/// one an i-string and `vilan_rt::js_number` use) where node's `console.log`
/// wrote `-0`. The program left `OUTSIDE_THE_DIFFERENTIAL` with the fix.
#[test]
fn negative_zero_prints_zero_on_both_backends() {
    let staged = stage();
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, "f64-print-negative-zero.vl");
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, "0\n0\n0\n", "{backend:?}");
    }
    assert_eq!(
        compare(&staged, "f64-print-negative-zero.vl"),
        Verdict::Identical
    );
}

/// N149: `print(value)` with `value: T` at a float or an integer instance
/// prints negative zero as `0` on both backends (the JS instance is wrapped
/// per instance), a string instance prints the string, and a struct field of
/// a generic type and an inferred closure parameter follow the same rule.
#[test]
fn n149_a_generic_print_of_negative_zero_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_n149_generic_print.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "fun show<T>(value: T) {\n",
            "\tprint(value);\n",
            "}\n",
            "\n",
            "struct Holder<T> {\n",
            "\tvalue: T,\n",
            "}\n",
            "\n",
            "fun shout<T>(holder: Holder<T>) {\n",
            "\tprint(holder.value);\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet zero = 0.0;\n",
            "\tshow(zero * -1.0);\n",
            "\tshow(-0.0f);\n",
            "\tshow(0 * -1);\n",
            "\tshow(\"text\");\n",
            "\tshout(Holder { value = zero * -1.0 });\n",
            "\t[0.0 * -1.0].for_each(|n| print(n));\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, "0\n0\n0\ntext\n0\n0\n", "{backend:?}");
    }
}

/// A blanket over a blanket (`RowFeed` over `DeltaFeed`, which a `ListCell`
/// has through `Source<List<T>>` and `DeltaSource<List<T>, SeqOp<T>>`): the
/// inner provider grounds its arguments one step deep, `List<T'>` in its own
/// binder, and the native emitter met `open_rows`'s element unbound — every
/// generic consumer of a `ListCell` (`std::ui`'s `each`) was refused. A cell
/// with one blanket between (`SignalCell<List<str>>`) always worked; both are
/// held here.
#[test]
fn a_blanket_over_a_blanket_binds_the_element_on_both_backends() {
    let staged = stage();
    let file = "native_probe_row_feed_over_list_cell.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::reactive::{ ListCell, RowFeed, Signal, SignalCell };\n",
            "\n",
            "fun opened<T, S: RowFeed<T>>(own source: S): i32 {\n",
            "\tlet instance = source.open_rows();\n",
            "\t(instance.snapshot)().len().as_i32()\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet numbers: ListCell<i32> = ListCell::of([1, 2, 3]);\n",
            "\tprint(opened(numbers));\n",
            "\tlet names: SignalCell<List<str>> = Signal::new([\"a\"]);\n",
            "\tprint(opened(names));\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, "3\n1\n", "{backend:?}");
    }
}

/// The same blanket chain over a cell built INSIDE a generic function, of that
/// function's own `T` (`ListCell<T>`, `SignalCell<List<T>>`): the providers
/// answer the receiver's `T`, still a generic where the impl is selected, and
/// selection skipped every generic answer as if it were a provider's own
/// unbound binder — so `open_rows`'s element stayed unbound and the native
/// emitter refused the instance. A generic component that keys rows of its own
/// (`std::ui::kit::virtual_list`'s window) is the shape; the instance's
/// substitution grounds the receiver's `T`.
#[test]
fn a_blanket_over_a_cell_of_a_generic_functions_own_parameter_binds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_row_feed_over_a_generic_cell.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::reactive::{ ListCell, RowFeed, Signal, SignalCell };\n",
            "\n",
            "fun opened<T, S: RowFeed<T>>(own source: S): i32 {\n",
            "\tlet instance = source.open_rows();\n",
            "\t(instance.snapshot)().len().as_i32()\n",
            "}\n",
            "\n",
            "fun counted<T>(items: List<T>): i32 {\n",
            "\tlet listed: ListCell<T> = ListCell::of(items);\n",
            "\tlet held: SignalCell<List<T>> = Signal::new(listed.get());\n",
            "\topened(listed) * 10 + opened(held)\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tprint(counted([1, 2, 3]));\n",
            "\tprint(counted([\"a\", \"b\"]));\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, "33\n22\n", "{backend:?}");
    }
}

/// A cell around a bare `None` under a written annotation: natively the `None`
/// names no `T`, and Rust took the cell's element from its first reader — a
/// generic one in `std::ui`'s `when` and `swap`, which could not settle it
/// (E0282), or none at all. The annotation is written, as it is for a cell
/// around an empty list (F74).
#[test]
fn a_cell_around_a_bare_none_is_typed_by_its_annotation_on_both_backends() {
    let staged = stage();
    let file = "native_probe_cell_around_none.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::shared::Shared;\n",
            "\n",
            "fun describe<T>(value: Option<T>): str {\n",
            "\tmatch value {\n",
            "\t\tSome(let _held) => \"some\",\n",
            "\t\tNone => \"none\",\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun held<T>(value: T): str {\n",
            "\tlet live: Shared<Option<T>> = Shared::new(None);\n",
            "\tlet before = describe(live.read());\n",
            "\tlive.write() = Some(value);\n",
            "\tbefore + \" \" + describe(live.read())\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tprint(held(7));\n",
            "\tprint(held(\"text\"));\n",
            "\tlet unread: Shared<Option<i32>> = Shared::new(None);\n",
            "\tprint(\"done\");\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, "none some\nnone some\ndone\n", "{backend:?}");
    }
}

/// F168: the context pass mints a hidden `Owner` parameter on a FUNCTION when
/// one candidate of a dispatch inside it reads the owner — `MaybeSignal`'s
/// reactive arm does — and a caller with no owner threads none to it. The
/// checker resolves the site per call (B737) and accepts the program;
/// JavaScript passes `undefined`; natively the INSTANCE a static argument
/// selects declares only the hidden parameters its body names, which is none,
/// so the call passes nothing and needs nothing. (It was refused by name.)
#[test]
fn f168_a_static_maybe_signal_through_a_generic_needs_no_owner_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f168_static_maybe_signal.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::reactive::MaybeSignal;\n",
            "\n",
            "fun shown<V: MaybeSignal<str>>(own value: V) {\n",
            "\tvalue.bind(|text: str| print(text));\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tshown(\"static\");\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, "static\n", "{backend:?}");
    }
}

/// F168: one program, its probe written beside the staged corpus, run on both
/// backends and held to `expected` on each.
fn f168_agrees(file: &str, source: &str, expected: &str) {
    let staged = stage();
    std::fs::write(staged.join(file), source).expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{backend:?}");
    }
}

/// A literal handed to a closure VALUE takes the closure's parameter type, not
/// the expectation around the call: `let x = half(3)` with `half: |i32| f64`
/// emitted `half(3.0f64)` natively — the literal took the call's `f64` result
/// type — and rustc refused the build (lane list-extents). Negated, nested in
/// an `f64` position, and beside a value argument of another type.
#[test]
fn a_literal_handed_to_a_closure_value_takes_the_parameters_type() {
    f168_agrees(
        "native_probe_closure_literal.vl",
        concat!(
            "import std::io::print;\n",
            "\n",
            "fun near(a: f64, b: f64): bool {\n",
            "\t(a - b).abs() < 1.0\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet half = |id: i32| id.as_f64() / 2.0;\n",
            "\tlet x = half(3);\n",
            "\tlet scaled = |count: usize, by: f64| count.as_f64() * by;\n",
            "\tprint(i\"{x} {half(-2)} {near(half(1000), 500.0)} {scaled(4, 1.5)}\");\n",
            "}\n",
        ),
        "1.5 -1 true 6\n",
    );
}

/// F168: ONE generic reached with a static argument and with a reactive one,
/// from code with an ambient owner and from code with none. Two instances: the
/// static one declares no hidden parameter, so the calls that hold an owner
/// pass none to it and the call from `main` needs none; the reactive one
/// declares the owner and is reached only where there is one. A forwarding
/// generic resolves the same way through its own instance.
#[test]
fn f168_one_generic_at_a_static_and_a_reactive_argument_with_and_without_an_owner() {
    f168_agrees(
        "native_probe_f168_static_and_reactive.vl",
        concat!(
            "import std::reactive::{MaybeSignal, Signal, SignalCell, comp};\n",
            "\n",
            "fun shown<V: MaybeSignal<str>>(own value: V) {\n",
            "\tvalue.bind(|text: str| print(text));\n",
            "}\n",
            "\n",
            "fun forwarded<V: MaybeSignal<str>>(own value: V) {\n",
            "\tshown(value);\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tshown(\"top\");\n",
            "\tforwarded(\"forwarded top\");\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tshown(\"inside\");\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tshown(cell);\n",
            "\t\tlet other: SignalCell<str> = Signal::new(\"forwarded signal\");\n",
            "\t\tforwarded(other);\n",
            "\t\tforwarded(\"forwarded inside\");\n",
            "\t});\n",
            "}\n",
        ),
        "top\nforwarded top\ninside\nsignal\nforwarded signal\nforwarded inside\n",
    );
}

/// F168, B737's shape: a trait DEFAULT method generic over `MaybeSignal`,
/// called on a concrete receiver and through a bounded one (`T: Labeled`).
/// Each default instance declares what its own binding reads.
#[test]
fn f168_a_trait_default_and_a_bounded_receiver_need_no_owner_for_a_static_value() {
    f168_agrees(
        "native_probe_f168_trait_default.vl",
        concat!(
            "import std::reactive::{MaybeSignal, Signal, SignalCell, comp};\n",
            "\n",
            "trait Labeled {\n",
            "\tfun name(self): str;\n",
            "\n",
            "\tfun label<V: MaybeSignal<str>>(self, own value: V) {\n",
            "\t\tlet name = self.name();\n",
            "\t\tvalue.bind(|text: str| print(i\"{name}: {text}\"));\n",
            "\t}\n",
            "}\n",
            "\n",
            "struct Badge {\n",
            "\tid: i32,\n",
            "}\n",
            "\n",
            "impl Badge with Labeled {\n",
            "\tfun name(self): str {\n",
            "\t\ti\"badge {self.id}\"\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun decorate<T: Labeled>(item: T) {\n",
            "\titem.label(\"decorated\");\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet badge = Badge { id = 1 };\n",
            "\tbadge.label(\"static\");\n",
            "\tdecorate(Badge { id = 2 });\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tBadge { id = 3 }.label(cell);\n",
            "\t\tdecorate(Badge { id = 4 });\n",
            "\t});\n",
            "}\n",
        ),
        "badge 1: static\nbadge 2: decorated\nbadge 3: signal\nbadge 4: decorated\n",
    );
}

/// F168: recursion. A recursive call reaches its own instance while that
/// instance is still being walked, so the emitter assumes what it declares and
/// walks the program again when the assumption fails (`vilan_rust::emit`).
/// The static instances only hand the owner to themselves and declare nothing
/// (the least answer: `main` calls them with no owner); the reactive ones read
/// it, which the first round assumed they did not — so this program is the one
/// that needs the second round, through self-recursion and through a mutual
/// recursion alike.
#[test]
fn f168_a_recursion_declares_the_owner_only_where_an_instance_reads_it() {
    f168_agrees(
        "native_probe_f168_recursion.vl",
        concat!(
            "import std::reactive::{MaybeSignal, Signal, SignalCell, comp};\n",
            "\n",
            "fun repeated<V: MaybeSignal<str>>(own value: V, times: i32) {\n",
            "\tif times > 1 {\n",
            "\t\trepeated(value, times - 1);\n",
            "\t} else {\n",
            "\t\tvalue.bind(|text: str| print(text));\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun ping<V: MaybeSignal<str>>(own value: V, times: i32) {\n",
            "\tif times > 0 {\n",
            "\t\tpong(value, times - 1);\n",
            "\t} else {\n",
            "\t\tvalue.bind(|text: str| print(i\"ping {text}\"));\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun pong<V: MaybeSignal<str>>(own value: V, times: i32) {\n",
            "\tping(value, times);\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\trepeated(\"static\", 3);\n",
            "\tping(\"static\", 2);\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\trepeated(cell, 2);\n",
            "\t\tlet other: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tping(other, 2);\n",
            "\t});\n",
            "}\n",
        ),
        "static\nping static\nsignal\nping signal\n",
    );
}

/// F168: a context other than the owner — a user-declared one, strict, read by
/// one impl of the trait a generic dispatches through. The instance at the
/// impl that reads nothing declares nothing, whether its caller holds the
/// context (inside `run`) or not (`main`).
#[test]
fn f168_a_user_declared_context_is_declared_per_instance_too() {
    f168_agrees(
        "native_probe_f168_user_context.vl",
        concat!(
            "import std::context::Context;\n",
            "\n",
            "let depth_context: Context<i32> = Context::new();\n",
            "\n",
            "trait Describe {\n",
            "\tfun describe(self): str;\n",
            "}\n",
            "\n",
            "impl i32 with Describe {\n",
            "\tfun describe(self): str {\n",
            "\t\ti\"plain {self}\"\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl bool with Describe {\n",
            "\tfun describe(self): str {\n",
            "\t\ti\"{self} at depth {depth_context.get()}\"\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun told<T: Describe>(value: T) {\n",
            "\tprint(value.describe());\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\ttold(3);\n",
            "\tdepth_context.run(2, || told(true));\n",
            "\tdepth_context.run(5, || told(4));\n",
            "}\n",
        ),
        "plain 3\ntrue at depth 2\nplain 4\n",
    );
}

/// F168: a closure inside the generic captures the hidden parameter its body
/// hands to the dispatch. At the static instance that argument is not passed,
/// so the closure does not capture the parameter and the instance does not
/// declare it; and a closure in `main` calling the generic reaches the same
/// instance it names.
#[test]
fn f168_a_closure_captures_the_owner_only_where_its_body_names_it() {
    f168_agrees(
        "native_probe_f168_closure.vl",
        concat!(
            "import std::reactive::{MaybeSignal, Signal, SignalCell, comp};\n",
            "\n",
            "fun later<V: MaybeSignal<str>>(own value: V) {\n",
            "\tlet go = |inner: V| inner.bind(|text: str| print(text));\n",
            "\tgo(value);\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlater(\"closure\");\n",
            "\tlet show = |text: str| later(text);\n",
            "\tshow(\"stored\");\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tlater(cell);\n",
            "\t});\n",
            "}\n",
        ),
        "closure\nstored\nsignal\n",
    );
}

/// F168: a `for` loop's implicit `next` is handed the context arguments the
/// pass threaded to it (`for_each_context_arguments`), and passes only those
/// the `next` instance declares — none at the static one, though the loop
/// stands where an owner is held.
#[test]
fn f168_a_for_loops_next_takes_only_the_contexts_its_instance_declares() {
    f168_agrees(
        "native_probe_f168_for_each.vl",
        concat!(
            "import std::iterator::Iterator;\n",
            "import std::reactive::{MaybeSignal, Signal, SignalCell, comp};\n",
            "\n",
            "struct Spoken<V> {\n",
            "\tvalue: Option<V>,\n",
            "}\n",
            "\n",
            "impl Spoken<type V: MaybeSignal<str>> with Iterator<i32> {\n",
            "\tfun next(&mut self): Option<i32> {\n",
            "\t\tmatch self.value.take() {\n",
            "\t\t\tSome(let value) => {\n",
            "\t\t\t\tvalue.bind(|text: str| print(text));\n",
            "\t\t\t\tSome(1)\n",
            "\t\t\t},\n",
            "\t\t\tNone => None,\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tlet inside = Spoken { value = Some(\"inside\") };\n",
            "\t\tfor count in inside {\n",
            "\t\t\tprint(count);\n",
            "\t\t}\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tlet bound = Spoken { value = Some(cell) };\n",
            "\t\tfor count in bound {\n",
            "\t\t\tprint(count);\n",
            "\t\t}\n",
            "\t});\n",
            "}\n",
        ),
        "inside\n1\nsignal\n1\n",
    );
}

/// F168: a `dyn` object's slot keeps the DECLARATION's signature — every
/// context any implementation reads (B617) — and forwards to the selected
/// implementation's instance only the hidden parameters that instance
/// declares.
#[test]
fn f168_a_dyn_slot_forwards_only_the_contexts_its_instance_declares() {
    f168_agrees(
        "native_probe_f168_dyn_slot.vl",
        concat!(
            "import std::reactive::{MaybeSignal, Signal, SignalCell, comp};\n",
            "\n",
            "trait Speaker {\n",
            "\tfun speak(own self);\n",
            "}\n",
            "\n",
            "struct Holder<V> {\n",
            "\tvalue: V,\n",
            "}\n",
            "\n",
            "impl Holder<type V: MaybeSignal<str>> with Speaker {\n",
            "\tfun speak(own self) {\n",
            "\t\tself.value.bind(|text: str| print(text));\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tlet speakers: List<dyn Speaker> = [Holder { value = \"static\" }, Holder { value = cell }];\n",
            "\t\tfor speaker in speakers {\n",
            "\t\t\tspeaker.speak();\n",
            "\t\t}\n",
            "\t});\n",
            "}\n",
        ),
        "static\nsignal\n",
    );
}

/// B740, the repro: `noted` dispatches to a SAFE `str` impl and a STRICT
/// `SignalCell` one, so its hidden parameter was strict for every instance,
/// and `main` handed `noted("top")` nothing: JavaScript printed `top: owned`
/// (a `Some(undefined)`), and the native emitter refused the call.
#[test]
fn b740_a_safe_read_behind_a_strict_candidate_answers_none_without_an_owner() {
    f168_agrees(
        "native_probe_b740_repro.vl",
        concat!(
            "import std::reactive::{Signal, SignalCell, comp, owner_scope};\n",
            "\n",
            "trait Note {\n",
            "\tfun note(own self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(own self) {\n",
            "\t\tmatch owner_scope.get_safe() {\n",
            "\t\t\tSome(_) => print(i\"{self}: owned\"),\n",
            "\t\t\tNone => print(i\"{self}: free\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl SignalCell<str> with Note {\n",
            "\tfun note(own self) {\n",
            "\t\tlet owner = owner_scope.get();\n",
            "\t\tprint(i\"{self.get()}: strict\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(own value: V) {\n",
            "\tvalue.note();\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tnoted(\"top\");\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tnoted(\"inside\");\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tnoted(cell);\n",
            "\t});\n",
            "}\n",
        ),
        "top: free\ninside: owned\nsignal: strict\n",
    );
}

/// B740: the safe candidate is called DIRECTLY from `main` and from under an
/// owner, and is a candidate of the mixed site in `noted` all the same — the
/// promotion that made it strict left `main` handing it nothing.
#[test]
fn b740_a_safe_candidate_called_directly_without_an_owner_answers_none() {
    f168_agrees(
        "native_probe_b740_direct.vl",
        concat!(
            "import std::reactive::{Signal, SignalCell, comp, owner_scope};\n",
            "\n",
            "trait Note {\n",
            "\tfun note(own self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(own self) {\n",
            "\t\tmatch owner_scope.get_safe() {\n",
            "\t\t\tSome(_) => print(i\"{self}: owned\"),\n",
            "\t\t\tNone => print(i\"{self}: free\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl SignalCell<str> with Note {\n",
            "\tfun note(own self) {\n",
            "\t\tlet owner = owner_scope.get();\n",
            "\t\tprint(i\"{self.get()}: strict\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(own value: V) {\n",
            "\tvalue.note();\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\t\"direct\".note();\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\t\"direct inside\".note();\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tnoted(cell);\n",
            "\t});\n",
            "}\n",
        ),
        "direct: free\ndirect inside: owned\nsignal: strict\n",
    );
}

/// B740: a generic forwarding to the dispatching one holds the `Option` too,
/// reached with and without an owner.
#[test]
fn b740_a_forwarding_generic_hands_on_the_option_it_holds() {
    f168_agrees(
        "native_probe_b740_forward.vl",
        concat!(
            "import std::reactive::{Signal, SignalCell, comp, owner_scope};\n",
            "\n",
            "trait Note {\n",
            "\tfun note(own self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(own self) {\n",
            "\t\tmatch owner_scope.get_safe() {\n",
            "\t\t\tSome(_) => print(i\"{self}: owned\"),\n",
            "\t\t\tNone => print(i\"{self}: free\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl SignalCell<str> with Note {\n",
            "\tfun note(own self) {\n",
            "\t\tlet owner = owner_scope.get();\n",
            "\t\tprint(i\"{self.get()}: strict\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(own value: V) {\n",
            "\tvalue.note();\n",
            "}\n",
            "\n",
            "fun forwarded<V: Note>(own value: V) {\n",
            "\tnoted(value);\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tforwarded(\"top\");\n",
            "\tlet (_, owner) = comp(|| {\n",
            "\t\tforwarded(\"inside\");\n",
            "\t\tlet cell: SignalCell<str> = Signal::new(\"signal\");\n",
            "\t\tforwarded(cell);\n",
            "\t});\n",
            "}\n",
        ),
        "top: free\ninside: owned\nsignal: strict\n",
    );
}

/// B740: a trait DEFAULT method that reads safely, an override of it that
/// reads strictly, and a generic over the trait reached with and without the
/// context.
#[test]
fn b740_a_trait_default_and_a_strict_override_of_it() {
    f168_agrees(
        "native_probe_b740_default.vl",
        concat!(
            "import std::context::Context;\n",
            "\n",
            "let depth_context: Context<i32> = Context::new();\n",
            "\n",
            "trait Describe {\n",
            "\tfun describe(self) {\n",
            "\t\tmatch depth_context.get_safe() {\n",
            "\t\t\tSome(let depth) => print(i\"default at depth {depth}\"),\n",
            "\t\t\tNone => print(\"default without depth\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "struct Plain {}\n",
            "\n",
            "struct Deep {}\n",
            "\n",
            "impl Plain with Describe {}\n",
            "\n",
            "impl Deep with Describe {\n",
            "\tfun describe(self) {\n",
            "\t\tprint(i\"deep at depth {depth_context.get()}\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun told<T: Describe>(value: T) {\n",
            "\tvalue.describe();\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\ttold(Plain {});\n",
            "\tdepth_context.run(2, || told(Plain {}));\n",
            "\tdepth_context.run(3, || told(Deep {}));\n",
            "}\n",
        ),
        "default without depth\ndefault at depth 2\ndeep at depth 3\n",
    );
}

/// B740, B737's shape: a trait default generic over the dispatching trait,
/// called on a concrete receiver and through a bounded one (`T: Labeled`),
/// with and without the context.
#[test]
fn b740_a_default_dispatching_through_a_bounded_receiver() {
    f168_agrees(
        "native_probe_b740_bounded.vl",
        concat!(
            "import std::context::Context;\n",
            "\n",
            "let depth_context: Context<i32> = Context::new();\n",
            "\n",
            "trait Note {\n",
            "\tfun note(self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(self) {\n",
            "\t\tmatch depth_context.get_safe() {\n",
            "\t\t\tSome(let depth) => print(i\"{self} at depth {depth}\"),\n",
            "\t\t\tNone => print(i\"{self} without depth\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl i32 with Note {\n",
            "\tfun note(self) {\n",
            "\t\tprint(i\"{self} at depth {depth_context.get()}\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "trait Labeled {\n",
            "\tfun label<V: Note>(self, value: V) {\n",
            "\t\tvalue.note();\n",
            "\t}\n",
            "}\n",
            "\n",
            "struct Badge {}\n",
            "\n",
            "impl Badge with Labeled {}\n",
            "\n",
            "fun decorate<T: Labeled, V: Note>(item: T, value: V) {\n",
            "\titem.label(value);\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tBadge {}.label(\"concrete\");\n",
            "\tdecorate(Badge {}, \"bounded\");\n",
            "\tdepth_context.run(2, || {\n",
            "\t\tBadge {}.label(\"concrete inside\");\n",
            "\t\tdecorate(Badge {}, \"bounded inside\");\n",
            "\t\tdecorate(Badge {}, 3);\n",
            "\t});\n",
            "}\n",
        ),
        "concrete without depth\nbounded without depth\nconcrete inside at depth 2\nbounded inside at depth 2\n3 at depth 2\n",
    );
}

/// B740: closures calling the generic — one made in `main` (no context: it
/// captures from its creator), two made under `run`.
#[test]
fn b740_a_closure_calling_the_generic_takes_its_creators_context() {
    f168_agrees(
        "native_probe_b740_closure.vl",
        concat!(
            "import std::context::Context;\n",
            "\n",
            "let depth_context: Context<i32> = Context::new();\n",
            "\n",
            "trait Note {\n",
            "\tfun note(self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(self) {\n",
            "\t\tmatch depth_context.get_safe() {\n",
            "\t\t\tSome(let depth) => print(i\"{self} at depth {depth}\"),\n",
            "\t\t\tNone => print(i\"{self} without depth\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl i32 with Note {\n",
            "\tfun note(self) {\n",
            "\t\tprint(i\"{self} at depth {depth_context.get()}\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(value: V) {\n",
            "\tvalue.note();\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet show = |text: str| noted(text);\n",
            "\tshow(\"top\");\n",
            "\tdepth_context.run(6, || {\n",
            "\t\tlet inner = |text: str| noted(text);\n",
            "\t\tinner(\"inside\");\n",
            "\t\tlet count = |value: i32| noted(value);\n",
            "\t\tcount(8);\n",
            "\t});\n",
            "}\n",
        ),
        "top without depth\ninside at depth 6\n8 at depth 6\n",
    );
}

/// B740: a user-declared context, and the same function — the generic's
/// instance and the safe impl itself — reached with and without it in one
/// program, in both orders.
#[test]
fn b740_one_function_reached_with_and_without_a_user_context() {
    f168_agrees(
        "native_probe_b740_user.vl",
        concat!(
            "import std::context::Context;\n",
            "\n",
            "let depth_context: Context<i32> = Context::new();\n",
            "\n",
            "trait Note {\n",
            "\tfun note(self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(self) {\n",
            "\t\tmatch depth_context.get_safe() {\n",
            "\t\t\tSome(let depth) => print(i\"{self} at depth {depth}\"),\n",
            "\t\t\tNone => print(i\"{self} without depth\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl i32 with Note {\n",
            "\tfun note(self) {\n",
            "\t\tprint(i\"{self} at depth {depth_context.get()}\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(value: V) {\n",
            "\tvalue.note();\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tnoted(\"top\");\n",
            "\t\"direct\".note();\n",
            "\tdepth_context.run(1, || {\n",
            "\t\tnoted(\"inside\");\n",
            "\t\t\"direct inside\".note();\n",
            "\t\tnoted(9);\n",
            "\t});\n",
            "\tnoted(\"top again\");\n",
            "}\n",
        ),
        "top without depth\ndirect without depth\ninside at depth 1\ndirect inside at depth 1\n9 at depth 1\ntop again without depth\n",
    );
}

/// B740: `turn_scope` is a context like any other, and takes the same rule.
#[test]
fn b740_turn_scope_shares_the_rule() {
    f168_agrees(
        "native_probe_b740_turn.vl",
        concat!(
            "import std::reactive::{batch, turn_scope};\n",
            "\n",
            "trait Note {\n",
            "\tfun note(self);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(self) {\n",
            "\t\tmatch turn_scope.get_safe() {\n",
            "\t\t\tSome(_) => print(i\"{self}: in a turn\"),\n",
            "\t\t\tNone => print(i\"{self}: no turn\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "impl i32 with Note {\n",
            "\tfun note(self) {\n",
            "\t\tlet turn = turn_scope.get();\n",
            "\t\tprint(i\"{self}: strict\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(value: V) {\n",
            "\tvalue.note();\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tnoted(\"top\");\n",
            "\tbatch(|| {\n",
            "\t\tnoted(\"inside\");\n",
            "\t\tnoted(3);\n",
            "\t});\n",
            "}\n",
        ),
        "top: no turn\ninside: in a turn\n3: strict\n",
    );
}

/// B740: the strict candidate is demoted to the `Option` by the mixed site; it
/// hands a strict helper (a direct call) and the closure it was given (an
/// injected call) the unwrapped value.
#[test]
fn b740_a_demoted_holder_unwraps_for_a_bare_callee_and_an_injected_call() {
    f168_agrees(
        "native_probe_b740_unwraps.vl",
        concat!(
            "import std::context::Context;\n",
            "\n",
            "let depth_context: Context<i32> = Context::new();\n",
            "\n",
            "trait Note {\n",
            "\tfun note(self, body: (sync || void) context depth_context);\n",
            "}\n",
            "\n",
            "impl str with Note {\n",
            "\tfun note(self, body: (sync || void) context depth_context) {\n",
            "\t\tmatch depth_context.get_safe() {\n",
            "\t\t\tSome(let depth) => print(i\"{self} at depth {depth}\"),\n",
            "\t\t\tNone => print(i\"{self} without depth\"),\n",
            "\t\t}\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun helper(value: i32) {\n",
            "\tprint(i\"{value} helped at depth {depth_context.get()}\");\n",
            "}\n",
            "\n",
            "impl i32 with Note {\n",
            "\tfun note(self, body: (sync || void) context depth_context) {\n",
            "\t\thelper(self);\n",
            "\t\tbody();\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun noted<V: Note>(value: V) {\n",
            "\tvalue.note(|| print(i\"body at depth {depth_context.get()}\"));\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tnoted(\"top\");\n",
            "\tdepth_context.run(1, || {\n",
            "\t\tnoted(\"inside\");\n",
            "\t\tnoted(2);\n",
            "\t});\n",
            "}\n",
        ),
        "top without depth\ninside at depth 1\n2 helped at depth 1\nbody at depth 1\n",
    );
}

/// B742: a trait whose defaults reach a `note` that `Deep` reads strictly —
/// through `self` (`announce`), another default (`herald`) and a bounded
/// generic handed `self` (`hand_off`) — with `Quiet` overriding `announce`,
/// forwarders one to three levels deep and a generic struct's method; `main`
/// is `body`. Each program below is accepted only since the refinement
/// resolves a default's `self` call per entry of the default.
fn b742_notes(body: &str) -> String {
    concat!(
        "import std::context::Context;\n",
        "\n",
        "let depth: Context<i32> = Context::new();\n",
        "\n",
        "trait Note {\n",
        "\tfun note(self);\n",
        "\n",
        "\tfun announce(self) {\n",
        "\t\tself.note();\n",
        "\t}\n",
        "\n",
        "\tfun herald(self) {\n",
        "\t\tself.announce();\n",
        "\t}\n",
        "\n",
        "\tfun hand_off(self) {\n",
        "\t\tannounced(self);\n",
        "\t}\n",
        "}\n",
        "\n",
        "struct Plain {}\n",
        "\n",
        "struct Deep {}\n",
        "\n",
        "struct Quiet {}\n",
        "\n",
        "impl Plain with Note {\n",
        "\tfun note(self) {\n",
        "\t\tprint(\"plain\");\n",
        "\t}\n",
        "}\n",
        "\n",
        "impl Deep with Note {\n",
        "\tfun note(self) {\n",
        "\t\tprint(i\"deep at {depth.get()}\");\n",
        "\t}\n",
        "}\n",
        "\n",
        "impl Quiet with Note {\n",
        "\tfun note(self) {\n",
        "\t\tprint(i\"quiet at {depth.get()}\");\n",
        "\t}\n",
        "\n",
        "\tfun announce(self) {\n",
        "\t\tprint(\"quiet\");\n",
        "\t}\n",
        "}\n",
        "\n",
        "fun announced<T: Note>(item: T) {\n",
        "\titem.announce();\n",
        "}\n",
        "\n",
        "fun relayed<T: Note>(item: T) {\n",
        "\tannounced(item);\n",
        "}\n",
        "\n",
        "fun forwarded<T: Note>(item: T) {\n",
        "\trelayed(item);\n",
        "}\n",
        "\n",
        "struct Holder<T: Note> {\n",
        "\titem: T,\n",
        "}\n",
        "\n",
        "impl Holder<type T: Note> {\n",
        "\tfun show(self) {\n",
        "\t\tself.item.announce();\n",
        "\t}\n",
        "}\n",
        "\n",
        "fun main() {\n",
    )
    .to_string()
        + body
        + "}\n"
}

/// B742: the repro (a default reached through a bounded generic) and the
/// one-level form (the default on a concrete receiver).
#[test]
fn b742_a_default_reached_through_a_bounded_generic_runs_on_both_backends() {
    f168_agrees(
        "native_probe_b742_repro.vl",
        &b742_notes(concat!(
            "\tannounced(Plain {});\n",
            "\tdepth.run(5, || announced(Deep {}));\n",
            "\tPlain {}.announce();\n",
            "\tdepth.run(6, || Deep {}.announce());\n",
        )),
        "plain\ndeep at 5\nplain\ndeep at 6\n",
    );
}

/// B742: three levels of forwarding, and a generic struct's method.
#[test]
fn b742_forwarded_defaults_run_on_both_backends() {
    f168_agrees(
        "native_probe_b742_forwarded.vl",
        &b742_notes(concat!(
            "\tforwarded(Plain {});\n",
            "\tdepth.run(5, || forwarded(Deep {}));\n",
            "\tHolder { item = Plain {} }.show();\n",
            "\tdepth.run(6, || Holder { item = Deep {} }.show());\n",
        )),
        "plain\ndeep at 5\nplain\ndeep at 6\n",
    );
}

/// B742: a default calling a default, and a default handing `self` to a
/// bounded generic.
#[test]
fn b742_defaults_calling_defaults_run_on_both_backends() {
    f168_agrees(
        "native_probe_b742_defaults.vl",
        &b742_notes(concat!(
            "\tPlain {}.herald();\n",
            "\tdepth.run(5, || Deep {}.herald());\n",
            "\tPlain {}.hand_off();\n",
            "\tdepth.run(6, || Deep {}.hand_off());\n",
        )),
        "plain\ndeep at 5\nplain\ndeep at 6\n",
    );
}

/// B742: `Quiet` overrides `announce`, so neither `herald`'s `self.announce()`
/// nor `announced`'s `item.announce()` reaches its strict `note`.
#[test]
fn b742_an_override_between_two_defaults_runs_on_both_backends() {
    f168_agrees(
        "native_probe_b742_override.vl",
        &b742_notes(concat!(
            "\tQuiet {}.herald();\n",
            "\tannounced(Quiet {});\n",
            "\tdepth.run(5, || Deep {}.herald());\n",
        )),
        "quiet\nquiet\ndeep at 5\n",
    );
}

/// B739: `Weak::get` — a VIEW of the cell's value, `Option<&T> borrows self` —
/// natively, and the three collection cells' `peek`, which lend their own
/// value through it: `ListCell` (before and after a write), `HashMapCell`,
/// `HashSetCell`, and a direct `match` on a weak handle's view reading two
/// fields of a struct in place. It was refused by name (`WeakGet`).
#[test]
fn b739_a_weak_view_and_every_cells_peek_read_in_place_on_both_backends() {
    f168_agrees(
        "native_probe_b739_weak_get.vl",
        concat!(
            "import std::hash_map::HashMap;\n",
            "import std::hash_set::HashSet;\n",
            "import std::reactive::{HashMapCell, HashSetCell, ListCell};\n",
            "import std::shared::Shared;\n",
            "\n",
            "struct Pair {\n",
            "\tleft: i32,\n",
            "\tright: str,\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet rows: ListCell<i32> = ListCell::of([4, 5, 6]);\n",
            "\tprint(rows.peek(|list: &List<i32>| list.len()));\n",
            "\tprint(rows.peek(|list: &List<i32>| list[1]));\n",
            "\trows.push(7);\n",
            "\tprint(rows.peek(|list: &List<i32>| list[3]));\n",
            "\tlet ages: HashMapCell<str, i32> = HashMapCell::new();\n",
            "\tages.insert(\"ada\", 36);\n",
            "\tprint(ages.peek(|map: &HashMap<str, i32>| map.len()));\n",
            "\tlet online: HashSetCell<str> = HashSetCell::new();\n",
            "\tonline.insert(\"ada\");\n",
            "\tprint(online.peek(|set: &HashSet<str>| set.contains(\"ada\")));\n",
            "\tlet cell: Shared<Pair> = Shared::new(Pair { left = 1, right = \"one\" });\n",
            "\tlet weak = cell.downgrade();\n",
            "\tmatch weak.get() {\n",
            "\t\tSome(let pair) => print(i\"{pair.left} {pair.right}\"),\n",
            "\t\tNone => print(\"gone\"),\n",
            "\t}\n",
            "}\n",
        ),
        "3\n5\n7\n1\ntrue\n1 one\n",
    );
}

/// The whole platform-free corpus, under `VILAN_NATIVE_DIFFERENTIAL=1`.
///
/// It prints the census — refused / identical — because that census IS the
/// slice's number, and a reader who runs this wants to see it move.
#[test]
fn every_platform_free_program_is_identical_or_named() {
    if std::env::var_os("VILAN_NATIVE_DIFFERENTIAL").is_none() {
        eprintln!(
            "skipped: set VILAN_NATIVE_DIFFERENTIAL=1 to sweep the whole corpus \
             (rustc is ~1 s per program)"
        );
        return;
    }
    let staged = stage();
    let programs = platform_free_programs();
    let mut identical_programs: Vec<String> = Vec::new();
    let mut refused: Vec<(String, String)> = Vec::new();
    let mut broken = Vec::new();
    for program in &programs {
        match compare(&staged, program) {
            Verdict::Identical => identical_programs.push(program.clone()),
            Verdict::Refused(reason) => refused.push((program.clone(), reason)),
            Verdict::Broken(detail) => broken.push(format!("{program}: {detail}")),
        }
    }
    eprintln!(
        "native differential: {} enumerated, {} identical, {} refused by name, {} broken",
        programs.len(),
        identical_programs.len(),
        refused.len(),
        broken.len()
    );
    for (program, reason) in &refused {
        eprintln!("  refused  {program}: {reason}");
    }
    for program in &identical_programs {
        eprintln!("  identical  {program}");
    }
    assert!(
        broken.is_empty(),
        "programs the native backend ACCEPTED and then got wrong:\n{}",
        broken.join("\n")
    );
}

/// `native-apps.md`'s own probe — **the differential this pin was written to
/// become** (F20).
///
/// It was a named-gap pin for two slices. S1a's wall was `SignalCell<i32>`, a
/// generic type; S1b removed every wall it named and recorded the host type
/// `Hash`. F20 built `Hash` (`vilan_rt::Hash`, the `CanonicalHash`/`HashEq`
/// intrinsics and `JSON.stringify`'s own renderer), and behind it stood
/// `std::reactive`'s three glue bindings (`__guarded`, `__with_finally`,
/// `queueMicrotask`) and five move/copy defects the program was the first to
/// reach: `Shared::write()` as a place, a `Shared` binding read twice, a `move`
/// closure taking a capture the frame still needs, a `match` leg destructuring a
/// place the body reads afterwards, and a boxed binding pushed through a COPY of
/// its value (which printed `0 0` against the JS backend's `2 2`).
///
/// So the assertion is now the claim rather than the gap: the paper's probe
/// prints the same bytes as a native binary and as a JS one.
#[test]
fn the_probes_board_program_is_byte_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_board.vl"), BOARD_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_board.vl"),
        Verdict::Identical,
        "`native-apps.md`'s board probe is the native path's exit; it must print the same bytes \
         on both backends"
    );
}

/// The four lowering classes a `std::http` server program reaches and no corpus
/// program does (F20, found by lane native-b-39 while building the HTTP
/// runtime).
///
/// They are pinned as ONE probe rather than four because they are one shape —
/// an aggregate that holds a callback — seen from four sides, and because the
/// program that found them is not in the corpus, so the whole-set gate cannot
/// see any of them. In order: a struct field declared `async |T| U` (the type is
/// `Rc<dyn Fn(T) -> Boxed<U>>` and a SYNC literal landing in it is wrapped,
/// which is `Server::builder()`'s default handler); a field holding an `Option`
/// of a closure, which defeats the derived `PartialEq` exactly as a bare closure
/// field does; an ENUM payload holding a closure, which `ensure_enum` guarded
/// neither for equality nor for rendering; and a non-`Copy` field read off a
/// `&`-loaned receiver, which is a MOVE out of a shared reference where
/// `clone_sites` elided rule 1's copy.
#[test]
fn an_aggregate_holding_a_callback_compiles_the_same_way_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_callbacks.vl"), CALLBACK_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_callbacks.vl"),
        Verdict::Identical,
        "an aggregate holding a callback must compile and print identically on both backends"
    );
}

const CALLBACK_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    // A struct field declared `async |T| U`, plus an `Option` of a closure.
    "struct Server {\n",
    "\thandler: async |i32| str,\n",
    "\ton_close: Option<|| void>,\n",
    "\tname: str,\n",
    "}\n",
    "\n",
    "impl Server {\n",
    "\tfun builder(): Server {\n",
    // A SYNC literal in the async field — the wrap.
    "\t\tServer { handler = |n| { \"default\" }, on_close = None, name = \"s\" }\n",
    "\t}\n",
    "\n",
    "\tasync fun serve(self, n: i32): str {\n",
    "\t\tawait (self.handler)(n)\n",
    "\t}\n",
    "}\n",
    "\n",
    // An enum PAYLOAD holding a closure.
    "enum Body {\n",
    "\tFixed(str),\n",
    "\tStream(|| str),\n",
    "}\n",
    "\n",
    "fun render(body: Body): str {\n",
    "\tmatch body {\n",
    "\t\tBody::Fixed(let text) => text,\n",
    "\t\tBody::Stream(let make) => make(),\n",
    "\t}\n",
    "}\n",
    "\n",
    // A non-`Copy` field read off a loaned receiver.
    "struct Builder { body: str, items: List<i32> }\n",
    "\n",
    "impl Builder {\n",
    "\tfun build(self): Builder {\n",
    "\t\tBuilder { body = self.body, items = self.items }\n",
    "\t}\n",
    "}\n",
    "\n",
    "async fun main() {\n",
    "\tlet server = Server::builder();\n",
    "\tprint(await server.serve(1));\n",
    "\tlet custom = Server { handler = |n| { i\"n={n}\" }, on_close = None, name = \"c\" };\n",
    "\tprint(await custom.serve(7));\n",
    "\tprint(render(Body::Fixed(\"fixed\")));\n",
    "\tprint(render(Body::Stream(|| { \"streamed\" })));\n",
    "\tlet builder = Builder { body = \"b\", items = [1, 2] };\n",
    "\tlet copy = builder.build();\n",
    "\tprint(copy.body);\n",
    "\tprint(copy.items.len());\n",
    "}\n",
);

/// A `lazy` parameter defers, memoizes and FORWARDS the same way on both
/// backends (F20; `lazy.md` §1).
///
/// The corpus covers the feature well — thirteen programs reach a `lazy`
/// parameter, which is the whole `Option`/`Result` combinator surface since
/// A103 — but every one of them reaches it through a combinator whose argument
/// is a plain value, so none of them can tell a deferral from an eager
/// evaluation. This probe can: the argument counts its own evaluations and the
/// program prints the counter, so an emitter that forced at the call site prints
/// different numbers rather than the same ones.
#[test]
fn a_lazy_parameter_defers_and_memoizes_the_same_way_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_lazy.vl"), LAZY_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_lazy.vl"),
        Verdict::Identical,
        "a `lazy` parameter must defer, memoize and forward identically on both backends"
    );
}

const LAZY_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "mut evaluations = 0;\n",
    "\n",
    "fun costly(): str {\n",
    "\tevaluations = evaluations + 1;\n",
    "\ti\"built {evaluations}\"\n",
    "}\n",
    "\n",
    // The argument is never read, so the thunk never runs.
    "fun ignore(lazy message: str): i32 { 1 }\n",
    // Read TWICE: one evaluation, two reads.
    "fun twice(lazy message: str): str {\n",
    "\tlet first = message;\n",
    "\tlet second = message;\n",
    "\ti\"{first}/{second}\"\n",
    "}\n",
    // A FORWARD: the cell travels as-is, so the chain memoizes once.
    "fun forwards(lazy message: str): str { twice(message) }\n",
    "\n",
    "fun main() {\n",
    "\tprint(ignore(costly()));\n",
    "\tprint(evaluations);\n",
    "\tprint(twice(costly()));\n",
    "\tprint(evaluations);\n",
    "\tprint(forwards(costly()));\n",
    "\tprint(evaluations);\n",
    // A literal in the same position still works, and so does a value the
    // callee reads on only one of two paths.
    "\tprint(twice(\"plain\"));\n",
    "\tprint(evaluations);\n",
    // A103's own customers: `unwrap_or`'s fallback is `lazy`, so the `Some`
    // path never builds it and the `None` path does.
    "\tlet present: Option<usize> = Some(3);\n",
    "\tprint(present.unwrap_or(costly().len()));\n",
    "\tprint(evaluations);\n",
    "\tlet absent: Option<usize> = None;\n",
    "\tprint(absent.unwrap_or(costly().len()));\n",
    "\tprint(evaluations);\n",
    "}\n",
);

/// native-ui.md §12: a TYPED element lowers to its builder's method chain
/// before either backend sees it, so both run the same calls in the same
/// order — attributes in source order, a bare attribute, text and expression
/// children, a nested typed element, a `const` one.
#[test]
fn a_typed_element_builds_the_same_chain_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_typed_element.vl"),
        TYPED_ELEMENT_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_typed_element.vl"),
        Verdict::Identical,
        "a typed element must lower to the same chain on both backends"
    );
}

const TYPED_ELEMENT_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Row {\n",
    "\tlog: str,\n",
    "}\n",
    "\n",
    "impl Row {\n",
    "\tfun gap(self, value: i32): Row {\n",
    "\t\tRow { log = self.log + i\" gap={value}\" }\n",
    "\t}\n",
    "\tfun wrap(self): Row {\n",
    "\t\tRow { log = self.log + \" wrap\" }\n",
    "\t}\n",
    "\tfun child(self, value: str): Row {\n",
    "\t\tRow { log = self.log + \" child=\" + value }\n",
    "\t}\n",
    "}\n",
    "\n",
    "struct Column {\n",
    "\tlog: str,\n",
    "}\n",
    "\n",
    "impl Column {\n",
    "\tfun child(self, value: Row): Column {\n",
    "\t\tColumn { log = self.log + \" [\" + value.log + \"]\" }\n",
    "\t}\n",
    "}\n",
    "\n",
    "[element]\n",
    "fun row(): Row {\n",
    "\tRow { log = \"row\" }\n",
    "}\n",
    "\n",
    "[element]\n",
    "fun column(): Column {\n",
    "\tColumn { log = \"column\" }\n",
    "}\n",
    "\n",
    "const let folded = <row gap(3)>\"k\"</row>;\n",
    "\n",
    "fun main() {\n",
    "\tlet b = \"bee\";\n",
    "\tprint(<row wrap gap(8) wrap>\"a\"{b}</row>.log);\n",
    "\tprint(<column><row gap(1) />{<row wrap>\"x\"</row>}</column>.log);\n",
    "\tprint(folded.log);\n",
    "}\n",
);

/// The canonical key, as the JS backend's `__hash` computes it (F20): a
/// primitive keys as ITSELF and an aggregate keys as its `JSON.stringify` text,
/// so the four `Hash` arms are the four JS primitive kinds and nothing else.
///
/// Every stock `impl Hashable` in `std::hash` is exercised through a `Map` key,
/// because keying is the only thing a `Hash` is for and a wrong canonicalisation
/// shows up as a lookup that misses or a duplicate that collides — not as a
/// printed value. The `1` / `"1"` pair is the case a naive
/// canonicalise-to-a-string would get wrong: two DIFFERENT JS primitives, so two
/// different keys.
#[test]
fn a_canonical_hash_keys_the_same_values_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_hash.vl"), HASH_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_hash.vl"),
        Verdict::Identical,
        "a canonical hash must key the same values on both backends"
    );
}

const HASH_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::hash_map::HashMap;\n",
    "import std::hash_set::HashSet;\n",
    "\n",
    "[derive(Hashable, PartialEq)]\n",
    "struct Point { x: i32, y: i32 }\n",
    "\n",
    "fun main() {\n",
    // A string key and an integer key that render the same: two JS primitives,
    // two keys.
    "\tmut mixed: HashMap<str, i32> = HashMap::new();\n",
    "\tmixed.insert(\"1\", 10);\n",
    "\tmixed.insert(\"one\", 11);\n",
    "\tprint(mixed.len());\n",
    "\tprint(mixed.get(\"1\"));\n",
    "\tmut numbers: HashMap<i32, str> = HashMap::new();\n",
    "\tnumbers.insert(1, \"one\");\n",
    "\tnumbers.insert(2, \"two\");\n",
    "\tnumbers.insert(1, \"uno\");\n",
    "\tprint(numbers.len());\n",
    "\tprint(numbers.get(1));\n",
    // A re-insert keeps the ORIGINAL position, as a JS `Map` does.
    "\tfor key in numbers.keys() { print(key); }\n",
    // `bool` and `f64` keys — the other two primitive arms.
    "\tmut flags: HashMap<bool, i32> = HashMap::new();\n",
    "\tflags.insert(true, 1);\n",
    "\tflags.insert(false, 0);\n",
    "\tprint(flags.get(true));\n",
    "\tprint(flags.contains_key(false));\n",
    "\tmut reals: HashMap<f64, str> = HashMap::new();\n",
    "\treals.insert(1.5, \"half\");\n",
    "\treals.insert(0.0, \"zero\");\n",
    "\tprint(reals.get(1.5));\n",
    "\tprint(reals.len());\n",
    // An AGGREGATE key: `[derive(Hashable)]` canonicalises through
    // `JSON.stringify`, so two equal points are one key and a different one is
    // its own.
    "\tmut points: HashMap<Point, str> = HashMap::new();\n",
    "\tpoints.insert(Point { x = 1, y = 2 }, \"a\");\n",
    "\tpoints.insert(Point { x = 1, y = 2 }, \"b\");\n",
    "\tpoints.insert(Point { x = 2, y = 1 }, \"c\");\n",
    "\tprint(points.len());\n",
    "\tprint(points.get(Point { x = 1, y = 2 }));\n",
    // A `List` key — `impl List<T: Hashable> with Hashable`.
    "\tmut lists: HashMap<List<i32>, str> = HashMap::new();\n",
    "\tlists.insert([1, 2], \"twelve\");\n",
    "\tprint(lists.get([1, 2]));\n",
    "\tprint(lists.get([2, 1]));\n",
    // A `Set`, which keys the same way.
    "\tmut words: HashSet<str> = HashSet::new();\n",
    "\twords.insert(\"a\");\n",
    "\twords.insert(\"a\");\n",
    "\twords.insert(\"b\");\n",
    "\tprint(words.len());\n",
    "\tprint(words.contains(\"b\"));\n",
    "\tprint(words.contains(\"z\"));\n",
    "}\n",
);

/// A138 S0 (`reactive-maps-sets.md` §6.1, I10): insertion order is the contract
/// of `HashMap` and `HashSet`, and the case the overwrite pin above does not
/// reach is a key REMOVED and inserted again — it goes to the END, on both
/// backends, as a JS `Map` puts it. The native map keeps a tombstone where the
/// key stood, so a runtime that revived the tombstone (or a compaction that
/// re-slotted it) would print the key back in its old place; the walks below
/// print the order after each step, with a removal at the front, in the middle
/// and of the last key, then a churn through the same key that leaves a hole
/// behind every pass.
#[test]
fn a_removed_and_reinserted_key_goes_to_the_end_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_reinsert.vl"),
        REINSERT_ORDER_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_reinsert.vl"),
        Verdict::Identical,
        "a removed and re-inserted key must go to the end on both backends"
    );
}

const REINSERT_ORDER_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::hash_map::HashMap;\n",
    "import std::hash_set::HashSet;\n",
    "\n",
    "fun main() {\n",
    "\tmut map: HashMap<str, i32> = HashMap::new();\n",
    "\tmap.insert(\"a\", 1);\n",
    "\tmap.insert(\"b\", 2);\n",
    "\tmap.insert(\"c\", 3);\n",
    // The front leaves and comes back: the end.
    "\tmap.remove(\"a\");\n",
    "\tmap.insert(\"a\", 10);\n",
    "\tprint(map.keys());\n",
    // The middle.
    "\tmap.remove(\"c\");\n",
    "\tmap.insert(\"d\", 4);\n",
    "\tmap.insert(\"c\", 30);\n",
    "\tprint(map.keys());\n",
    "\tprint(map.values());\n",
    // The last key, out and back: nothing moves.
    "\tmap.remove(\"c\");\n",
    "\tmap.insert(\"c\", 31);\n",
    "\tprint(map.entries());\n",
    // A churn through one key, with another arriving between passes.
    "\tmut pass = 0;\n",
    "\tfor pass < 3 {\n",
    "\t\tmap.remove(\"b\");\n",
    "\t\tmap.insert(\"e\", pass);\n",
    "\t\tmap.remove(\"e\");\n",
    "\t\tmap.insert(\"b\", pass);\n",
    "\t\tpass += 1;\n",
    "\t}\n",
    "\tprint(map.keys());\n",
    "\tprint(map.len());\n",
    // The set's members, the same way.
    "\tmut set: HashSet<i32> = [3, 1, 2].to_set();\n",
    "\tset.remove(3);\n",
    "\tset.insert(3);\n",
    "\tset.insert(1);\n",
    "\tprint(set.values());\n",
    "\tset.remove(2);\n",
    "\tset.insert(4);\n",
    "\tset.insert(2);\n",
    "\tprint(set.values());\n",
    "}\n",
);

/// I9 / Q8: `HashMap` and `HashSet` equality is ORDER-INSENSITIVE on both
/// backends — the same keys with equal values (the same members), whatever the
/// insertion order. The native runtime's own `PartialEq for Map` is
/// order-SENSITIVE and must stay unreachable: `==` goes through std's
/// `impl .. with PartialEq`, and so does a derived `PartialEq` over a struct
/// holding a map, and a map of maps compares its values through the same impl.
/// Each line pairs an order-only difference (equal) with a value, a size or a
/// member difference (unequal).
#[test]
fn i9_hash_collection_equality_is_order_insensitive_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_hash_eq.vl"), HASH_EQUALITY_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_hash_eq.vl"),
        Verdict::Identical,
        "map and set equality must ignore insertion order on both backends"
    );
}

const HASH_EQUALITY_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::hash_map::HashMap;\n",
    "import std::hash_set::HashSet;\n",
    "\n",
    "[derive(PartialEq)]\n",
    "struct Holder {\n",
    "\tscores: HashMap<str, i32>,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut a: HashMap<str, i32> = HashMap::new();\n",
    "\ta.insert(\"x\", 1);\n",
    "\ta.insert(\"y\", 2);\n",
    "\tmut b: HashMap<str, i32> = HashMap::new();\n",
    "\tb.insert(\"y\", 2);\n",
    "\tb.insert(\"x\", 1);\n",
    "\tprint(a == b);\n",
    "\tb.insert(\"y\", 3);\n",
    "\tprint(a == b);\n",
    "\tprint(a != b);\n",
    "\tmut c: HashMap<str, i32> = HashMap::new();\n",
    "\tc.insert(\"x\", 1);\n",
    "\tprint(a == c);\n",
    "\tc.insert(\"z\", 2);\n",
    "\tprint(a == c);\n",
    "\tprint(Holder { scores = a } == Holder { scores = [(\"y\", 2), (\"x\", 1)].to_map() });\n",
    "\tprint(Holder { scores = a } == Holder { scores = c });\n",
    "\tlet s: HashSet<i32> = [1, 2, 3].to_set();\n",
    "\tprint(s == [3, 2, 1].to_set());\n",
    "\tprint(s == [3, 2].to_set());\n",
    "\tprint(s == [3, 2, 4].to_set());\n",
    "\tmut nested: HashMap<str, HashMap<str, i32>> = HashMap::new();\n",
    "\tnested.insert(\"a\", a);\n",
    "\tmut other: HashMap<str, HashMap<str, i32>> = HashMap::new();\n",
    "\tother.insert(\"a\", [(\"y\", 2), (\"x\", 1)].to_map());\n",
    "\tprint(nested == other);\n",
    "}\n",
);

/// A142 S4 and S5: the collection pipes on both backends — the operators' and
/// the boundary conversions' seeded random walks against an oracle recomputed
/// after every step (the same walks as `inference/collections.rs`'s), and the
/// following shapes: `map` over a
/// returned pipe and a returned source, `flatten`, `filter_map(|m| m)` and
/// `any(|m| m.is_pending())` over `Option`-valued sources, and the element
/// runs' owners released on leave, re-run and disposal.
#[test]
fn a142_collection_pipes_build_the_same_on_both_backends() {
    let staged = stage();
    for (name, program) in [
        (
            "native_probe_collection_walk.vl",
            include_str!("native/collection_walk.vl"),
        ),
        (
            "native_probe_collection_follow.vl",
            include_str!("native/collection_follow.vl"),
        ),
        (
            "native_probe_conversion_walk.vl",
            include_str!("native/conversion_walk.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        assert_eq!(
            compare(&staged, name),
            Verdict::Identical,
            "{name}: a collection pipe must build and answer the same on both backends"
        );
    }
}

/// A138 S1 and S2: `HashMapCell`, `HashSetCell` and the map operators on both backends —
/// their seeded random walks (`inference/maps.rs` runs the same programs on JS),
/// checked against a plain `HashMap`/`HashSet` after every write: the collection
/// and its order, a mirror replayed from the drained ops, every watched key's
/// handle and how often it woke — plus `keys()`, a set pipe, and a `HashMapEntry`'s
/// `set(Some(v))`/`set(None)` writes. `HashSetCell`, `SetOp` and `keys()` were
/// refused natively until F72 (a variant of the one-parameter, BOUNDED
/// `SetOp<T: Hashable>` was typed as a bare trait object).
#[test]
fn a138_map_and_set_cells_build_the_same_on_both_backends() {
    let staged = stage();
    for (name, program, what) in [
        (
            "native_probe_map_walk.vl",
            include_str!("native/map_walk.vl"),
            "a HashMapCell",
        ),
        // A138 S2: the map operators' walk.
        (
            "native_probe_map_operator_walk.vl",
            include_str!("native/map_operator_walk.vl"),
            "the map operators",
        ),
        (
            "native_probe_set_walk.vl",
            include_str!("native/set_walk.vl"),
            "a HashSetCell",
        ),
        (
            "native_probe_map_keys_pipe.vl",
            include_str!("native/map_keys_pipe.vl"),
            "`keys()` and `values()`",
        ),
        (
            "native_probe_map_entry_writes.vl",
            include_str!("native/map_entry_writes.vl"),
            "a HashMapEntry's writes",
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        assert_eq!(
            compare(&staged, name),
            Verdict::Identical,
            "{what} must build and answer the same on both backends"
        );
    }
}

/// F23: a context-threaded hidden parameter is typed from the flavour the
/// CONTEXT PASS recorded, and one program carries both readings.
///
/// The parameter is deliberately record-less (no `parameters` entry, no span, no
/// type — editing-dx.md §19.3), so the Rust emitter, which must write a type
/// down, used to re-derive the flavour from the arguments every call site passes
/// — a worklist that had to connect clause-typed parameters to every closure
/// literal that can land there, and that fell back on the strict reading when
/// nothing settled. `context.rs` knows the answer where it MINTS the parameter:
/// a node holds the bare value when its provider is strict or a `run` closure,
/// and `Option<T>` otherwise.
///
/// The probe puts a safe reader (`peek`, which `get_safe`s) and a strict one
/// (`strict_report`, which `get`s and then calls `peek`) in one program, so the
/// two flavours are asserted against each other rather than one at a time: a
/// record that is uniformly wrong, or uniformly right for the wrong reason,
/// cannot pass both halves. Flipping the recorded bool swaps the two signatures,
/// which is what makes this non-vacuous.
#[test]
fn a_context_threaded_parameter_is_typed_from_the_recorded_flavour() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_context_flavour.vl"),
        CONTEXT_PROBE,
    )
    .expect("write the probe program");
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_context_flavour.vl",
        ])
        .output()
        .expect("build the probe");
    assert!(
        emitted.status.success(),
        "the context-flavour probe was refused:\n{}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let source = String::from_utf8_lossy(&emitted.stdout);
    let signature = |prefix: &str| -> String {
        source
            .lines()
            .find(|line| line.starts_with(&format!("fn {prefix}")))
            .unwrap_or_else(|| panic!("no `fn {prefix}..` in the emitted source:\n{source}"))
            .to_string()
    };
    // The safe region's parameter carries the `Option`; the strict region's
    // carries the value, because `run` hands it one.
    let safe = signature("peek_");
    assert!(
        safe.contains(": Option<i32>"),
        "a `get_safe`-reachable region's hidden parameter must be `Option<i32>`: {safe}"
    );
    let strict = signature("strict_report_");
    assert!(
        strict.contains(": i32") && !strict.contains(": Option<i32>"),
        "a strict region's hidden parameter must be the bare value: {strict}"
    );
    // And the program means the same thing on both backends, which is what the
    // types have to be right FOR.
    assert_eq!(
        compare(&staged, "native_probe_context_flavour.vl"),
        Verdict::Identical,
        "the context-threaded program must agree on both backends"
    );
}

/// Both context flavours in one program: `peek` is safe (it `get_safe`s, so its
/// hidden parameter is an `Option`), `strict_report` is strict (it `get`s, so
/// `run` hands it the bare value) and calls `peek`, which is the covered→safe
/// boundary that `Some`-wraps.
const CONTEXT_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::context::Context;\n",
    "import std::option::Option::{ Some, None };\n",
    "\n",
    "let current: Context<i32> = Context::new();\n",
    "\n",
    "fun peek(): str {\n",
    "\tmatch current.get_safe() {\n",
    "\t\tSome(let value) => i\"peeked {value}\",\n",
    "\t\tNone => \"nothing\",\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun strict_report() {\n",
    "\tlet value = current.get();\n",
    "\tprint(i\"strict {value}\");\n",
    "\tprint(peek());\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(peek());\n",
    "\tcurrent.run(9, || {\n",
    "\t\tstrict_report();\n",
    "\t});\n",
    "\tprint(peek());\n",
    "}\n",
);

/// M151 + M137: one node threading its context into many calls passes ONE
/// shared read entity (M137), and the native backend's last-use walk exempts a
/// hidden parameter's reads (M151) — so no threaded read is ever a move, and
/// every one hands on a copy of the handle. A list context makes a move
/// observable to rustc (a second read of a moved `Vec` is E0382), and the calls
/// sit in sequence, in both arms of an `if`, in a loop and last.
#[test]
fn m151_a_context_threaded_into_many_calls_copies_every_read_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_m151_shared_context_read.vl"),
        SHARED_CONTEXT_READ,
    )
    .expect("write the probe program");
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_m151_shared_context_read.vl",
        ])
        .output()
        .expect("build the probe");
    assert!(
        emitted.status.success(),
        "the shared-context probe was refused:\n{}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let source = String::from_utf8_lossy(&emitted.stdout);
    let relay = source
        .split("\nfn ")
        .find(|function| function.starts_with("relay_"))
        .unwrap_or_else(|| panic!("no `fn relay_..` in the emitted source:\n{source}"));
    let hidden = relay
        .split("mut context_")
        .nth(1)
        .and_then(|rest| rest.split(':').next())
        .unwrap_or_else(|| panic!("no hidden parameter in `relay`:\n{relay}"));
    let copied = format!("(context_{hidden}).clone()");
    assert_eq!(
        relay.matches(&copied).count(),
        5,
        "each of the five threaded reads copies the handle:\n{relay}"
    );
    assert_eq!(
        compare(&staged, "native_probe_m151_shared_context_read.vl"),
        Verdict::Identical,
        "the program must agree on both backends"
    );
}

const SHARED_CONTEXT_READ: &str = concat!(
    "import std::io::print;\n",
    "import std::context::Context;\n",
    "import std::display::Display;\n",
    "\n",
    "let current: Context<List<str>> = Context::new();\n",
    "\n",
    "fun needy(tag: str) {\n",
    "\tlet held = current.get();\n",
    "\tprint(tag + \" \" + held.len().to_string());\n",
    "}\n",
    "\n",
    "fun relay(times: i32) {\n",
    "\tneedy(\"first\");\n",
    "\tif times > 1 {\n",
    "\t\tneedy(\"then\");\n",
    "\t} else {\n",
    "\t\tneedy(\"else\");\n",
    "\t}\n",
    "\tfor tag in [\"loop\", \"again\"] {\n",
    "\t\tneedy(tag);\n",
    "\t}\n",
    "\tneedy(\"last\");\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tcurrent.run([\"a\", \"b\"], || {\n",
    "\t\trelay(2);\n",
    "\t});\n",
    "}\n",
);

/// A destructuring `let` means the same thing on both backends (F18).
///
/// `std::http`'s response loop is what wanted it — `for header in
/// response.headers { let (name, value) = header; .. }` — and the emitter
/// refused the form by name. It is not an HTTP construct, so it is pinned as
/// what it is: a tuple pattern in a `let`, nested, with a wildcard, over a
/// binding and over a loop binder.
#[test]
fn a_destructuring_let_is_byte_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_destructure.vl"),
        DESTRUCTURE_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_destructure.vl"),
        Verdict::Identical,
        "a destructuring `let` must mean the same thing on both backends"
    );
}

const DESTRUCTURE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tlet pair = (1, \"one\");\n",
    "\tlet (number, word) = pair;\n",
    "\tprint(number);\n",
    "\tprint(word);\n",
    "\tlet nested = ((2, 3), \"two\");\n",
    "\tlet ((left, right), label) = nested;\n",
    "\tprint(left + right);\n",
    "\tprint(label);\n",
    "\tlet (_, kept) = pair;\n",
    "\tprint(kept);\n",
    "\tlet rows = [(1, \"a\"), (2, \"b\")];\n",
    "\tfor row in rows {\n",
    "\t\tlet (index, name) = row;\n",
    "\t\tprint(i\"{index}={name}\");\n",
    "\t}\n",
    "}\n",
);

/// B709: a guard clause's captures outlive it natively. A guard whose `else`
/// diverges (R15) — or an else-less `if` whose then-block does (B187) —
/// publishes its captures to the rest of the block, and the emission had been
/// `if let Some(x) = .. {} else { break; }`, so every read below the guard
/// named a binding rustc had never seen (E0425) where node printed the value.
/// It kept `std::reactive::lens` off the native backend. One probe per shape,
/// each asserting node's bytes on both backends.
fn assert_guard_probe(file: &str, source: &str, expected: &str) {
    let staged = stage();
    std::fs::write(staged.join(file), source).expect("write the probe program");
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string()),
        "{file}: a guard's captures must reach the rest of the block on both backends"
    );
}

#[test]
fn b709_a_guard_that_returns_keeps_its_binding_natively() {
    assert_guard_probe(
        "native_probe_b709_guard_ret.vl",
        concat!(
            "import std::{ io::print, option::Option::{ self, None, Some } };\n",
            "\n",
            "fun doubled(value: Option<i32>) {\n",
            "\tvalue is Some(let found) else ret;\n",
            "\tprint(found * 2);\n",
            "}\n",
            "\n",
            "fun shout(value: Option<str>): str {\n",
            "\tvalue is Some(let text) else ret \"none\";\n",
            "\ttext + \"!\"\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tdoubled(Some(21));\n",
            "\tdoubled(None);\n",
            "\tprint(shout(Some(\"hi\")));\n",
            "\tprint(shout(None));\n",
            "}\n",
            "\n",
            "main();\n",
        ),
        "42\nhi!\nnone\n",
    );
}

#[test]
fn b709_a_guard_that_breaks_keeps_its_binding_natively() {
    assert_guard_probe(
        "native_probe_b709_guard_break.vl",
        concat!(
            "import std::{ io::print, option::Option::{ self, None, Some } };\n",
            "\n",
            "fun until_none(values: List<Option<i32>>): i32 {\n",
            "\tmut total = 0;\n",
            "\tfor value in values {\n",
            "\t\tvalue is Some(let found) else jump break;\n",
            "\t\ttotal = total + found;\n",
            "\t}\n",
            "\ttotal\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tprint(until_none([Some(1), Some(2), None, Some(10)]));\n",
            "}\n",
            "\n",
            "main();\n",
        ),
        "3\n",
    );
}

#[test]
fn b709_a_guard_that_continues_keeps_its_binding_natively() {
    assert_guard_probe(
        "native_probe_b709_guard_continue.vl",
        concat!(
            "import std::{ io::print, option::Option::{ self, None, Some } };\n",
            "\n",
            "fun main() {\n",
            "\tmut total = 0;\n",
            "\tfor value in [Some(\"a\"), None, Some(\"b\")] {\n",
            "\t\tvalue is Some(let text) else jump continue;\n",
            "\t\tprint(text + \"?\");\n",
            "\t\ttotal = total + text.len();\n",
            "\t}\n",
            "\tprint(total);\n",
            "}\n",
            "\n",
            "main();\n",
        ),
        "a?\nb?\n2\n",
    );
}

#[test]
fn b709_a_tuple_and_a_nested_pattern_guard_keep_their_bindings_natively() {
    assert_guard_probe(
        "native_probe_b709_guard_tuple.vl",
        concat!(
            "import std::{ io::print, option::Option::{ self, None, Some } };\n",
            "\n",
            "fun pair_sum(value: Option<(i32, str)>) {\n",
            "\tvalue is Some((let number, let label)) else ret;\n",
            "\tprint(i\"{label}={number + 1}\");\n",
            "}\n",
            "\n",
            "fun inner(value: Option<Option<i32>>): i32 {\n",
            "\tvalue is Some(Some(let found)) else ret -1;\n",
            "\tfound\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tpair_sum(Some((3, \"three\")));\n",
            "\tpair_sum(None);\n",
            "\tprint(inner(Some(Some(7))));\n",
            "\tprint(inner(Some(None)));\n",
            "}\n",
            "\n",
            "main();\n",
        ),
        "three=4\n7\n-1\n",
    );
}

#[test]
fn b709_a_guard_in_a_closure_keeps_its_binding_natively() {
    assert_guard_probe(
        "native_probe_b709_guard_closure.vl",
        concat!(
            "import std::{ io::print, option::Option::{ self, None, Some } };\n",
            "\n",
            "fun main() {\n",
            "\tlet offset = 100;\n",
            "\tlet report = |value: Option<i32>| {\n",
            "\t\tvalue is Some(let found) else ret;\n",
            "\t\tprint(found + offset);\n",
            "\t};\n",
            "\treport(Some(1));\n",
            "\treport(None);\n",
            "\treport(Some(2));\n",
            "}\n",
            "\n",
            "main();\n",
        ),
        "101\n102\n",
    );
}

/// The shapes that are no single `let … else`: a chain of tests (a let-chain
/// whose captures are lifted out of its arm), a `then` branch that runs before
/// the continuation, a `mut` capture the continuation rebinds, and B187's
/// negated else-less `if`.
#[test]
fn b709_a_chained_a_then_and_a_negated_guard_keep_their_bindings_natively() {
    assert_guard_probe(
        "native_probe_b709_guard_shapes.vl",
        concat!(
            "import std::{ io::print, option::Option::{ self, None, Some } };\n",
            "\n",
            "fun chained(left: Option<i32>, right: Option<i32>) {\n",
            "\tleft is Some(let a) && a > 0 && right is Some(let b) else ret;\n",
            "\tprint(a + b);\n",
            "}\n",
            "\n",
            "fun then_form(value: Option<i32>) {\n",
            "\tvalue is Some(let found) then print(found) else ret;\n",
            "\tprint(found + 1);\n",
            "}\n",
            "\n",
            "fun rebound(value: Option<i32>) {\n",
            "\tvalue is Some(mut count) else ret;\n",
            "\tcount = count + 10;\n",
            "\tprint(count);\n",
            "}\n",
            "\n",
            "fun negated(left: Option<i32>, right: Option<i32>): i32 {\n",
            "\tif !(left is Some(let x) && right is Some(let y)) {\n",
            "\t\tret -1;\n",
            "\t}\n",
            "\tx * y\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tchained(Some(1), Some(2));\n",
            "\tchained(Some(-1), Some(2));\n",
            "\tchained(Some(1), None);\n",
            "\tthen_form(Some(7));\n",
            "\tthen_form(None);\n",
            "\trebound(Some(1));\n",
            "\tprint(negated(Some(3), Some(4)));\n",
            "\tprint(negated(None, Some(4)));\n",
            "}\n",
            "\n",
            "main();\n",
        ),
        "3\n7\n8\n11\n12\n-1\n",
    );
}

/// B569 S1: assignment keeps every position whose value is discarded — a
/// statement, a block's tail, a `match` arm, a closure's expression body and
/// a `then`/`else` branch of a statement — and those positions mean the same
/// thing on both backends.
#[test]
fn b569_assignment_in_a_discarded_position_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b569_discarded_assignment.vl"),
        B569_DISCARDED_ASSIGNMENT_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b569_discarded_assignment.vl"),
        Verdict::Identical,
        "an assignment where its value is discarded must run the same on both backends"
    );
}

const B569_DISCARDED_ASSIGNMENT_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tmut x = 0;\n",
    "\tx = 1;\n",
    "\tx += 1;\n",
    "\tlet unit = { x = x * 10 };\n",
    "\tprint(x);\n",
    "\tmatch x {\n",
    "\t\t20 => x = 3,\n",
    "\t\t_ => x = 4,\n",
    "\t}\n",
    "\tprint(x);\n",
    "\tmut total = 0;\n",
    "\tfor v in [5, 6] {\n",
    "\t\t[v].for_each(|w| total += w);\n",
    "\t}\n",
    "\tprint(total);\n",
    "\tx > 2 then x = 7 else x = 8;\n",
    "\tprint(x);\n",
    "\tx == 0 else x = 9;\n",
    "\tprint(x);\n",
    "}\n",
);

/// B569 S2: labelled tuples mean the same on both backends — a literal
/// matched BY NAME stores in its type's order and evaluates as written (the
/// two calls print in written order), a label reads and writes its slot, the
/// one-slot tuple, a spread that concatenates labels, a join matched by name,
/// a mapped tuple's labels and a reconcile that drops them.
#[test]
fn b569_labelled_tuples_are_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b569_labels.vl"),
        B569_LABELS_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b569_labels.vl"),
        Verdict::Identical,
        "a labelled tuple must mean the same thing on both backends"
    );
}

const B569_LABELS_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun say(label: str, value: f64): f64 {\n",
    "\tprint(label);\n",
    "\tvalue\n",
    "}\n",
    "\n",
    "fun pick(first: bool): (x: i32, y: i32) {\n",
    "\tfirst then (x = 1, y = 2) else (y = 3, x = 4)\n",
    "}\n",
    "\n",
    "fun plain(pair: (f64, f64)): f64 {\n",
    "\tpair.0 - pair.1\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet point: (x: f64, y: f64) = (y = say(\"y\", 7), x = say(\"x\", 5));\n",
    "\tprint(i\"{point.x} {point.y} {point.0}\");\n",
    "\tmut m: (a: i32, b: i32) = (1, 2);\n",
    "\tm.b = 10;\n",
    "\tm.a += 1;\n",
    "\tprint(m.a + m.b);\n",
    "\tlet one = (x = 5);\n",
    "\tprint(one.x);\n",
    "\tlet s = (..m, c = 3);\n",
    "\tprint(s.c + s.b);\n",
    "\tprint(pick(false).x);\n",
    "\tprint(plain(point));\n",
    "\tlet rows = [(x = 1, y = 2), (y = 3, x = 4)];\n",
    "\tprint(rows[1].x);\n",
    "\tlet nested: (outer: (left: i32, right: i32), tag: str) = (tag = \"t\", outer = (right = 4, left = 3));\n",
    "\tprint(i\"{nested.outer.left} {nested.outer.right} {nested.tag}\");\n",
    "}\n",
);

/// B569 §6.3: labels are erased at monomorphization — one generic function
/// called with a labelled and an unlabelled tuple of the same slot types is
/// ONE native instance.
#[test]
fn b569_labels_never_split_a_native_instance() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b569_mono.vl"),
        concat!(
            "import std::io::print;\n",
            "\n",
            "fun first<T, U>(pair: (T, U)): T {\n",
            "\tpair.0\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet labelled: (x: i32, y: i32) = (x = 1, y = 2);\n",
            "\tlet plain: (i32, i32) = (3, 4);\n",
            "\tprint(first(labelled));\n",
            "\tprint(first(plain));\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    let built = vilan(&staged)
        .args(["build", "--backend", "rust", "native_probe_b569_mono.vl"])
        .output()
        .expect("build natively");
    assert!(
        built.status.success(),
        "the native leg did not build:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let emitted =
        std::fs::read_to_string(staged.join("dist/native/native_probe_b569_mono/src/main.rs"))
            .expect("the emitted crate's main.rs");
    let instances = emitted.matches("fn first_").count();
    assert_eq!(
        instances, 1,
        "a labelled and an unlabelled `(i32, i32)` are one instance of `first`:\n{emitted}"
    );
}

/// B569 S4: named arguments through a spread parameter — collected into the
/// labelled literal and matched by name, evaluated as written — mean the
/// same on both backends, beside a fixed parameter, a one-slot pack, a
/// positional call and a spread of a labelled binding.
#[test]
fn b569_named_arguments_are_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b569_named_arguments.vl"),
        concat!(
            "import std::io::print;\n",
            "\n",
            "fun say(label: str, value: f64): f64 {\n",
            "\tprint(label);\n",
            "\tvalue\n",
            "}\n",
            "\n",
            "fun draw(...at: (x: f64, y: f64)): f64 {\n",
            "\tat.x * 10 + at.y\n",
            "}\n",
            "\n",
            "fun tagged(tag: str, ...at: (x: i32, y: i32)): str {\n",
            "\ti\"{tag}: {at.x},{at.y}\"\n",
            "}\n",
            "\n",
            "fun one(...only: (x: i32)): i32 {\n",
            "\tonly.x\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tprint(draw(1, 2));\n",
            "\tprint(draw(x = 1, y = 2));\n",
            "\tprint(draw(y = say(\"y\", 2), x = say(\"x\", 1)));\n",
            "\tlet q: (x: f64, y: f64) = (x = 3, y = 4);\n",
            "\tprint(draw(..q));\n",
            "\tprint(tagged(\"p\", y = 6, x = 5));\n",
            "\tprint(one(x = 7));\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b569_named_arguments.vl"),
        Verdict::Identical,
        "named arguments must mean the same thing on both backends"
    );
}

/// B571: every row of type-ascription.md §2.3 — a literal, an empty list, a
/// `None` and a generic result taking the ascribed type; an erasure to `dyn`
/// (a value, a `match` of two types, a place still read after); a bare trait
/// checked with the concrete type kept; a named function and a tuple variant
/// re-typed as closures; a closure literal adopting the ascribed modes;
/// `Never` yielding — plus the copies rule 1 owes through an ascription, the
/// precedence rows, a chain ascribed per stage and an ascription after a
/// block-like brace, and a labelled tuple (B569) matched by name, labelled
/// in one slot, or labelled from positions. Natively an open value (an empty list, a bare `None`) is
/// written through a typed block, and the copy and the erasure both land on
/// the value, as at an annotated binding.
#[test]
fn b571_every_ascription_row_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b571.vl"), B571_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b571.vl"),
        Verdict::Identical,
        "an ascription must mean the same thing on both backends"
    );
}

const B571_PROBE: &str = concat!(
    "import std::io::{print, panic};\n",
    "import std::reactive::{SignalCell, Pipe, Source, Flow};\n",
    "\n",
    "trait Shape {\n",
    "\tfun area(self): i32;\n",
    "}\n",
    "\n",
    "struct Square {\n",
    "\tside: i32,\n",
    "}\n",
    "\n",
    "struct Strip {\n",
    "\tlength: i32,\n",
    "}\n",
    "\n",
    "impl Square with Shape {\n",
    "\tfun area(self): i32 {\n",
    "\t\tself.side * self.side\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Strip with Shape {\n",
    "\tfun area(self): i32 {\n",
    "\t\tself.length\n",
    "\t}\n",
    "}\n",
    "\n",
    "struct Point {\n",
    "\tx: i32,\n",
    "\ty: i32,\n",
    "}\n",
    "\n",
    "fun make<T>(): List<T> {\n",
    "\t[]\n",
    "}\n",
    "\n",
    "fun measure(text: str): i32 {\n",
    "\ttext.len().as_i32()\n",
    "}\n",
    "\n",
    "fun apply(f: |i32| Option<i32>, value: i32): Option<i32> {\n",
    "\tf(value)\n",
    "}\n",
    "\n",
    "fun keep(own items: List<i32>): List<i32> {\n",
    "\tmut kept = items;\n",
    "\tkept.push(99);\n",
    "\tkept\n",
    "}\n",
    "\n",
    "fun echo(items: List<i32>): List<i32> {\n",
    "\titems as List<i32>\n",
    "}\n",
    "\n",
    "fun show(shape: dyn Shape): i32 {\n",
    "\tshape.area()\n",
    "}\n",
    "\n",
    "fun each(f: |&str| void) {\n",
    "\tlet word = \"abc\";\n",
    "\tf(&word);\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(5 as f64 / 2.0);\n",
    "\tlet words = [] as List<str>;\n",
    "\tprint(words.len());\n",
    "\tlet nothing = None as Option<i32>;\n",
    "\tprint(nothing.is_none());\n",
    "\tlet made = make() as List<str>;\n",
    "\tprint(made.len());\n",
    "\tlet cell = SignalCell::new([1, 2, 3] as List<usize>);\n",
    "\tprint(cell.get().len());\n",
    "\tlet one = Square { side = 3 } as dyn Shape;\n",
    "\tprint(one.area());\n",
    "\tlet wide = true;\n",
    "\tlet picked = match wide {\n",
    "\t\ttrue => Square { side = 2 },\n",
    "\t\tfalse => Strip { length = 5 },\n",
    "\t} as dyn Shape;\n",
    "\tprint(picked.area());\n",
    "\tlet square = Square { side = 4 };\n",
    "\tlet erased = square as dyn Shape;\n",
    "\tprint(erased.area());\n",
    "\tprint(square.side);\n",
    "\tlet counter = SignalCell::new(3);\n",
    "\tlet doubled = counter.derive(|value| value * 2) as Pipe<i32>;\n",
    "\tprint(doubled.sample());\n",
    "\tlet state = match wide {\n",
    "\t\ttrue => Source::constant(1),\n",
    "\t\tfalse => counter.derive(|value| value + 1),\n",
    "\t} as dyn Flow<i32>;\n",
    "\tlet _ = state;\n",
    "\tlet typed = measure as |str| i32;\n",
    "\tprint(typed(\"hello\"));\n",
    "\tlet wrap = Some as |i32| Option<i32>;\n",
    "\tprint(wrap(3).unwrap_or(0));\n",
    "\tprint(apply(Some as |i32| Option<i32>, 9).unwrap_or(0));\n",
    "\teach((|text| print(text.len())) as |&str| void);\n",
    "\tprint(wide then 4 else panic(\"unreachable\") as i32);\n",
    "\tmut xs = [1, 2];\n",
    "\tmut ys = xs as List<i32>;\n",
    "\tys.push(3);\n",
    "\tprint(xs.len());\n",
    "\tprint(ys.len());\n",
    "\tlet kept = keep(xs as List<i32>);\n",
    "\tprint(xs.len());\n",
    "\tprint(kept.len());\n",
    "\tmut back = echo(xs);\n",
    "\tback.push(5);\n",
    "\tprint(xs.len());\n",
    "\tlet p = Point { x = 1, y = 2 };\n",
    "\tmut q = p as Point;\n",
    "\tq.x = 10;\n",
    "\tprint(p.x);\n",
    "\tprint((p as Point).y);\n",
    "\tprint(1.5 + 2 as f64);\n",
    "\tprint(-xs.len().as_i32() as i32);\n",
    "\tlet limit: usize = 10;\n",
    "\tprint(xs.len() as usize < limit);\n",
    "\tprint(Some(4) as Option<i32> is Some(let v) && v == 4);\n",
    "\tlet count = [\"a\", \"bb\", \"ccc\"] as List<str>\n",
    "\t\t.map(|word| word.len()) as List<usize>\n",
    "\t\t.filter(|length| length > 1) as List<usize>\n",
    "\t\t.len() as usize;\n",
    "\tprint(count);\n",
    "\tprint(if wide { 7 } else { 8 } as usize);\n",
    "\tprint(show(Square { side = 5 } as Square));\n",
    "\tprint(show(Square { side = 6 } as Shape));\n",
    "\tlet named = (x = 1, y = 2) as (y: i32, x: i32);\n",
    "\tprint(named.0 + named.x * 10);\n",
    "\tlet one = (x = 5) as (x: i32);\n",
    "\tprint((3, 4) as (w: i32, h: i32).h + one.x);\n",
    "}\n",
);

/// F41: a field named `self`, `super` or `crate` builds natively.
///
/// Vilan's `self` and `super` are contextual, so they are legal field names
/// and the JS backend always ran them; the emitter spelled them `r#self` /
/// `r#super`, and rustc refuses a PATH keyword raw. They are mangled instead
/// (`self` → `self_`), and a field ALREADY spelled `self_` sits beside
/// them in the probe so the mangling is shown injective: one more `_` for
/// every name in the family, never a collision. Every site the name reaches is
/// here — the declaration, a literal, a read, a write, a compound write, a
/// method body through `self.self`, the derived `PartialEq` and `Json`, the
/// printed struct, and a closure-holding struct's hand-written `PartialEq`.
#[test]
fn a_field_named_by_a_path_keyword_builds_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_path_keywords.vl"),
        PATH_KEYWORD_FIELD_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_path_keywords.vl"),
        Verdict::Identical,
        "a field named `self`/`super`/`crate` must build and print identically on both backends"
    );
}

const PATH_KEYWORD_FIELD_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "[derive(Json, PartialEq)]\n",
    "struct Node {\n",
    "\tself: i32,\n",
    "\tsuper: str,\n",
    "\tself_: i32,\n",
    "\tcrate: bool,\n",
    "}\n",
    "\n",
    "struct Hook {\n",
    "\tself: || i32,\n",
    "\tsuper: i32,\n",
    "}\n",
    "\n",
    "impl Node {\n",
    "\tfun total(self): i32 {\n",
    "\t\tself.self + self.self_\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut node = Node { self = 1, super = \"up\", self_ = 10, crate = true };\n",
    "\tnode.self = node.self + 1;\n",
    "\tnode.self_ += node.self;\n",
    "\tprint(i\"{node.self} {node.super} {node.self_} {node.crate} {node.total()}\");\n",
    "\tprint(node);\n",
    "\tprint(node.to_json());\n",
    "\tlet hook = Hook { self = || 7, super = 8 };\n",
    "\tlet call = hook.self;\n",
    "\tprint(call() + hook.super);\n",
    "\tlet copy = Node { self = 5, super = \"s\", self_ = 6, crate = false };\n",
    "\tprint(copy == node);\n",
    "\tprint(copy.self == 5 && copy.super == \"s\");\n",
    "}\n",
);

/// F42: `KeyedCell` builds natively — every writer, the op log read back as
/// the wire's `Delta`s, the `Source` view, the keyed lookup and the wholesale
/// `set`.
///
/// It was refused whole, for `Map`'s unbound `V`, at `KeyedCell::new`'s
/// `positions = Shared::new(Map::new())`. The field's type names both of
/// `Map`'s arguments, and a generic call closes its open bindings from the
/// position it fills — but `Shared::new` is an INTRINSIC, and its argument
/// was rendered under the expectation for the intrinsic's RESULT: `Map<K, V>`
/// matched against `Shared<Map<Hash, usize>>` closed nothing. Each argument
/// of an intrinsic now takes the expectation its intrinsic gives it — the
/// `Shared`'s element for `Shared::new`'s value, nothing for a receiver or
/// an operand, which the result says nothing about.
#[test]
fn a_keyed_cell_builds_and_journals_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_keyed_cell.vl"), KEYED_CELL_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_keyed_cell.vl"),
        Verdict::Identical,
        "`KeyedCell` must build natively and journal the same deltas as node"
    );
}

const KEYED_CELL_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::Source;\n",
    "import std::rpc::KeyedCell;\n",
    "import std::wire::{ Delta, Keyed };\n",
    "\n",
    "struct Row {\n",
    "\tid: i32,\n",
    "\tlabel: str,\n",
    "}\n",
    "\n",
    "impl Row with Keyed<i32> {\n",
    "\tfun key(self): i32 {\n",
    "\t\tself.id\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun describe(delta: Delta<i32, Row>): str {\n",
    "\tmatch delta {\n",
    "\t\tDelta::Reset(let rows) => i\"reset {rows.len()}\",\n",
    "\t\tDelta::Insert(let key, let row, let at) => i\"insert {key} {row.label} at {at}\",\n",
    "\t\tDelta::Update(let key, let row) => i\"update {key} {row.label}\",\n",
    "\t\tDelta::Remove(let key) => i\"remove {key}\",\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun labels(rows: List<Row>): str {\n",
    "\tmut joined = \"\";\n",
    "\tfor row in rows {\n",
    "\t\tjoined = joined + row.label + \";\";\n",
    "\t}\n",
    "\tjoined\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet cell: KeyedCell<i32, Row> = KeyedCell<i32, Row>::new([Row { id = 1, label = \"one\" }]);\n",
    "\tlet cursor = cell.cursor();\n",
    "\tcell.insert(Row { id = 2, label = \"two\" });\n",
    "\tcell.insert(Row { id = 3, label = \"three\" });\n",
    "\tcell.update(2, |&mut row| {\n",
    "\t\trow.label = \"TWO\";\n",
    "\t});\n",
    "\tcell.remove(1);\n",
    "\tcell.insert(Row { id = 3, label = \"THREE\" });\n",
    "\tfor delta in cell.since(cursor) {\n",
    "\t\tprint(describe(delta));\n",
    "\t}\n",
    "\tprint(labels(cell.get()));\n",
    "\tmatch cell.locate(3) {\n",
    "\t\tSome(let found) => print(i\"3 at {found.0}: {found.1.label}\"),\n",
    "\t\tNone => print(\"3 missing\"),\n",
    "\t}\n",
    "\tcell.set([Row { id = 9, label = \"nine\" }]);\n",
    "\tprint(labels(cell.get()));\n",
    "\tfor delta in cell.since(cursor) {\n",
    "\t\tprint(describe(delta));\n",
    "\t}\n",
    "}\n",
);

/// F44: a closure stored where nothing names its type is the counted
/// `dyn Fn` its vilan type renders as — including one pushed into the list it
/// READS.
///
/// `Shared::new([])` gives Rust's inference nothing, so the first closure
/// pushed decided the element type: its own anonymous one. A second closure
/// was then "a different closure", and a closure that reads the list it is
/// pushed into was "a cyclic type of infinite size" — the closure's type held
/// the list that held the closure. Every closure literal is now built AS
/// `Rc<dyn Fn(..) -> _>`, so the element type is the one the vilan type
/// names. The three shapes: a self-reading closure beside a second one in a
/// `Shared<List<..>>`, two closures grown into an empty `List`, and an
/// `Option` holding a closure that reads the cell holding the option.
#[test]
fn a_closure_stored_in_what_it_reads_builds_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_stored_closure.vl"),
        STORED_CLOSURE_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_stored_closure.vl"),
        Verdict::Identical,
        "a closure stored in a collection it reads must build and answer the same on both backends"
    );
}

const STORED_CLOSURE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "\n",
    "fun main() {\n",
    "\t// A closure pushed into the very list it reads, then a second closure.\n",
    "\tlet cell: Shared<List<|| usize>> = Shared::new([]);\n",
    "\tlet same = cell;\n",
    "\tcell.write().push(|| same.read().len());\n",
    "\tcell.write().push(|| 40);\n",
    "\tmut total: usize = 0;\n",
    "\tfor call in cell.read() {\n",
    "\t\ttotal += call();\n",
    "\t}\n",
    "\tprint(total);\n",
    "\n",
    "\t// A plain list of two different closures, built empty and grown.\n",
    "\tmut steps: List<|i32| i32> = [];\n",
    "\tsteps.push(|n| n + 1);\n",
    "\tsteps.push(|n| n * 10);\n",
    "\tmut value = 1;\n",
    "\tfor step in steps {\n",
    "\t\tvalue = step(value);\n",
    "\t}\n",
    "\tprint(value);\n",
    "\n",
    "\t// An `Option` holding a closure that reads the cell holding the option.\n",
    "\tlet hook: Shared<Option<|| str>> = Shared::new(None);\n",
    "\tlet seen = hook;\n",
    "\thook.write() = Some(|| if seen.read().is_some() { \"set\" } else { \"unset\" });\n",
    "\tmatch hook.read() {\n",
    "\t\tSome(let call) => print(call()),\n",
    "\t\tNone => print(\"none\"),\n",
    "\t}\n",
    "}\n",
);

/// F46: an argument that hands the RECEIVER's binding on by value copies it,
/// because the receiver's loan outlives every argument.
///
/// `source.on_settle(pulling(source, observer))` — `std::reactive`'s
/// `subscribe_pulling`, which reactive-42 wrote as two statements to dodge
/// this. The last-use pass walked the receiver first, so the argument's read
/// was the binding's last use and MOVED it while `&source` was live (rustc
/// E0505; E0382 behind F35's hoist for a `&mut` receiver). A loaned bare
/// place is now walked after the call's other arguments, so the argument
/// copies. Four shapes, each the binding's last use: a `&self` method, a
/// `&mut self` method (F35's hoist), a trait default, and the std shape
/// through a generic bound.
#[test]
fn an_argument_handing_on_the_borrowed_receiver_copies_it_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_loaned_receiver.vl"),
        LOANED_RECEIVER_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_loaned_receiver.vl"),
        Verdict::Identical,
        "an argument moving the borrowed receiver must build and print identically"
    );
}

const LOANED_RECEIVER_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Counter {\n",
    "\thits: List<i32>,\n",
    "}\n",
    "\n",
    "impl Counter {\n",
    "\tfun absorb(self, other: Counter): i32 {\n",
    "\t\tself.hits.len().as_i32() + other.hits.len().as_i32()\n",
    "\t}\n",
    "\n",
    "\tfun grow(&mut self, other: Counter): i32 {\n",
    "\t\tself.hits.push(other.hits.len().as_i32());\n",
    "\t\tself.hits.len().as_i32()\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun twice(counter: Counter): Counter {\n",
    "\tmut hits = counter.hits;\n",
    "\thits.push(0);\n",
    "\tCounter { hits }\n",
    "}\n",
    "\n",
    "trait Source {\n",
    "\tfun size(self): i32;\n",
    "\tfun settle(self, witness: Counter): i32 {\n",
    "\t\tself.size() * 100 + witness.hits.len().as_i32()\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl Counter with Source {\n",
    "\tfun size(self): i32 {\n",
    "\t\tself.hits.len().as_i32()\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun witness<S: Source>(source: S): Counter {\n",
    "\tCounter { hits = [source.size(), source.size()] }\n",
    "}\n",
    "\n",
    "// `std::reactive`'s `subscribe_pulling` shape: through a BOUND, the receiver\n",
    "// is borrowed while the argument hands the same parameter on by value.\n",
    "fun generic<S: Source>(source: S): i32 {\n",
    "\tsource.settle(witness(source))\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet counter = Counter { hits = [1, 2] };\n",
    "\t// The argument MOVES the receiver's binding at its last use, while the\n",
    "\t// receiver is borrowed for the call.\n",
    "\tprint(counter.absorb(twice(counter)));\n",
    "\tmut growing = Counter { hits = [3] };\n",
    "\tprint(growing.grow(twice(growing)));\n",
    "\tlet source = Counter { hits = [4, 5, 6] };\n",
    "\tprint(source.settle(twice(source)));\n",
    "\tlet again = Counter { hits = [7] };\n",
    "\tprint(generic(again));\n",
    "}\n",
);

/// F47 (UNSOUND until now): a `mut` PARAMETER a closure captures is one
/// binding the two frames share, and natively it was a COPY — `late(0)`
/// printed `0` where node prints `5`, and a closure that WROTE one was
/// refused by rustc as `FnMut`. A captured `mut` parameter is boxed like a
/// captured `mut` let and re-bound into its cell on entry. The shapes: a
/// read after the write, a closure writing it, a `List` pushed through a
/// capture, `mut self` written through a capture, and a closure's own `mut`
/// parameter captured by a closure inside it.
#[test]
fn a_captured_mut_parameter_is_shared_with_its_closure_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_mut_parameter.vl"),
        MUT_PARAMETER_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_mut_parameter.vl"),
        Verdict::Identical,
        "a closure's capture of a `mut` parameter must be the parameter itself on both backends"
    );
}

const MUT_PARAMETER_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "// A `mut` parameter a closure captures is one binding two frames share.\n",
    "fun late(mut n: i32): i32 {\n",
    "\tlet show = || n;\n",
    "\tn = 5;\n",
    "\tshow()\n",
    "}\n",
    "\n",
    "fun bump(mut n: i32): i32 {\n",
    "\tlet inc = || {\n",
    "\t\tn = n + 1;\n",
    "\t};\n",
    "\tinc();\n",
    "\tinc();\n",
    "\tn\n",
    "}\n",
    "\n",
    "fun collect(mut seen: List<i32>): usize {\n",
    "\tlet add = |value: i32| seen.push(value);\n",
    "\tadd(1);\n",
    "\tadd(2);\n",
    "\tseen.len()\n",
    "}\n",
    "\n",
    "struct Tally {\n",
    "\tcount: i32,\n",
    "}\n",
    "\n",
    "impl Tally {\n",
    "\tfun spend(mut self): i32 {\n",
    "\t\tlet take = || {\n",
    "\t\t\tself.count = self.count - 1;\n",
    "\t\t};\n",
    "\t\ttake();\n",
    "\t\tself.count\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(late(0));\n",
    "\tprint(bump(0));\n",
    "\tprint(collect([9]));\n",
    "\tprint(Tally { count = 3 }.spend());\n",
    "\t// A closure's own `mut` parameter, captured by a closure inside it.\n",
    "\tlet outer = |mut total: i32| {\n",
    "\t\tlet add = |amount: i32| {\n",
    "\t\t\ttotal = total + amount;\n",
    "\t\t};\n",
    "\t\tadd(10);\n",
    "\t\tadd(20);\n",
    "\t\ttotal\n",
    "\t};\n",
    "\tprint(outer(1));\n",
    "}\n",
);

/// B435: a value erased where it lands in a `dyn` position that a generic
/// parameter or a literal hands it — `push` on a `List<dyn Src>` (the list's
/// own and a field's), an index assignment, `Some(value)` at an
/// `Option<dyn Src>`, and a generic struct literal under a `Boxed<dyn Src>`
/// annotation. Each printed a `TypeError` on JS before (the bare value
/// reached code reading a `(value, table)` pair) and was refused by rustc;
/// the two backends agree now.
#[test]
fn a_value_erased_at_a_bound_or_literal_dyn_position_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b435.vl"), B435_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b435.vl"),
        Verdict::Identical,
        "a value erased at a bound or literal `dyn` position must mean the same thing on both backends"
    );
}

const B435_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "trait Src {\n",
    "\tfun get(self): i32;\n",
    "}\n",
    "\n",
    "struct Root {\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "impl Root with Src {\n",
    "\tfun get(self): i32 {\n",
    "\t\tself.n\n",
    "\t}\n",
    "}\n",
    "\n",
    "struct Boxed<T> {\n",
    "\tvalue: T,\n",
    "}\n",
    "\n",
    "struct Bag {\n",
    "\titems: List<dyn Src>,\n",
    "}\n",
    "\n",
    "fun total(objects: List<dyn Src>): i32 {\n",
    "\tmut sum = 0;\n",
    "\tfor object in objects {\n",
    "\t\tsum = sum + object.get();\n",
    "\t}\n",
    "\tsum\n",
    "}\n",
    "\n",
    "fun read(object: Option<dyn Src>): i32 {\n",
    "\tmatch object {\n",
    "\t\tSome(let found) => found.get(),\n",
    "\t\tNone => 0,\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet root = Root { n = 4 };\n",
    "\tprint(read(Some(root)));\n",
    "\tprint(read(Some(Root { n = 5 })));\n",
    "\tlet boxed: Boxed<dyn Src> = Boxed { value = Root { n = 7 } };\n",
    "\tprint(boxed.value.get());\n",
    "\tmut pushed: List<dyn Src> = [];\n",
    "\tpushed.push(Root { n = 8 });\n",
    "\tpushed.push(root);\n",
    "\tprint(total(pushed));\n",
    "\tmut bag = Bag { items = [] };\n",
    "\tbag.items.push(Root { n = 9 });\n",
    "\tprint(bag.items[0].get());\n",
    "\tmut slots: List<dyn Src> = [Root { n = 0 }];\n",
    "\tslots[0] = Root { n = 11 };\n",
    "\tprint(slots[0].get());\n",
    "}\n",
);

/// B418: a place or a `Shared` read reaching a binding through an `if` or
/// `match` arm is a copy on both backends. JS aliased it (the cell's later
/// write showed through the binding, and a `push` on the binding grew the
/// source) where the native build copied.
#[test]
fn a_place_chosen_by_a_branch_is_copied_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b418.vl"), B418_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b418.vl"),
        Verdict::Identical,
        "a place chosen by a branch must be copied the same way on both backends"
    );
}

const B418_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "\n",
    "fun main() {\n",
    "\tlet s: Shared<List<i32>> = Shared::new([1, 2, 3]);\n",
    "\tlet flag = true;\n",
    "\tlet b = if flag { s.read() } else { [] };\n",
    "\ts.write().push(4);\n",
    "\tprint(b.len());\n",
    "\tlet c = match flag {\n",
    "\t\ttrue => s.read(),\n",
    "\t\tfalse => [],\n",
    "\t};\n",
    "\ts.write().push(5);\n",
    "\tprint(c.len());\n",
    "\tlet a: List<i32> = [1, 2];\n",
    "\tmut d = if flag { a } else { [] };\n",
    "\td.push(3);\n",
    "\tprint(a.len());\n",
    "\tprint(d.len());\n",
    "\tmut e: List<i32> = [];\n",
    "\te = if flag { a } else { [] };\n",
    "\te.push(9);\n",
    "\tprint(a.len());\n",
    "}\n",
);

/// B452: a sibling that lowers to statements — a block, an `if` or `match`
/// in value position — runs AFTER the siblings written before it, on JS as it
/// always did natively: call arguments, list and tuple elements, struct
/// fields in written order, binary operands, a method receiver, a `mut`
/// binding read before a block that writes it.
#[test]
fn a_sibling_that_lowers_to_statements_keeps_its_order_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b452.vl"), B452_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b452.vl"),
        Verdict::Identical,
        "sibling evaluation order must agree on both backends"
    );
}

const B452_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Pair {\n",
    "\ta: i32,\n",
    "\tb: i32,\n",
    "}\n",
    "\n",
    "struct Acc {\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "impl Acc {\n",
    "\tfun plus(self, k: i32): i32 {\n",
    "\t\tself.n + k\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun say(label: str, value: i32): i32 {\n",
    "\tprint(label);\n",
    "\tvalue\n",
    "}\n",
    "\n",
    "fun add(a: i32, b: i32): i32 {\n",
    "\ta + b\n",
    "}\n",
    "\n",
    "fun make(label: str): Acc {\n",
    "\tprint(label);\n",
    "\tAcc { n = 100 }\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(add(say(\"a\", 1), { print(\"b-block\"); say(\"b\", 2) }));\n",
    "\tlet list = [say(\"x\", 1), { print(\"y-block\"); say(\"y\", 2) }];\n",
    "\tprint(list.len());\n",
    "\tlet p = Pair { b = say(\"b\", 2), a = { print(\"a-block\"); say(\"a\", 1) } };\n",
    "\tprint(p.a * 10 + p.b);\n",
    "\tlet c = true;\n",
    "\tprint(add(say(\"i\", 1), if c { print(\"j-if\"); say(\"j\", 2) } else { 0 }));\n",
    "\tprint(add(say(\"m\", 1), match Some(2) { Some(let v) => { print(\"n-match\"); say(\"n\", v) }, None => 0 }));\n",
    "\tmut x = 1;\n",
    "\tprint(add(x, { x = 10; x }));\n",
    "\tprint(say(\"l\", 1) + { print(\"r-block\"); say(\"r\", 2) });\n",
    "\tlet t = (say(\"p\", 1), { print(\"q-block\"); say(\"q\", 2) });\n",
    "\tprint(t.0 + t.1);\n",
    "\tprint(make(\"recv\").plus({ print(\"arg-block\"); 1 }));\n",
    "}\n",
);

/// B403: a bare `Holder::tag()` inside `impl Holder<type T: Label>` means
/// `Self::tag()`, so each `Holder<X>` reaches its own `X::label()`. The
/// native build emitted ONE instance for the unbound call and printed `A A`
/// for a `Holder<B>`; JS stopped with an internal error.
#[test]
fn a_bare_static_inside_its_own_impl_dispatches_per_instance_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b403.vl"), B403_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b403.vl"),
        Verdict::Identical,
        "a bare static inside its own impl must dispatch per instance on both backends"
    );
}

const B403_PROBE: &str = concat!(
    "trait Label { fun label(): str; }\n",
    "struct A {}\n",
    "impl A with Label { fun label(): str { \"A\" } }\n",
    "struct B {}\n",
    "impl B with Label { fun label(): str { \"B\" } }\n",
    "struct Holder<T> { v: T }\n",
    "impl Holder<type T: Label> {\n",
    "\tfun tag(): str { T::label() }\n",
    "\tfun show(self): str { Holder::tag() }\n",
    "\tfun show_self(self): str { Self::tag() }\n",
    "\tfun show_named(self): str { Holder<T>::tag() }\n",
    "}\n",
    "fun main() {\n",
    "\tprint(Holder { v = A {} }.show_self());\n",
    "\tprint(Holder { v = B {} }.show_named());\n",
    "\tprint(Holder { v = A {} }.show());\n",
    "\tprint(Holder { v = B {} }.show());\n",
    "}\n",
);

/// B419: a blanket over a SUPERTRAIT applies to a type whose one impl block
/// names the subtrait (B243's one-block form) — both backends find `pair`.
#[test]
fn a_blanket_over_a_supertrait_reaches_a_one_block_subtrait_impl_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b419.vl"), B419_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b419.vl"),
        Verdict::Identical,
        "a blanket over a supertrait must reach a one-block subtrait impl on both backends"
    );
}

const B419_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "trait Src<T> {\n",
    "\tfun get(self): T;\n",
    "}\n",
    "\n",
    "trait Sig<T> with Src<T> {\n",
    "\tfun label(self): str;\n",
    "}\n",
    "\n",
    "struct Cell<T> {\n",
    "\tv: T,\n",
    "}\n",
    "\n",
    "impl Cell<type T> with Sig<T> {\n",
    "\tfun get(self): T {\n",
    "\t\tself.v\n",
    "\t}\n",
    "\tfun label(self): str {\n",
    "\t\t\"cell\"\n",
    "\t}\n",
    "}\n",
    "\n",
    "impl type S: Src<type T> {\n",
    "\tfun pair(self): (T, T) {\n",
    "\t\t(self.get(), self.get())\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet c = Cell { v = 3 };\n",
    "\tlet (a, b) = c.pair();\n",
    "\tprint(a + b);\n",
    "}\n",
);

/// B423: a literal `if` arm or `match` leg takes its sibling's numeric type
/// (`u53` here) on both backends — the analyzer refused it before, and the
/// native build needs the literal typed to emit `0u64`.
#[test]
fn a_literal_arm_typed_by_its_sibling_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b423.vl"), B423_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b423.vl"),
        Verdict::Identical,
        "a literal arm typed by its sibling must mean the same thing on both backends"
    );
}

const B423_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun want(value: u53): u53 {\n",
    "\tvalue\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet n: u53 = 5;\n",
    "\tlet m = if n > 2 { n } else { 0 };\n",
    "\tlet k = if n > 2 { 0 } else { n };\n",
    "\tlet j = match n > 2 {\n",
    "\t\ttrue => n,\n",
    "\t\tfalse => 0,\n",
    "\t};\n",
    "\tprint(i\"{want(m)} {want(k)} {want(j)}\");\n",
    "}\n",
);

/// B457: a `Shared::read()` live across a CALL that writes the cell reads the
/// same on both backends — a notify loop whose subscriber adds a subscriber,
/// and a read handed by value to a callee that writes the cell.
#[test]
fn a_read_across_a_writing_call_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b457.vl"), B457_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b457.vl"),
        Verdict::Identical,
        "a read across a writing call must read the same on both backends"
    );
}

const B457_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "\n",
    "fun direct(cell: Shared<List<i32>>, seen: List<i32>): usize {\n",
    "\tcell.write().push(9);\n",
    "\tseen.len()\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet log: Shared<List<str>> = Shared::new([]);\n",
    "\tlet subs: Shared<List<|| void>> = Shared::new([]);\n",
    "\tsubs.write().push(|| {\n",
    "\t\tlog.write().push(\"first\");\n",
    "\t\tsubs.write().push(|| log.write().push(\"late\"));\n",
    "\t});\n",
    "\tsubs.write().push(|| log.write().push(\"second\"));\n",
    "\tfor sub in subs.read() {\n",
    "\t\tsub();\n",
    "\t}\n",
    "\tprint(log.read().len());\n",
    "\tlet cell = Shared::new([1, 2]);\n",
    "\tprint(direct(cell, cell.read()));\n",
    "}\n",
);

/// B462: a tuple variant where a closure is expected is its constructor on
/// both backends — `Some` into `map`, a user variant with two payloads into a
/// two-parameter closure, the generics taken from the expected type.
#[test]
fn a_variant_standing_for_a_closure_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b462.vl"), B462_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b462.vl"),
        Verdict::Identical,
        "a variant coerced to a closure must build the same value on both backends"
    );
}

const B462_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "enum Shape {\n",
    "\tRect(i32, i32),\n",
    "\tDot,\n",
    "}\n",
    "\n",
    "fun build(make: |i32, i32| Shape): Shape {\n",
    "\tmake(2, 3)\n",
    "}\n",
    "\n",
    "fun area(shape: Shape): i32 {\n",
    "\tmatch shape {\n",
    "\t\tShape::Rect(let w, let h) => w * h,\n",
    "\t\tShape::Dot => 0,\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet xs = [1, 2].map(Some);\n",
    "\tprint(xs.len());\n",
    "\tprint(xs[1].unwrap());\n",
    "\tlet f: |i32| Option<i32> = Some;\n",
    "\tprint(f(3).unwrap());\n",
    "\tprint(area(build(Shape::Rect)));\n",
    "}\n",
);

/// B458: `Context::clear` lowers to a plain call of its body with the value
/// absent — a `get_safe` inside answers `None`, a closure minted inside keeps
/// the cleared state, a `run` inside re-establishes — the same on both
/// backends.
#[test]
fn a_cleared_context_reads_as_absent_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b458.vl"), B458_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b458.vl"),
        Verdict::Identical,
        "`clear` must read as absent the same way on both backends"
    );
}

const B458_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::context::Context;\n",
    "import std::option::Option::{ Some, None };\n",
    "\n",
    "let current: Context<i32> = Context::new();\n",
    "\n",
    "fun describe(): str {\n",
    "\tmatch current.get_safe() {\n",
    "\t\tSome(let value) => i\"some {value}\",\n",
    "\t\tNone => \"none\",\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tcurrent.run(7, || {\n",
    "\t\tprint(describe());\n",
    "\t\tcurrent.clear(|| {\n",
    "\t\t\tprint(describe());\n",
    "\t\t\tcurrent.run(2, || print(current.get()));\n",
    "\t\t});\n",
    "\t\tprint(describe());\n",
    "\t});\n",
    "\tlet answer = current.run(5, || current.clear(|| 3) + 1);\n",
    "\tprint(answer);\n",
    "}\n",
);

/// A142 S6: tracked reads — the `tracking` context threaded through every body
/// a pipe runs, the free `derive`'s stage, edges reconnected after each run,
/// an effect's tracked re-run, a selector's re-selection, a tracked diamond in
/// a turn, and `clear` as untrack — the same on both backends.
#[test]
fn tracked_reads_follow_the_same_dependencies_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_tracking.vl"), TRACKING_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_tracking.vl"),
        Verdict::Identical,
        "tracked reads must follow the same dependencies on both backends"
    );
}

const TRACKING_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{\n",
    "\tFlushPolicy, Owner, Signal, SignalCell, Source, derive, run_with_owner, tracking, turn,\n",
    "};\n",
    "\n",
    "fun main() {\n",
    "\tlet flag: SignalCell<bool> = Signal::new(true);\n",
    "\tlet a: SignalCell<i32> = Signal::new(1);\n",
    "\tlet b: SignalCell<i32> = Signal::new(100);\n",
    "\tlet owner = Owner::new();\n",
    "\trun_with_owner(owner, || {\n",
    "\t\tderive(|| if flag.track() { a.track() } else { b.track() })\n",
    "\t\t\t.effect(|value: i32| print(i\"branch {value}\"));\n",
    "\t\ta.effect(|value: i32| {\n",
    "\t\t\tlet other = b.track();\n",
    "\t\t\tprint(i\"effect {value} {other}\");\n",
    "\t\t});\n",
    "\t});\n",
    "\ta.set(2);\n",
    "\tb.set(200);\n",
    "\tflag.set(false);\n",
    "\ta.set(3);\n",
    "\tlet stage = a.derive(|x: i32| x + b.track()).memo();\n",
    "\tb.set(300);\n",
    "\tprint(i\"stage {stage.get()}\");\n",
    "\tlet picked = flag.switch(|on: bool| {\n",
    "\t\tlet base = b.track();\n",
    "\t\ta.derive(|x: i32| if on { x } else { x + base })\n",
    "\t}).memo();\n",
    "\tb.set(1000);\n",
    "\tprint(i\"picked {picked.get()}\");\n",
    "\tlet tens = a.derive(|x: i32| x * 10).memo();\n",
    "\tlet hundreds = a.derive(|x: i32| x * 100).memo();\n",
    "\tlet sums = Owner::new();\n",
    "\trun_with_owner(sums, || {\n",
    "\t\tderive(|| tens.track() + hundreds.track()).effect(|sum: i32| print(i\"sum {sum}\"));\n",
    "\t});\n",
    "\tturn(FlushPolicy::AtEnd, || a.set(4));\n",
    "\tlet untracked = derive(|| a.track() + tracking.clear(|| b.get())).memo();\n",
    "\tb.set(5);\n",
    "\tprint(i\"untracked {untracked.get()}\");\n",
    "\ta.set(6);\n",
    "\tprint(i\"untracked {untracked.get()}\");\n",
    "\tsums.dispose();\n",
    "\towner.dispose();\n",
    "}\n",
);

/// B475: a pipe over a `dyn Source<T>` STARTS the object through a `Flow`
/// bound, so the object's table carries `Flow::start` (a supertrait member) —
/// a `derive` sealed with `.cell()`, one consumed by `on_change`, one read with
/// `.sample()`, and the total join `switch(|inner| inner)` over a cell of
/// objects. JS threw "start is not a function"; both backends agree now.
#[test]
fn a_pipe_over_a_source_object_starts_it_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b475.vl"), B475_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b475.vl"),
        Verdict::Identical,
        "a pipe over a source object must start it the same way on both backends"
    );
}

const B475_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ SignalCell, Source };\n",
    "\n",
    "fun main() {\n",
    "\tlet cell = SignalCell::new(1);\n",
    "\tlet object: dyn Source<i32> = cell;\n",
    "\tlet cached = object.derive(|n: i32| n + 1).cell();\n",
    "\tlet watch = object.derive(|n: i32| n * 10).on_change(|n: i32| print(i\"saw {n}\"));\n",
    "\tlet outer = SignalCell::new(object);\n",
    "\tlet flat = outer.switch(|inner: dyn Source<i32>| inner).memo();\n",
    "\tcell.set(5);\n",
    "\tprint(i\"{object.derive(|n: i32| n + 1).sample()} {cached.get()} {flat.get()}\");\n",
    "\twatch.dispose();\n",
    "}\n",
);

/// B478: a named function and a variant at a `context`-typed closure position
/// — `count.derive(Some)`, `count.derive(double)`, `count.effect(show)`. JS
/// ignores the hidden context arguments the caller appends; natively the value
/// is adapted to the position's arity (the function item alone was refused by
/// rustc, E0593).
#[test]
fn a_named_function_at_a_context_typed_position_runs_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b478.vl"), B478_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b478.vl"),
        Verdict::Identical,
        "a named function or a variant must stand for a context-typed body on both backends"
    );
}

const B478_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::option::Option::{ self, None, Some };\n",
    "import std::reactive::{ Owner, SignalCell, Source, run_with_owner };\n",
    "\n",
    "fun show(value: i32) {\n",
    "\tprint(i\"show {value}\");\n",
    "}\n",
    "\n",
    "fun double(value: i32): i32 {\n",
    "\tvalue * 2\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet count = SignalCell::new(4);\n",
    "\tlet wrapped = count.derive(Some).memo();\n",
    "\tlet doubled = count.derive(double).memo();\n",
    "\tlet owner = Owner::new();\n",
    "\trun_with_owner(owner, || {\n",
    "\t\tcount.effect(show);\n",
    "\t});\n",
    "\tcount.set(5);\n",
    "\tprint(wrapped.get().unwrap() + doubled.get());\n",
    "\towner.dispose();\n",
    "}\n",
);

/// B480 + B484: a binder bound through a trait ARGUMENT, reached through an
/// object — `switch`'s `U` from a `dyn Flow<i32>` selector with nothing
/// written, and a collection pipe over a list of `dyn Source<Option<str>>`
/// whose `filter_map(|source| source)` binds `R: IntoFlow<Option<U>>`'s `U`
/// from the object's own trait argument. Natively the second reached the
/// emitter with `U` unbound and was refused by name.
#[test]
fn a_binder_through_an_objects_trait_argument_is_bound_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b480.vl"), B480_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b480.vl"),
        Verdict::Identical,
        "a binder through an object's trait argument must bind on both backends"
    );
}

const B480_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::option::Option::{ self, None, Some };\n",
    "import std::reactive::{ Flow, ListCell, Signal, SignalCell, Source, comp };\n",
    "\n",
    "fun arm(on: bool, count: SignalCell<i32>): dyn Flow<i32> {\n",
    "\tif on {\n",
    "\t\tcount.derive(|value| value * 100)\n",
    "\t} else {\n",
    "\t\tcount\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet flag = Signal::new(true);\n",
    "\tlet count = Signal::new(1);\n",
    "\tlet picked = flag.switch(|on| arm(on, count)).memo();\n",
    "\tprint(picked.get());\n",
    "\tflag.set(false);\n",
    "\tcount.set(3);\n",
    "\tprint(picked.get());\n",
    "\tlet a: SignalCell<Option<str>> = Signal::new(Some(\"a\"));\n",
    "\tlet b: SignalCell<Option<str>> = Signal::new(None);\n",
    "\tlet first: dyn Source<Option<str>> = a;\n",
    "\tlet second: dyn Source<Option<str>> = b;\n",
    "\tlet sources: ListCell<dyn Source<Option<str>>> = ListCell::of([first, second]);\n",
    "\tlet (loaded, scope) = comp(|| sources.filter_map(|source| source).memo());\n",
    "\tprint(loaded.get().len());\n",
    "\tb.set(Some(\"b\"));\n",
    "\tlet names = loaded.get();\n",
    "\tprint(names[0] + names[1]);\n",
    "\tscope.dispose();\n",
    "}\n",
);

/// B482: an injected callback called inside `clear` of its own context gets
/// the CLEARED state — `get_safe` is `None` there and the bare value's `Some`
/// from a plain call through the same position — and natively the position's
/// closure type carries the context as an `Option` (`cleared_clause_contexts`),
/// which every literal landing there agrees with, beside a `run` body and a
/// plain injected position that stay bare.
#[test]
fn a_callback_called_inside_clear_reads_the_context_as_absent_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b482.vl"), B482_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b482.vl"),
        Verdict::Identical,
        "a cleared callback must read the context as absent on both backends"
    );
}

const B482_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::context::Context;\n",
    "import std::option::Option::{ Some, None };\n",
    "\n",
    "let current: Context<i32> = Context::new();\n",
    "\n",
    "fun describe(): str {\n",
    "\tmatch current.get_safe() {\n",
    "\t\tSome(let value) => i\"some {value}\",\n",
    "\t\tNone => \"none\",\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun notify(callback: (|i32| void) context current) {\n",
    "\tcurrent.clear(|| callback(1));\n",
    "}\n",
    "\n",
    "fun twice(callback: (|i32| void) context current) {\n",
    "\tcallback(1);\n",
    "\tcurrent.clear(|| callback(2));\n",
    "}\n",
    "\n",
    "fun plain(callback: (|i32, i32| void) context current) {\n",
    "\tcallback(3, 4);\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tcurrent.run(7, || {\n",
    "\t\tnotify(|n: i32| print(i\"{n} {describe()}\"));\n",
    "\t\ttwice(|n: i32| print(i\"{n} {describe()}\"));\n",
    "\t\tplain(|n: i32, m: i32| print(n + m + current.get()));\n",
    "\t});\n",
    "}\n",
);

/// J7 + M92: a spawn in a literal born under `context ambient_nursery` — a
/// user-written clause, and a pipe body's — is OWNED by the nursery its caller
/// injects: cancelled with it, and its cancellation absorbed (native-44 found JS
/// reporting two "unhandled task error … AbortError" lines here and native none).
/// A run that starts no task hands its nursery on (`nurseries=0`). Stdout the
/// same on both backends, and stderr empty on both.
#[test]
fn an_injected_nurserys_spawn_is_owned_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_j7.vl"), J7_PROBE).expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_j7.vl"),
        Verdict::Identical,
        "an injected nursery's spawn must be owned the same way on both backends"
    );
    for backend in [None, Some("rust")] {
        let mut command = vilan(&staged);
        command.arg("run");
        if let Some(backend) = backend {
            command.args(["--backend", backend]);
        }
        let output = command
            .arg("native_probe_j7.vl")
            .output()
            .expect("run the probe");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "nurseries=0 value=12\nfetched 3\ndone\n",
            "backend {backend:?}"
        );
        // The program's stderr: a native run's own lines come before it (N216).
        let said = if backend.is_some() {
            program_stderr(&output)
        } else {
            String::from_utf8_lossy(&output.stderr).into_owned()
        };
        assert!(
            said.is_empty(),
            "a cancelled owned task reports nothing (backend {backend:?}): {said}"
        );
    }
}

const J7_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Owner, Signal, SignalCell, Source, run_nurseries_allocated, run_with_owner };\n",
    "import std::task::{ ambient_nursery, detached_nursery };\n",
    "import std::time::sleep;\n",
    "\n",
    "fun single(body: (|| void) context ambient_nursery) {\n",
    "\tlet held = detached_nursery();\n",
    "\tambient_nursery.run(held, body);\n",
    "\theld.cancel();\n",
    "}\n",
    "\n",
    "fun fetch_later(value: i32) {\n",
    "\tlet _pending = async {\n",
    "\t\tsleep(30);\n",
    "\t\tprint(i\"fetched {value}\");\n",
    "\t};\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tsingle(|| {\n",
    "\t\tlet _task = async {\n",
    "\t\t\tsleep(20);\n",
    "\t\t\tprint(\"single survived\");\n",
    "\t\t};\n",
    "\t});\n",
    "\tlet id: SignalCell<i32> = Signal::new(1);\n",
    "\tlet boundary = Owner::new();\n",
    "\tlet sealed = run_with_owner(boundary, || id.derive(|value: i32| value * 4).memo());\n",
    "\tlet before = run_nurseries_allocated();\n",
    "\tid.set(2);\n",
    "\tid.set(3);\n",
    "\tprint(i\"nurseries={run_nurseries_allocated() - before} value={sealed.get()}\");\n",
    "\trun_with_owner(boundary, || {\n",
    "\t\tid.effect(|value: i32| fetch_later(value));\n",
    "\t});\n",
    "\tid.set(4);\n",
    "\tid.set(3);\n",
    "\tsleep(120);\n",
    "\tboundary.dispose();\n",
    "\tprint(\"done\");\n",
    "}\n",
);

/// A146: `ListCell` and `KeyedCell` name their identity, so a body that tracks
/// one on every run keeps ONE edge on it (`attaches=1`) on both backends. (The
/// mirror half, `RemoteSource` and `KeyedSource` over `duplex_pair`, is
/// `inference::tracking`'s A146 program, natively in
/// `an_in_process_mirror_program_is_identical_on_both_backends` since F74.)
#[test]
fn a_tracked_list_or_keyed_cell_keeps_one_edge_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_a146.vl"), A146_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_a146.vl"),
        Verdict::Identical,
        "a tracked list or keyed cell must keep one edge the same way on both backends"
    );
    let output = vilan(&staged)
        .args(["run", "native_probe_a146.vl"])
        .output()
        .expect("run the probe");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "list attaches=1\nkeyed cell attaches=1\n5 2 1\n",
        "one edge per source across six runs (red before A146: `attaches=6`)"
    );
}

const A146_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::option::Option::{ self, None, Some };\n",
    "import std::reactive::{ Signal, SignalCell, Source, Subscriber, Subscription, derive };\n",
    "import std::reactive::delta::ListCell;\n",
    "import std::rpc::{ KeyedCell, Keyed };\n",
    "import std::shared::Shared;\n",
    "\n",
    "// Counts the edges a tracked read attaches to the wrapped source, and answers the\n",
    "// wrapped source's identity.\n",
    "struct Counted<S> {\n",
    "\tinner: S,\n",
    "\tattaches: Shared<i32>,\n",
    "}\n",
    "\n",
    "impl Counted<type S: Source<type T>> with Source<T> {\n",
    "\tfun get(self): T {\n",
    "\t\tself.inner.get()\n",
    "\t}\n",
    "\n",
    "\tfun on_settle(self, subscriber: Subscriber): Subscription {\n",
    "\t\tself.attaches.write() = self.attaches.read() + 1;\n",
    "\t\tself.inner.on_settle(subscriber)\n",
    "\t}\n",
    "\n",
    "\tfun identity(self): Option<i32> {\n",
    "\t\tself.inner.identity()\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun counted<S>(inner: S): Counted<S> {\n",
    "\tCounted { inner, attaches = Shared::new(0) }\n",
    "}\n",
    "\n",
    "[derive(Wire)]\n",
    "struct Row {\n",
    "\tid: str,\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "impl Row with Keyed<str> {\n",
    "\tfun key(self): str {\n",
    "\t\tself.id\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet list = counted(ListCell::of([1, 2]));\n",
    "\tlet keyed: Counted<KeyedCell<str, Row>> = counted(KeyedCell::new([Row { id = \"a\", n = 1 }]));\n",
    "\tlet trigger: SignalCell<i32> = Signal::new(0);\n",
    "\tlet sealed = derive(|| {\n",
    "\t\ti\"{trigger.track()} {list.track().len()} {keyed.track().len()}\"\n",
    "\t}).memo();\n",
    "\tmut step = 1;\n",
    "\tfor step <= 5 {\n",
    "\t\ttrigger.set(step);\n",
    "\t\tstep += 1;\n",
    "\t}\n",
    "\tprint(i\"list attaches={list.attaches.read()}\");\n",
    "\tprint(i\"keyed cell attaches={keyed.attaches.read()}\");\n",
    "\tprint(sealed.get());\n",
    "}\n",
    "\n",
    "main();\n",
);

/// B482's std half: `on_change`, `sub` and `effect_on_change` call their
/// callback under `tracking.clear(..)`, so a callback minted inside an effect
/// body reads `tracking` as absent — the same on both backends.
#[test]
fn a_base_callback_runs_with_tracking_cleared_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b482_std.vl"), B482_STD_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b482_std.vl"),
        Verdict::Identical,
        "a base callback must run with tracking cleared the same way on both backends"
    );
}

const B482_STD_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Owner, Signal, SignalCell, Source, run_with_owner, tracking };\n",
    "\n",
    "fun main() {\n",
    "\tlet count: SignalCell<i32> = Signal::new(1);\n",
    "\tlet other: SignalCell<i32> = Signal::new(1);\n",
    "\tlet owner = Owner::new();\n",
    "\trun_with_owner(owner, || {\n",
    "\t\tcount.effect(|_value: i32| {\n",
    "\t\t\tprint(i\"body {tracking.get_safe().is_some()}\");\n",
    "\t\t\tlet _changed = other.on_change(|value| print(i\"on_change {value} {tracking.get_safe().is_none()}\"));\n",
    "\t\t\tlet _subbed = other.sub(|value| print(i\"sub {value} {tracking.get_safe().is_none()}\"));\n",
    "\t\t\tother.effect_on_change(|value| print(i\"effect_on_change {value} {tracking.get_safe().is_none()}\"));\n",
    "\t\t});\n",
    "\t});\n",
    "\tother.set(2);\n",
    "\towner.dispose();\n",
    "}\n",
);

/// B470: a `Drop`-free resource erased into a `[resource] trait`'s object.
/// The analyzer admits it (pinned on JS in `inference::dyn_objects`); the
/// native half — building the erased pair for a resource without cloning — is
/// native-44's, so until it lands the native build must REFUSE BY NAME and
/// never hand rustc something wrong. When it lands this pin expects identity.
#[test]
fn a_resource_erased_into_a_resource_traits_object_is_identical_or_refused_by_name() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b470.vl"), B470_PROBE)
        .expect("write the probe program");
    match compare(&staged, "native_probe_b470.vl") {
        Verdict::Identical | Verdict::Refused(_) => {}
        Verdict::Broken(detail) => panic!("the native build was accepted and wrong: {detail}"),
    }
}

const B470_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "[resource]\n",
    "trait Run {\n",
    "\tfun run(own self): i32;\n",
    "}\n",
    "\n",
    "[resource]\n",
    "struct Node {\n",
    "\tv: i32,\n",
    "}\n",
    "\n",
    "impl Node with Run {\n",
    "\tfun run(own self): i32 {\n",
    "\t\tself.v + 1\n",
    "\t}\n",
    "}\n",
    "\n",
    "struct Plain {\n",
    "\tv: i32,\n",
    "}\n",
    "\n",
    "impl Plain with Run {\n",
    "\tfun run(own self): i32 {\n",
    "\t\tself.v * 10\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun pick(on: bool): dyn Run {\n",
    "\tif on {\n",
    "\t\tNode { v = 1 }\n",
    "\t} else {\n",
    "\t\tPlain { v = 2 }\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(pick(true).run());\n",
    "\tprint(pick(false).run());\n",
    "}\n",
);

/// B430: the native build does not yet re-build a tuple erased element-wise
/// (the JS emitter does, by projection) — it REFUSES by name rather than
/// handing rustc a bare struct where a `Dyn` is wanted.
#[test]
fn a_tuple_erased_elementwise_is_refused_by_name_natively() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b430.vl"), B430_PROBE)
        .expect("write the probe program");
    match compare(&staged, "native_probe_b430.vl") {
        Verdict::Refused(reason) => assert!(
            reason.contains("a tuple value erased element-wise"),
            "refused for another reason: {reason}"
        ),
        other => panic!("expected a refusal by name, got {other:?}"),
    }
}

const B430_PROBE: &str = concat!(
    "import std::io::print;\n",
    "trait Src {\n",
    "\tfun get(self): i32;\n",
    "}\n",
    "struct Root {\n",
    "\tn: i32,\n",
    "}\n",
    "impl Root with Src {\n",
    "\tfun get(self): i32 {\n",
    "\t\tself.n\n",
    "\t}\n",
    "}\n",
    "fun pair(p: (dyn Src, dyn Src)): i32 {\n",
    "\tp.0.get() + p.1.get()\n",
    "}\n",
    "fun main() {\n",
    "\tlet t = (Root { n = 1 }, Root { n = 2 });\n",
    "\tprint(pair(t));\n",
    "}\n",
);

/// B424 door (b): `or_else`'s free `F` takes the input's error type, so the
/// native build has a type to emit — it refused by name before ("a value of
/// an unbound generic type parameter (parameter 1 of `or_else`)").
#[test]
fn or_else_with_an_ok_only_closure_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b424.vl"), B424_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b424.vl"),
        Verdict::Identical,
        "`or_else` with an Ok-only closure must mean the same thing on both backends"
    );
}

const B424_PROBE: &str = concat!(
    "import std::io::print;\n",
    "fun main() {\n",
    "\tlet err: Result<i32, str> = Err(\"bad\");\n",
    "\tlet fixed = err.or_else(|e| Ok(7));\n",
    "\tprint(fixed.unwrap_or(0));\n",
    "\tlet fixed2 = err.or_else(|_| Ok(8));\n",
    "\tprint(fixed2.unwrap_or(0));\n",
    "}\n",
);

/// F18 slice 1: the emitter reaches `vilan_rt::http`.
///
/// A `std::http` server program EMITS, and what comes out names the runtime's
/// own calls rather than a refusal — `create_server`, the bound `listen`, the
/// request body read, and the response's status/header/end. Twenty-three of
/// `std::http`'s twenty-five raw `node:http` bindings are answered by
/// `vilan_rt::http`; the two that are not are `NodeRequest::headers` and
/// `NodeSocket::remoteAddress`, which answer a `JsonValue` and are Order 40's,
/// and this program reaches neither.
///
/// It asserts the CALLS and not merely that the emit succeeded, because an
/// emitter that refused every binding under the census's `unimplemented!()`
/// would also "succeed". The slice's EXIT — the same program built, run, and
/// answering a GET over a real socket — is
/// [`a_native_std_http_server_answers_a_get_over_a_real_socket`]; this pin is
/// the cheap half, and it is what says WHICH bindings the exit went through.
#[test]
fn a_std_http_server_emits_calls_into_the_native_runtime() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_http.vl"), HTTP_PROBE)
        .expect("write the probe program");
    let output = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_http.vl",
        ])
        .output()
        .expect("build the probe");
    assert!(
        output.status.success(),
        "the http probe was refused:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let source = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "vilan_rt::http::create_server",
        ").body_left_unread(",
        ").listen(",
        ").address()",
        ").port()",
        ").set_status_code(",
        ").set_header(",
        ").end(",
        ").end_bytes(",
        "vilan_rt::http::Request",
        "vilan_rt::http::Response",
        "vilan_rt::bytes::Bytes",
    ] {
        assert!(
            source.contains(needle),
            "the emitted server must reach `{needle}`:\n{source}"
        );
    }
    assert!(
        !source.contains("unimplemented!()"),
        "a build emit must never carry a census placeholder:\n{source}"
    );
}

/// A `std::http` server built from the struct directly, which is the smallest
/// program that reaches the whole `node:http` surface `Server::start` binds.
///
/// `Server::builder()` is the shipped spelling and it is NOT used here: its
/// `build()` folds the rpc service list, which sorts (a backed enum plus the
/// `ListSortBy` intrinsic, both other lanes' items) and reaches `serve_build`'s
/// conditional-GET arm (`std::json`'s host type, Order 40's). The literal
/// reaches the same server.
const HTTP_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::http::{ BodyLimits, Server, Response, ServerTimeouts };\n",
    "import std::option::Option::None;\n",
    "\n",
    "fun main() {\n",
    "\tlet server = Server {\n",
    "\t\tport = 0,\n",
    "\t\thost = None,\n",
    "\t\trequest_handler = |request| Response::builder()\n",
    "\t\t\t.set_header(\"Content-Type\", \"text/plain\")\n",
    "\t\t\t.body(\"hello\\n\")\n",
    "\t\t\t.build(),\n",
    "\t\ton_start = |started| print(i\"vilan-test-port={started.port()}\"),\n",
    "\t\ton_stop = |stopped| {},\n",
    "\t\tupgrade_handler = None,\n",
    "\t\tbody_limits = BodyLimits::new(),\n",
    "\t\ttimeouts = ServerTimeouts::new(),\n",
    "\t\tnode = None,\n",
    "\t};\n",
    "\tserver.start();\n",
    "}\n",
);

/// **F18 slice 1's EXIT**: a `std::http` server compiled with `--backend rust`
/// runs as a native binary and answers a `GET /` over a real socket, and the JS
/// twin answers the same thing.
///
/// The whole slice is measured here. Everything else about it — the
/// dependency-free HTTP/1.1 server in `vilan-rt`, the `IoSource` turn, the
/// twenty-three `node:http` bindings, the executor's free list — exists so that
/// this program serves a request, and a runtime whose own unit tests pass while
/// the compiler cannot reach it would be a runtime nobody can use.
///
/// **What is compared, and what cannot be.** The status line, the header the
/// PROGRAM set, and the body, byte for byte on both legs. Not the whole
/// response: node adds a `Date`, which changes every second — a fact written
/// down rather than normalised away, because a reader deserves to know the
/// comparison is not the whole wire. (Until Order 58 the two servers also
/// ordered `Connection` and `Content-Length` differently; F152 made the native
/// head node's, field for field, and
/// [`f152_a_kept_connection_answers_the_same_bytes_on_both_backends`] compares
/// whole heads.) stdout IS compared whole, and it is
/// the port announcement, which is the same line from both.
///
/// **The ordering is the harness's own, not a sleep.** The SERVER binds port 0
/// and announces the number it got; the fetch cannot start before that line has
/// arrived, because the line is where the number comes from. There is no
/// bind-release-rebind window (`support/port.rs`'s N40 finding) and no sleep
/// standing in for a happens-before.
#[test]
fn a_native_std_http_server_answers_a_get_over_a_real_socket() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_http.vl"), HTTP_PROBE)
        .expect("write the probe program");

    // The native leg: build, then run the BINARY rather than `vilan run`, so
    // the child this test kills is the server itself and not a parent that
    // would outlive it.
    let built = vilan(&staged)
        .args(["build", "--backend", "rust", "native_probe_http.vl"])
        .output()
        .expect("build the server natively");
    assert!(
        built.status.success(),
        "the native leg did not build:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let binary = String::from_utf8_lossy(&built.stdout)
        .lines()
        .find_map(|line| line.split(" -> ").nth(1).map(str::to_string))
        .expect("`vilan build` says where the binary is");
    let native = ServedRequest::take(Command::new(staged.join(&binary)));

    // The JS leg, the same program, the same request.
    let bundled = vilan(&staged)
        .args(["build", "native_probe_http.vl"])
        .output()
        .expect("build the server for node");
    assert!(
        bundled.status.success(),
        "the JS leg did not build:\n{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
    let mut node = Command::new("node");
    node.current_dir(&staged).arg("native_probe_http.mjs");
    let javascript = ServedRequest::take(node);

    assert_eq!(
        native.status, javascript.status,
        "the two backends must answer the same status line"
    );
    assert_eq!(
        native.status, "HTTP/1.1 200 OK",
        "and it is a 200 — a pin that agreed on a 500 would agree about nothing"
    );
    assert_eq!(
        native.body, javascript.body,
        "the two backends must answer the same body"
    );
    assert_eq!(native.body, "hello\n", "and it is the handler's own body");
    // The header the PROGRAM set goes out on both. Node's `Date` is its own;
    // see this test's header comment.
    for leg in [&native, &javascript] {
        assert!(
            leg.headers
                .iter()
                .any(|line| line == "Content-Type: text/plain"),
            "the program's header must reach the wire: {:?}",
            leg.headers
        );
        assert!(
            leg.headers.iter().any(|line| line == "Content-Length: 6"),
            "a buffered body declares its length: {:?}",
            leg.headers
        );
    }
    assert_eq!(
        native.announced_line.split('=').next(),
        javascript.announced_line.split('=').next(),
        "both legs announce through the same `on_start`"
    );
}

/// **F18 slice 2's EXIT**: a program with the SHAPE of kolt's server leg —
/// a SQLite store, a hashed password, an `/api/login` route that decodes a POST
/// body and answers a `[derive(Json)]` outcome, and a shell for every other
/// path — runs as a native binary and answers a login over a real socket.
///
/// **Why a shape and not the file.** Kolt is read-only for this tree and is
/// never copied into it; what is reproduced is the STRUCTURE the slice had to
/// carry, which is what the exit is measuring. Everything the slice built is on
/// the path: `std::json` (the derived encode, and `List<str>::from_json` over
/// the request body), `std::db` through the separate `vilan-rt-sqlite` crate,
/// `std::crypto`'s SHA-256, `Bytes` and `TextDecoder`, `std::http` over a real
/// socket, and a `for` over an `Iterator` impl (`Bytes::to_hex` walks a
/// `Range`).
///
/// **What is compared.** Three exchanges, each byte for byte on both legs: a
/// good login, a bad one, and the shell — status line, the header the program
/// set, `Content-Length` and the body. NOT compared, for Order 39's reasons
/// written at [`a_native_std_http_server_answers_a_get_over_a_real_socket`]:
/// node's `Date`. Every other field is compared, in order.
///
/// **Non-vacuous by its content, not by its exit code.** The bodies are
/// asserted verbatim, and the two logins differ only in the password — so a
/// server that answered a constant, or one whose hash comparison always held,
/// fails on the second exchange.
#[test]
fn the_kolt_server_shape_answers_a_login_over_a_real_socket() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_kolt.vl"), KOLT_SHAPE_PROBE)
        .expect("write the probe program");

    let built = vilan(&staged)
        .args(["build", "--backend", "rust", "native_probe_kolt.vl"])
        .output()
        .expect("build the server natively");
    assert!(
        built.status.success(),
        "the native leg did not build:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    // Order 39's R1, asserted rather than assumed: the SQLite crate is named by
    // the manifest of a program that reaches `std::db`.
    let manifest = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_kolt")
            .join("Cargo.toml"),
    )
    .expect("read the generated manifest");
    assert!(
        manifest.contains("vilan-rt-sqlite"),
        "a program reaching `std::db` depends on the SQLite crate:\n{manifest}"
    );
    let binary = String::from_utf8_lossy(&built.stdout)
        .lines()
        .find_map(|line| line.split(" -> ").nth(1).map(str::to_string))
        .expect("`vilan build` says where the binary is");
    let native = ServedLogin::take(Command::new(staged.join(&binary)));

    let bundled = vilan(&staged)
        .args(["build", "native_probe_kolt.vl"])
        .output()
        .expect("build the server for node");
    assert!(
        bundled.status.success(),
        "the JS leg did not build:\n{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
    let mut node = Command::new("node");
    node.current_dir(&staged).arg("native_probe_kolt.mjs");
    let javascript = ServedLogin::take(node);

    assert_eq!(
        native.exchanges, javascript.exchanges,
        "the two backends must answer the same three exchanges"
    );
    let expected = [
        (
            "HTTP/1.1 200 OK",
            "Content-Type: application/json",
            "{\"ok\":true,\"message\":\"welcome ada\"}",
        ),
        (
            "HTTP/1.1 200 OK",
            "Content-Type: application/json",
            "{\"ok\":false,\"message\":\"wrong password\"}",
        ),
        (
            "HTTP/1.1 200 OK",
            "Content-Type: text/html",
            "<!doctype html><title>shape</title>",
        ),
    ];
    for (answered, (status, header, body)) in native.exchanges.iter().zip(expected) {
        assert_eq!(answered.status, status);
        assert_eq!(answered.body, body);
        assert!(
            answered.headers.iter().any(|line| line == header),
            "the program's header must reach the wire: {:?}",
            answered.headers
        );
        assert!(
            answered
                .headers
                .iter()
                .any(|line| line == &format!("Content-Length: {}", body.len())),
            "a buffered body declares its length: {:?}",
            answered.headers
        );
    }
}

const KOLT_SHAPE_PROBE: &str = concat!(
    "// THE SHAPE of kolt's server leg (`src/server.vl` + the `KoltAuth` half of\n",
    "// `src/store.vl`), written here from scratch: one `Server` over a SQLite\n",
    "// store, an `/api/login` route that reads a POST body, checks a password\n",
    "// against a hashed row and answers a `[derive(Json)]` outcome, and a shell\n",
    "// for every other path. Kolt's own files are never copied into this tree.\n",
    "import std::bytes::encode_utf8;\n",
    "import std::crypto::sha256;\n",
    "import std::db::Database;\n",
    "import std::http::{ BodyLimits, Request, Response, Server, ServerTimeouts };\n",
    "import std::io::print;\n",
    "import std::json::{ FromJson, Json };\n",
    "import std::option::Option::None;\n",
    "\n",
    "[derive(Json)]\n",
    "struct LoginOutcome {\n",
    "\tok: bool,\n",
    "\tmessage: str,\n",
    "}\n",
    "\n",
    "let store = open_store();\n",
    "\n",
    "fun open_store(): Database {\n",
    "\tlet db = Database::open(\":memory:\");\n",
    "\tdb.exec(\"CREATE TABLE account (id INTEGER PRIMARY KEY, username TEXT NOT NULL UNIQUE, hash TEXT NOT NULL)\");\n",
    "\tdb\n",
    "}\n",
    "\n",
    "async fun hash_password(username: str, password: str): str {\n",
    "\t// Kolt hashes with node:crypto's PBKDF2; the SHAPE is the same — a salted\n",
    "\t// digest of the password, stored beside the account.\n",
    "\tsha256(encode_utf8(username + \":\" + password)).to_hex()\n",
    "}\n",
    "\n",
    "async fun register(username: str, password: str): LoginOutcome {\n",
    "\tlet hashed = hash_password(username, password);\n",
    "\tstore.prepare(\"INSERT INTO account (username, hash) VALUES (?, ?)\").run([username, hashed]);\n",
    "\tLoginOutcome { ok = true, message = \"registered\" }\n",
    "}\n",
    "\n",
    "async fun login(username: str, password: str): LoginOutcome {\n",
    "\tlet hashed = hash_password(username, password);\n",
    "\tmatch store.prepare(\"SELECT hash FROM account WHERE username = ?\").first([username]) {\n",
    "\t\tSome(let row) => if row.text(\"hash\") == hashed {\n",
    "\t\t\tLoginOutcome { ok = true, message = \"welcome \" + username }\n",
    "\t\t} else {\n",
    "\t\t\tLoginOutcome { ok = false, message = \"wrong password\" }\n",
    "\t\t},\n",
    "\t\tNone => LoginOutcome { ok = false, message = \"no such account\" },\n",
    "\t}\n",
    "}\n",
    "\n",
    "async fun main() {\n",
    "\tregister(\"ada\", \"lovelace1\");\n",
    "\tlet server = Server {\n",
    "\t\tport = 0,\n",
    "\t\thost = None,\n",
    "\t\trequest_handler = |request| answer(request),\n",
    "\t\ton_start = |started| print(i\"vilan-test-port={started.port()}\"),\n",
    "\t\ton_stop = |stopped| {},\n",
    "\t\tupgrade_handler = None,\n",
    "\t\tbody_limits = BodyLimits::new(),\n",
    "\t\ttimeouts = ServerTimeouts::new(),\n",
    "\t\tnode = None,\n",
    "\t};\n",
    "\tserver.start();\n",
    "}\n",
    "\n",
    "async fun answer(request: Request): Response {\n",
    "\tif request.path() == \"/api/login\" && request.method() == \"POST\" {\n",
    "\t\tlet pair = List<str>::from_json(request.body()).unwrap_or([]);\n",
    "\t\tlet outcome = if pair.len() == 2 {\n",
    "\t\t\tlogin(pair.get(0).unwrap_or(\"\"), pair.get(1).unwrap_or(\"\"))\n",
    "\t\t} else {\n",
    "\t\t\tLoginOutcome { ok = false, message = \"malformed call\" }\n",
    "\t\t};\n",
    "\t\tret Response::builder()\n",
    "\t\t\t.set_header(\"Content-Type\", \"application/json\")\n",
    "\t\t\t.body(outcome.to_json())\n",
    "\t\t\t.build();\n",
    "\t}\n",
    "\tResponse::builder()\n",
    "\t\t.set_header(\"Content-Type\", \"text/html\")\n",
    "\t\t.body(\"<!doctype html><title>shape</title>\")\n",
    "\t\t.build()\n",
    "}\n",
);

/// **F18 slice 3**: `Server::builder()` — the shipped spelling, which every
/// server before this pin had to avoid for the `Server` struct literal — builds
/// natively and serves a build over a real socket, byte-for-byte with node,
/// INCLUDING `serve_build`'s conditional-GET arm.
///
/// The chain is the one kolt's server writes: `serve_build(require_build(..))`
/// (which reads the leg's manifest through `std::fs::stat` and `readFile` at
/// boot), `cache_build` with a validating policy, `on_request` for every path
/// the build does not claim, `on_start`. Three exchanges, each compared whole
/// between the legs (status, the headers the program and std set, the body):
/// the artifact with its `ETag` and `Cache-Control`; a REVALIDATION with that
/// `ETag` in `If-None-Match`, which is the `304` with no body and no length
/// (node sends none, and neither may this runtime — `Content-Length: 0` was
/// what it sent before this slice); and the fallback.
///
/// Red at the Order 40 seal: `Server::builder()` was refused by name (the
/// mutating `Bytes` bindings, `now_millis`, SHA-1), then — past those — rustc
/// refused fourteen emitted errors across five lowering classes (a `&mut` loan
/// handed on, a literal beside a `u32`, a consumed place read at a `let`, a
/// tuple, a field; an `async` hook in an `Option` field).
#[test]
fn the_builder_serves_its_build_and_revalidates_it_over_a_real_socket() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_builder.vl"), BUILDER_PROBE)
        .expect("write the probe program");
    let dist = staged.join("dist");
    std::fs::create_dir_all(&dist).expect("create the build directory");
    std::fs::write(dist.join("client.js"), "console.log(\"client\");\n")
        .expect("write the artifact");
    std::fs::write(
        dist.join("client.chunks.json"),
        "{\"leg\":\"client\",\"entry\":\"client.js\",\"styles\":null,\
         \"classic_script\":false,\"chunks\":[],\"assets\":[]}",
    )
    .expect("write the build manifest");

    let built = vilan(&staged)
        .args(["build", "--backend", "rust", "native_probe_builder.vl"])
        .output()
        .expect("build the server natively");
    assert!(
        built.status.success(),
        "the native leg did not build:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let binary = String::from_utf8_lossy(&built.stdout)
        .lines()
        .find_map(|line| line.split(" -> ").nth(1).map(str::to_string))
        .expect("`vilan build` says where the binary is");
    let mut native_command = Command::new(staged.join(&binary));
    native_command.current_dir(&staged);
    let native = revalidated_exchanges(native_command);

    let bundled = vilan(&staged)
        .args(["build", "native_probe_builder.vl"])
        .output()
        .expect("build the server for node");
    assert!(
        bundled.status.success(),
        "the JS leg did not build:\n{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
    let mut node = Command::new("node");
    node.current_dir(&staged).arg("native_probe_builder.mjs");
    let javascript = revalidated_exchanges(node);

    assert_eq!(
        native, javascript,
        "the two backends must answer the same three exchanges"
    );
    let [artifact, revalidated, fallback] = &native[..] else {
        panic!("three exchanges, got {native:?}");
    };
    assert_eq!(artifact.status, "HTTP/1.1 200 OK");
    assert_eq!(artifact.body, "console.log(\"client\");\n");
    assert!(
        artifact
            .headers
            .iter()
            .any(|line| line.starts_with("ETag: \""))
            && artifact
                .headers
                .iter()
                .any(|line| line == "Cache-Control: no-cache"),
        "the validating policy's headers: {:?}",
        artifact.headers
    );
    assert_eq!(revalidated.status, "HTTP/1.1 304 Not Modified");
    assert_eq!(revalidated.body, "");
    assert!(
        !revalidated
            .headers
            .iter()
            .any(|line| line.starts_with("Content-Length")),
        "a 304 declares no length: {:?}",
        revalidated.headers
    );
    assert_eq!(fallback.status, "HTTP/1.1 200 OK");
    assert_eq!(fallback.body, "fallback /other");
}

/// The artifact, its revalidation with the `ETag` the first answer carried,
/// and a path the build does not claim — over one spawned server.
fn revalidated_exchanges(mut command: Command) -> Vec<ServedRequest> {
    let server = ServerUnderTest::spawn(&mut command);
    let port = server.port();
    let artifact = ServedRequest::exchange(port, "GET", "/client.js", "");
    let etag = artifact
        .headers
        .iter()
        .find_map(|line| line.strip_prefix("ETag: "))
        .unwrap_or("\"none\"")
        .to_string();
    let revalidated = ServedRequest::exchange_with(
        port,
        "GET",
        "/client.js",
        &format!("If-None-Match: {etag}\r\n"),
        "",
    );
    let fallback = ServedRequest::exchange(port, "GET", "/other", "");
    vec![artifact, revalidated, fallback]
}

const BUILDER_PROBE: &str = concat!(
    "import std::build::require_build;\n",
    "import std::http::{ CachePolicy, Response, Server };\n",
    "import std::io::print;\n",
    "\n",
    "async fun main() {\n",
    "\tlet build = require_build(\"client\");\n",
    "\tServer::builder()\n",
    "\t\t.port(0)\n",
    "\t\t.serve_build(build)\n",
    "\t\t.cache_build(|url| CachePolicy::validated().cache_control(\"no-cache\"))\n",
    "\t\t.on_request(|request| Response::builder()\n",
    "\t\t\t.set_header(\"Content-Type\", \"text/plain\")\n",
    "\t\t\t.body(i\"fallback {request.path()}\")\n",
    "\t\t\t.build())\n",
    "\t\t.on_start(|server| print(i\"vilan-test-port={server.port()}\"))\n",
    "\t\t.build()\n",
    "\t\t.start();\n",
    "}\n",
);

/// Rule 1's copy at EVERY position that consumes a place read, for the types
/// the JS backend never copies (`str`, `Option`, enums, handles): a `let`, a
/// struct literal's field, a list and a tuple element, an assignment, a `push`,
/// a subscript read out of a `Vec` at a `let` and at a tail, and a FIELD handed
/// to a call while its struct is read again. Each was a use-after-move (or a
/// move out of a `Vec`) natively — eleven rustc errors at the Order 40 seal —
/// and all of them are on `Server::builder()`'s std path.
#[test]
fn a_consumed_place_read_is_copied_at_every_consuming_position() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_consumed.vl"), CONSUMED_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_consumed.vl"),
        Verdict::Identical,
        "a place read into a consuming position is a copy on both backends"
    );
}

const CONSUMED_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::option::Option::{ self, None, Some };\n",
    "\n",
    "struct Asset {\n",
    "\tname: str,\n",
    "\tkind: Option<str>,\n",
    "}\n",
    "\n",
    "fun describe(name: str, kind: Option<str>): str {\n",
    "\tlet shown: str = kind.unwrap_or(\"-\");\n",
    "\tname + \":\" + shown\n",
    "}\n",
    "\n",
    "fun last(path: str): str {\n",
    "\tlet parts = path.split(\"/\");\n",
    "\tparts[parts.len() - 1]\n",
    "}\n",
    "\n",
    "fun kind_of(asset: Asset): Option<str> {\n",
    "\tasset.kind\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet parts = \"a/b/c\".split(\"/\");\n",
    "\tlet first = parts[0];\n",
    "\tlet copy = first;\n",
    "\tprint(i\"{first} {copy} {last(\"x/y\")} {parts[1]}\");\n",
    "\tlet asset = Asset { name = \"logo\", kind = Some(\"svg\") };\n",
    "\tprint(describe(asset.name, asset.kind));\n",
    "\tlet again = asset;\n",
    "\tlet kind: str = kind_of(asset).unwrap_or(\"?\");\n",
    "\tprint(i\"{asset.name} {again.name} {kind}\");\n",
    "\tmut kept: List<(str, i32)> = [];\n",
    "\tfor entry in [(\"x\", 1), (\"y\", 2)] {\n",
    "\t\tlet (address, at) = entry;\n",
    "\t\tkept.push((address, at));\n",
    "\t\tif address == \"y\" {\n",
    "\t\t\tprint(i\"kept {address} at {at}\");\n",
    "\t\t}\n",
    "\t}\n",
    "\tprint(kept.len());\n",
    "\tlet maybe: Option<str> = Some(\"m\");\n",
    "\tlet other = maybe;\n",
    "\tlet built = Asset { name = first, kind = maybe };\n",
    "\tlet listed = [first, copy];\n",
    "\tmut target = \"t\";\n",
    "\ttarget = first;\n",
    "\tlet shown: str = maybe.unwrap_or(\"\");\n",
    "\tlet also: str = other.unwrap_or(\"\");\n",
    "\tprint(i\"{shown} {also} {built.name} {listed.len()} {target} {first}\");\n",
    "}\n",
);

/// A binding that IS a `&mut` loan — a `&mut` parameter, a `&mut self` — is
/// REBORROWED when handed to another `&mut` position (`&mut *loan`), not
/// borrowed again: `&mut loan` is a `&mut &mut T` that rustc takes only from a
/// `mut` binding. `[derive(Wire)]`'s `describe` hands its serializer on this
/// way, which is how `Server::builder()`'s rpc error encoding reached it.
#[test]
fn a_mutable_loan_is_reborrowed_when_it_is_handed_on() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_reborrow.vl"), REBORROW_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_reborrow.vl"),
        Verdict::Identical,
        "a forwarded `&mut` loan writes the caller's value on both backends"
    );
}

const REBORROW_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Counter {\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "impl Counter {\n",
    "\tfun bump(&mut self) {\n",
    "\t\tself.n = self.n + 1;\n",
    "\t}\n",
    "\tfun twice(&mut self) {\n",
    "\t\tself.bump();\n",
    "\t\tself.bump();\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun step(counter: &mut Counter) {\n",
    "\tcounter.bump();\n",
    "}\n",
    "\n",
    "fun forward(counter: &mut Counter) {\n",
    "\tstep(counter);\n",
    "\tcounter.twice();\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut counter = Counter { n = 0 };\n",
    "\tforward(&mut counter);\n",
    "\tprint(counter.n);\n",
    "}\n",
);

/// An unsuffixed literal takes its PARTNER'S width across a binary operator
/// (`unit >= 65` over a `u32` is a `u32` comparison), and a host binding's
/// argument takes its own parameter's type rather than the enclosing
/// position's (`let unit: u32 = "A".code_at(0)` — the index is an `i32`).
/// `std::string`'s `to_lowercase_ascii`, on `Request::header`'s path, is the
/// first shape; seven rustc errors at the Order 40 seal.
#[test]
fn a_literal_operand_takes_its_partners_width() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_partner.vl"), PARTNER_WIDTH_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_partner.vl"),
        Verdict::Identical,
        "a literal beside a `u32` is a `u32` on both backends"
    );
}

const PARTNER_WIDTH_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tlet unit: u32 = \"A\".code_at(0);\n",
    "\tlet other: u32 = 70;\n",
    "\tlet wide: u53 = 9;\n",
    "\tprint(i\"{unit >= 65 && unit <= 90} {other > 65} {unit == 65} {unit - 65}\");\n",
    // A literal on the LEFT is B389's (solver-41): the analyzer refuses it
    // before either backend sees it, so only right-hand literals are here.
    "\tprint(i\"{wide * 2 > 17} {(wide + 1) == 10}\");\n",
    "}\n",
);

/// A closure TYPE written over a VIEW (`|&mut T| void`, `|&T| U`) takes its
/// argument by reference natively, as the literal landing in it binds it —
/// the analyzer records the `&`/`&mut` the type itself erases
/// (`Program::closure_type_parameter_views`). `SignalCell::update(|&mut list|
/// ..)` is the shape everything reactive writes through (kolt's store, the
/// keyed rpc mirrors, `ListCell`), and it was refused ("an unresolved type")
/// at the Order 40 seal; a user function taking one is here too.
#[test]
fn a_closure_type_over_a_view_takes_its_argument_by_reference() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_views.vl"), VIEW_CLOSURE_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_views.vl"),
        Verdict::Identical,
        "a view-parameter closure writes the caller's value on both backends"
    );
}

const VIEW_CLOSURE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::hash_map::HashMap;\n",
    "import std::reactive::{ Signal, SignalCell };\n",
    "\n",
    "struct Counter {\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "fun apply(counter: &mut Counter, step: |&mut Counter| void) {\n",
    "\tstep(counter);\n",
    "\tstep(counter);\n",
    "}\n",
    "\n",
    "fun peek(counter: &Counter, read: |&Counter| i32): i32 {\n",
    "\tread(counter)\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut counter = Counter { n = 1 };\n",
    "\tapply(&mut counter, |&mut held| {\n",
    "\t\theld.n = held.n * 3;\n",
    "\t});\n",
    "\tprint(peek(&counter, |&held| held.n + 1));\n",
    "\tlet list: SignalCell<List<i32>> = SignalCell::new([]);\n",
    "\tlist.update(|&mut items| {\n",
    "\t\titems.push(4);\n",
    "\t\titems.push(5);\n",
    "\t});\n",
    "\tlet names: SignalCell<HashMap<str, i32>> = Signal::new(HashMap::new());\n",
    "\tnames.update(|&mut entries| {\n",
    "\t\tentries.insert(\"a\", 1);\n",
    "\t});\n",
    "\tprint(i\"{counter.n} {list.get().len()} {names.get().len()}\");\n",
    "}\n",
);

/// The one shape a closure-over-a-view cannot take natively, refused BY NAME
/// at compile time: a closure handed `update`'s `&mut` view that reads the
/// SAME cell again inside it. The JS backend answers the in-progress value (the
/// view and the cell are one object); natively the view is a live `RefMut` and
/// the read a second borrow, which safe Rust answers with a panic — so it is
/// named rather than run. `signal-update.vl`'s last section is this shape, and
/// the whole-set differential counts it refused. The control beside it reads a
/// DIFFERENT cell inside the closure and builds, identical on both backends.
#[test]
fn a_reentrant_read_of_an_updated_cell_is_refused_by_name() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_reentrant.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::reactive::{ Signal, SignalCell };\n",
            "\n",
            "fun main() {\n",
            "\tlet todos: SignalCell<List<i32>> = Signal::new([1]);\n",
            "\ttodos.update(|&mut list| {\n",
            "\t\tlist.push(2);\n",
            "\t\tprint(todos.get().len());\n",
            "\t});\n",
            "}\n",
        ),
    )
    .expect("write the refused probe");
    std::fs::write(
        staged.join("native_probe_other_cell.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::reactive::{ Signal, SignalCell };\n",
            "\n",
            "fun main() {\n",
            "\tlet todos: SignalCell<List<i32>> = Signal::new([1]);\n",
            "\tlet other: SignalCell<List<i32>> = Signal::new([7, 8]);\n",
            "\ttodos.update(|&mut list| {\n",
            "\t\tlist.push(other.get().len().as_i32());\n",
            "\t});\n",
            "\tprint(todos.get());\n",
            "}\n",
        ),
    )
    .expect("write the control");
    match compare(&staged, "native_probe_reentrant.vl") {
        Verdict::Refused(reason) => assert!(
            reason.contains("reads the same place again"),
            "refused, and for this reason: {reason}"
        ),
        other => panic!("a reentrant read of an updated cell must be refused by name: {other:?}"),
    }
    assert_eq!(
        compare(&staged, "native_probe_other_cell.vl"),
        Verdict::Identical,
        "reading a different cell inside the closure is not the refused shape"
    );
}

/// A statement takes no expectation from the block around it (I5 S2's hand
/// loops met this in `std::json`): a `usize` counter walked down inside an `if`
/// arm of a function answering `i32` emitted its condition's literal at the
/// function's width, `while (index > (0i32))`, and rustc refused it. Both arm
/// orders and a plain body, so the fix is not one position's.
#[test]
fn a_loop_inside_an_arm_takes_no_expectation_from_the_function() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_arm_loop.vl"), ARM_LOOP_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_arm_loop.vl"),
        Verdict::Identical,
        "a loop's literals keep their own width inside an arm"
    );
}

const ARM_LOOP_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun down(xs: List<i32>, flag: bool): i32 {\n",
    "\tif flag {\n",
    "\t\tmut index = xs.len();\n",
    "\t\tfor index > 0 {\n",
    "\t\t\tindex -= 1;\n",
    "\t\t\tprint(xs[index]);\n",
    "\t\t}\n",
    "\t\txs.len().as_i32()\n",
    "\t} else {\n",
    "\t\t0\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun up(xs: List<i32>, flag: bool): u53 {\n",
    "\tif !flag {\n",
    "\t\t0\n",
    "\t} else {\n",
    "\t\tmut at = 0;\n",
    "\t\tfor at < xs.len() {\n",
    "\t\t\tprint(xs[at]);\n",
    "\t\t\tat += 1;\n",
    "\t\t}\n",
    "\t\tat.as_u53()\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun count(xs: List<i32>): i32 {\n",
    "\tmut left = xs.len();\n",
    "\tfor left > 0 {\n",
    "\t\tleft -= 1;\n",
    "\t}\n",
    "\t7\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tprint(down([1, 2, 3], true));\n",
    "\tprint(up([4, 5], true));\n",
    "\tprint(count([6]));\n",
    "}\n",
);

/// A generic call whose binding the call itself leaves OPEN is closed by the
/// position it fills (B370's law on the generic-call path): `SignalCell::new([])`
/// under a `SignalCell<List<i32>>` annotation, `Signal::new(Map::new())` whose
/// argument's own binding is closed by the parameter the outer call binds, and a
/// variant whose payload leaves a parameter open (`Delta::Remove("k")`,
/// `Delta::Reset([1, 2])`) pushed into a `List<Delta<str, i32>>`. Refused at
/// the Order 40 seal ("an unresolved type").
#[test]
fn a_generic_call_left_open_is_closed_by_its_position() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_open.vl"), OPEN_BINDING_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_open.vl"),
        Verdict::Identical,
        "an open binding closed by its position builds the same value on both backends"
    );
}

const OPEN_BINDING_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::hash_map::HashMap;\n",
    "import std::reactive::{ Signal, SignalCell };\n",
    "\n",
    "enum Delta<K, T> {\n",
    "\tReset(List<T>),\n",
    "\tRemove(K),\n",
    "}\n",
    "\n",
    "fun count_resets(ops: List<Delta<str, i32>>): usize {\n",
    "\tmut resets = 0;\n",
    "\tfor op in ops {\n",
    "\t\tmatch op {\n",
    "\t\t\tDelta::Reset(let items) => resets += items.len(),\n",
    "\t\t\tDelta::Remove(let _key) => {},\n",
    "\t\t}\n",
    "\t}\n",
    "\tresets\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet cell: SignalCell<List<i32>> = SignalCell::new([]);\n",
    "\tlet named: SignalCell<HashMap<str, i32>> = Signal::new(HashMap::new());\n",
    "\tmut ops: List<Delta<str, i32>> = [];\n",
    "\tops.push(Delta::Reset([1, 2]));\n",
    "\tops.push(Delta::Remove(\"k\"));\n",
    "\tprint(i\"{cell.get().len()} {named.get().len()} {ops.len()} {count_resets(ops)}\");\n",
    "}\n",
);

/// Four lowering gaps kolt's server shape reached, each general: a `const`
/// expression's COMPUTED value in place of its subtree (`const
/// asset::read(..)`, as the JS emitter serializes it); a `str` literal NESTED in
/// a `match` pattern (`Some("api")` over an `Option<str>`, now a binding and a
/// guard); an unannotated function's return type from the analyzer's own
/// inference (`is_fingerprinted`'s bare `true` tail had emitted `-> ()`); and a
/// NESTED closure's destructured parameters kept out of the outer closure's
/// captures (`|(k, _)| k == key` inside `get_post_var`).
#[test]
fn the_kolt_shapes_lowering_gaps_build_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_lowering.vl"), KOLT_LOWERING_PROBE)
        .expect("write the probe program");
    std::fs::write(staged.join("native-head.txt"), "baked at build time")
        .expect("write the asset the probe reads at build time");
    assert_eq!(
        compare(&staged, "native_probe_lowering.vl"),
        Verdict::Identical,
        "the four shapes print the same on both backends"
    );
}

const KOLT_LOWERING_PROBE: &str = concat!(
    "import std::web::asset;\n",
    "import std::io::print;\n",
    "import std::option::Option::{ self, None, Some };\n",
    "\n",
    "fun is_short(text: str) {\n",
    "\tif text.len() > 3 {\n",
    "\t\tret false;\n",
    "\t}\n",
    "\ttrue\n",
    "}\n",
    "\n",
    "fun route(parts: List<str>): str {\n",
    "\tmatch parts.get(0) {\n",
    "\t\tSome(\"api\") => match parts.get(1) {\n",
    "\t\t\tSome(\"login\") => \"login\",\n",
    "\t\t\tSome(let other) => \"api:\" + other,\n",
    "\t\t\tNone => \"api\",\n",
    "\t\t},\n",
    "\t\tSome(let first) => \"page:\" + first,\n",
    "\t\tNone => \"root\",\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet pairs = [(\"a\", 1), (\"b\", 2)];\n",
    "\tlet find = |key: str| pairs.find(|(k, _)| k == key).map(|(_, v)| v);\n",
    "\tprint(i\"{is_short(\"ab\")} {is_short(\"abcd\")}\");\n",
    "\tprint(route([\"api\", \"login\"]));\n",
    "\tprint(route([\"api\", \"x\"]));\n",
    "\tprint(route([\"home\"]));\n",
    "\tprint(route([]));\n",
    "\tprint(find(\"b\").unwrap_or(0));\n",
    "\tprint(const asset::read(\"native-head.txt\"));\n",
    "}\n",
);

/// **F34**: the two reactive COMBINATORS build natively. `map<U>` is a trait
/// DEFAULT with a generic parameter of its own, reached through a dispatch the
/// analyzer records no value for — `U` is bound from the closure argument
/// (`|n| n * 10` against `|T| U`), and the default is one instance per binding
/// of it as well as per receiver. `flatten` is written with `?` lifts
/// (`inner_subscription.read()?.dispose()`), which lower to a `match` that
/// rebuilds the bad half. Both refused at the Order 40 seal (`parameter 1 of
/// map`; `a ? lift`); `reactive.vl`, `reactive-on-change.vl`,
/// `reactive-flatten.vl` and `iterator-adapters.vl` flip with them, and two of
/// those are in [`DEFAULT_SUITE`]. A142 S1 renamed `map` to `derive` and made
/// the total join `switch(|inner| inner)`; the probes seal what they read with
/// `.memo()`, since a pipe has no `get`.
#[test]
fn the_reactive_combinators_map_and_flatten_build_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_map.vl"), MAP_PROBE).expect("write the map probe");
    std::fs::write(staged.join("native_probe_flatten.vl"), FLATTEN_PROBE)
        .expect("write the flatten probe");
    for program in ["native_probe_map.vl", "native_probe_flatten.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: a derived signal must print the same on both backends"
        );
    }
}

/// **F34 on A124 S2b's nodes**: a `.cell()` chain (`map` into a cached cell,
/// mapped again and cached again) and a `.distinct()` node that passes a change
/// on only when the value differs — its subscriber counts the changes that got
/// through — build natively and print the same as node.
#[test]
fn a_cell_chain_and_a_distinct_node_build_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_cell.vl"), CELL_CHAIN_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_cell.vl"),
        Verdict::Identical,
        "a `.cell()` chain and a `.distinct()` must print the same on both backends"
    );
}

const CELL_CHAIN_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Signal, SignalCell, Source };\n",
    "\n",
    "fun main() {\n",
    "\tlet count = SignalCell::new(1);\n",
    "\tlet scaled = count.derive(|n| n * 10).memo();\n",
    "\tlet labelled = scaled.derive(|n| i\"#{n}\").memo();\n",
    "\tlet parity = count.derive(|n| n % 2).distinct().memo();\n",
    "\tmut changes = 0;\n",
    "\tlet _watch = parity.sub(|value| {\n",
    "\t\tchanges += 1;\n",
    "\t});\n",
    "\tcount.set(3);\n",
    "\tcount.set(4);\n",
    "\tcount.set(6);\n",
    "\tlet now: i32 = scaled.get();\n",
    "\tlet label: str = labelled.get();\n",
    "\tlet odd: i32 = parity.get();\n",
    "\tprint(i\"{now} {label} {odd} {changes}\");\n",
    "}\n",
);

const MAP_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Signal, SignalCell, Source };\n",
    "\n",
    "fun main() {\n",
    "\tlet count = SignalCell::new(1);\n",
    "\tlet scaled = count.derive(|n| n * 10).memo();\n",
    "\tlet labelled = scaled.derive(|n| i\"#{n}\").memo();\n",
    "\tlet halves = count.derive(|n| n.as_f64() / 2.0).memo();\n",
    "\tcount.set(4);\n",
    "\tlet now: i32 = scaled.get();\n",
    "\tlet label: str = labelled.get();\n",
    "\tlet half: f64 = halves.get();\n",
    "\tprint(i\"{now} {label} {half}\");\n",
    "\tcount.set(5);\n",
    "\tlet later: i32 = scaled.get();\n",
    "\tprint(later);\n",
    "}\n",
);

const FLATTEN_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Signal, SignalCell, Source };\n",
    "\n",
    "fun main() {\n",
    "\tlet first = SignalCell::new(1);\n",
    "\tlet second = SignalCell::new(2);\n",
    "\tlet chosen = SignalCell::new(first);\n",
    "\tlet joined = chosen.switch(|inner: SignalCell<i32>| inner).memo();\n",
    "\tfirst.set(10);\n",
    "\tchosen.set(second);\n",
    "\tsecond.set(20);\n",
    "\tprint(joined.get());\n",
    "}\n",
);

/// Builds `program` (already staged) natively and for node, and answers the
/// two commands that START each leg's server: the native binary and `node
/// <program>.mjs`, both run from the staging directory so a relative `dist/`
/// and a `const asset::read` beside the program resolve the same way.
fn both_servers(staged: &Path, program: &str) -> (Command, Command) {
    let built = vilan(staged)
        .args(["build", "--backend", "rust", program])
        .output()
        .expect("build the server natively");
    assert!(
        built.status.success(),
        "the native leg did not build:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let binary = String::from_utf8_lossy(&built.stdout)
        .lines()
        .find_map(|line| line.split(" -> ").nth(1).map(str::to_string))
        .expect("`vilan build` says where the binary is");
    let bundled = vilan(staged)
        .args(["build", program])
        .output()
        .expect("build the server for node");
    assert!(
        bundled.status.success(),
        "the JS leg did not build:\n{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
    let mut native = Command::new(staged.join(&binary));
    native.current_dir(staged);
    let mut node = Command::new("node");
    node.current_dir(staged).arg(program.replace(".vl", ".mjs"));
    (native, node)
}

/// Builds a client program for node (the node client is these pins' fixed
/// leg; `f1_s1b_a_native_rpc_client_sees_the_same_wire_from_both_servers`
/// builds the same client natively too).
fn build_client(staged: &Path, program: &str) {
    let bundled = vilan(staged)
        .args(["build", program])
        .output()
        .expect("build the client for node");
    assert!(
        bundled.status.success(),
        "the client did not build:\n{}",
        String::from_utf8_lossy(&bundled.stderr)
    );
}

/// Runs a node client to completion under a LIVENESS bound (the clients exit
/// by themselves; the bound only turns a hang into a failure), and answers its
/// stdout.
fn run_client(staged: &Path, program: &str, environment: &[(&str, String)]) -> String {
    let mut command = Command::new("node");
    command
        .current_dir(staged)
        .arg(program.replace(".vl", ".mjs"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    for (name, value) in environment {
        command.env(name, value);
    }
    let mut child = command.spawn().expect("spawn the client");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        if child.try_wait().expect("poll the client").is_some() {
            break;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("the client never finished");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut out = String::new();
    child
        .stdout
        .take()
        .expect("the client's stdout")
        .read_to_string(&mut out)
        .expect("read the client's stdout");
    out
}

/// **F18 slice 3 — the rpc server natively.** `service_layer.rs`'s keyed pin
/// (A39) with its two halves pulled apart: the SERVER — a `[service]` with an
/// `[expose]` and an `[expose(keyed)]` field, mounted with `Service::new` on
/// `Server::builder()` — is built by each backend in turn, and the CLIENT,
/// always node, connects over the upgrade handover (a real RFC 6455 accept key,
/// computed by `vilan_rt::crypto`), holds a PER-KEY subscription on the keyed
/// mirror, posts, edits, and prints what its mirrors hold and the contract hash
/// it computed.
///
/// The client's whole stdout is compared between the two servers, and the
/// server's own announced contract hash is compared with the client's — the
/// wire is byte-identical to node's exactly when a vilan client cannot tell
/// the two servers apart, and the hash is unmoved exactly when the native
/// server hashes its contract as node does (a moved hash is a client refused
/// as `Contract`, which the verbatim lines below would red on).
///
/// Red at the Order 40 seal: `Server::builder()` refused by name; past it, the
/// rpc path reached `SignalCell::update(|&mut store| ..)` (a closure TYPE's view
/// parameter, which the type erased), `Signal::new(Map::new())` (a binding the
/// position closes), `keyed_diff`'s `ops.push(Delta::Reset(..))` (an open
/// variant parameter), a `self` captured into a stored closure, and a context
/// argument the dispatched `SignalCell::sub` does not take.
#[test]
fn the_keyed_rpc_service_answers_a_node_client_the_same_from_a_native_server() {
    let staged = stage();
    std::fs::write(
        staged.join("native_keyed_server.vl"),
        include_str!("native/keyed_chat_server.vl"),
    )
    .expect("write the server");
    std::fs::write(
        staged.join("native_keyed_client.vl"),
        include_str!("native/keyed_chat_client.vl"),
    )
    .expect("write the client");
    build_client(&staged, "native_keyed_client.vl");
    let (mut native_command, mut node_command) = both_servers(&staged, "native_keyed_server.vl");
    let serve = |command: &mut Command| {
        let server = ServerUnderTest::spawn(command);
        let answered = run_client(
            &staged,
            "native_keyed_client.vl",
            &[("CHAT_PORT", server.port().to_string())],
        );
        let contract = server
            .announcement
            .split_whitespace()
            .find_map(|field| field.strip_prefix("contract="))
            .unwrap_or_default()
            .to_string();
        (answered, contract)
    };
    let (native, native_contract) = serve(&mut native_command);
    let (javascript, node_contract) = serve(&mut node_command);
    assert_eq!(
        native, javascript,
        "a node client must see the same wire from both servers"
    );
    assert_eq!(
        native_contract, node_contract,
        "the contract hash is unmoved"
    );
    for line in [
        "post:2",
        "edit:true",
        "m2:world again",
        "held:m2=world again ",
        "topic-held:general",
        "fault:false",
    ] {
        assert!(
            native.lines().any(|answered| answered == line),
            "the client's `{line}` over the native server:\n{native}"
        );
    }
    assert!(
        native
            .lines()
            .any(|line| line == format!("hash:{native_contract}")),
        "the client's contract hash is the server's own ({native_contract}):\n{native}"
    );
}

/// Runs a client COMMAND to completion under a liveness bound (the clients
/// exit by themselves) and answers its stdout — [`run_client`] for a client
/// of either backend.
fn run_client_command(command: &mut Command, environment: &[(&str, String)]) -> String {
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    for (name, value) in environment {
        command.env(name, value);
    }
    let mut child = command.spawn().expect("spawn the client");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        if child.try_wait().expect("poll the client").is_some() {
            break;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("the client never finished");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut out = String::new();
    child
        .stdout
        .take()
        .expect("the client's stdout")
        .read_to_string(&mut out)
        .expect("read the client's stdout");
    out
}

/// **F1 S1b — the rpc CLIENT natively.** The keyed pin's client half
/// (`native/keyed_chat_client.vl`, unchanged) built by BOTH backends, and each
/// build run against BOTH servers: the generated `ChatClient::connect` dials
/// over `vilan_rt::ws` (the upgrade, the `vilan-rpc` offer, the accept check,
/// masked frames), verifies the contract, attaches both mirrors, holds a
/// per-key subscription, calls both rpcs and closes. All four pairings print
/// the same lines, and the node client against the node server — the pairing
/// that predates this slice — is the reference.
#[test]
fn f1_s1b_a_native_rpc_client_sees_the_same_wire_from_both_servers() {
    let staged = stage();
    std::fs::write(
        staged.join("native_keyed_server.vl"),
        include_str!("native/keyed_chat_server.vl"),
    )
    .expect("write the server");
    std::fs::write(
        staged.join("native_keyed_client.vl"),
        include_str!("native/keyed_chat_client.vl"),
    )
    .expect("write the client");
    let (mut native_server, mut node_server) = both_servers(&staged, "native_keyed_server.vl");
    let (mut native_client, mut node_client) = both_servers(&staged, "native_keyed_client.vl");
    let mut answers = Vec::new();
    for (server_name, server_command) in
        [("native", &mut native_server), ("node", &mut node_server)]
    {
        for (client_name, client_command) in
            [("native", &mut native_client), ("node", &mut node_client)]
        {
            let server = ServerUnderTest::spawn(server_command);
            let answered =
                run_client_command(client_command, &[("CHAT_PORT", server.port().to_string())]);
            answers.push((
                format!("{client_name} client, {server_name} server"),
                answered,
            ));
        }
    }
    let reference = answers
        .iter()
        .find(|(pairing, _)| pairing == "node client, node server")
        .map(|(_, answered)| answered.clone())
        .expect("the reference pairing ran");
    for line in [
        "post:2",
        "edit:true",
        "m2:world again",
        "held:m2=world again ",
        "topic-held:general",
        "fault:false",
    ] {
        assert!(
            reference.lines().any(|answered| answered == line),
            "the reference client's `{line}`:\n{reference}"
        );
    }
    for (pairing, answered) in &answers {
        assert_eq!(
            answered, &reference,
            "{pairing} must print what a node client prints against a node server"
        );
    }
}

/// F1 S1b: `wss://` is refused by the native client BY NAME — the native
/// backend has no TLS (`native-objective.md` S1) — where the node build dials
/// it. The refusal is the constructor's, at run time (the URL is a value), and
/// it says what to do instead.
#[test]
fn f1_s1b_a_native_wss_dial_is_refused_by_name() {
    let staged = stage();
    let file = "native_probe_wss_refused.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::io::print;\n",
            "import std::result::Result::{ self, Err, Ok };\n",
            "import std::rpc::connect_socket;\n",
            "\n",
            "async fun main() {\n",
            "\tprint(\"dialling\");\n",
            "\tmatch connect_socket(\"wss://127.0.0.1:9/\") {\n",
            "\t\tOk(let _duplex) => print(\"open\"),\n",
            "\t\tErr(let reason) => print(i\"err {reason}\"),\n",
            "\t}\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    let run = run_on(&staged, Some("rust"), file);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(run.stdout, "dialling\n");
    assert!(
        run.stderr
            .contains("the native backend has no TLS, so `wss://` is refused")
            && run.stderr.contains("wss://127.0.0.1:9/"),
        "{}",
        run.stderr
    );
}

/// F1 S1b: `guarded_async` answers a CANCELLED body as an `Err`, on both
/// backends — the JS helper's `catch` takes the `AbortError` an aborted
/// `__sleep` rejects with, and the native one re-raised the cancellation
/// instead, which carried a cancelled dial's backoff out through its nursery
/// (`dial_cancel.rs`'s backoff ordering, natively, failed the program).
#[test]
fn f1_s1b_guarded_async_catches_a_cancelled_body_on_both_backends() {
    let staged = stage();
    let file = "native_probe_guarded_abort.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::io::print;\n",
            "import std::result::Result::{ self, Err, Ok };\n",
            "import std::task::nursery;\n",
            "import std::time::sleep;\n",
            "\n",
            "[extern(\"__guarded_async\")]\n",
            "async external fun guarded<T>(body: async || T): Result<T, str>;\n",
            "\n",
            "fun wait(): bool {\n",
            "\tsleep(1000);\n",
            "\ttrue\n",
            "}\n",
            "\n",
            "async fun main() {\n",
            "\tlet answer = nursery(|n| {\n",
            "\t\tlet running = async guarded(|| wait());\n",
            "\t\tn.cancel();\n",
            "\t\tawait running\n",
            "\t});\n",
            "\tmatch answer {\n",
            "\t\tOk(let value) => print(i\"ok {value}\"),\n",
            "\t\tErr(let reason) => print(i\"err {reason}\"),\n",
            "\t}\n",
            "\tprint(\"after\");\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout, "err This operation was aborted\nafter\n",
            "{backend:?}"
        );
    }
}

/// **F18 slice 3's EXIT** — a program with the SHAPE of kolt's server leg,
/// `Server::builder()` as kolt writes it, built natively: an auth door
/// (`/api/register`, `/api/login`) decoding kolt's `List<List<str>>` POST body
/// through `parse_path` as kolt writes it and checking a hashed password in
/// SQLite; a per-connection rpc store (`Service::factory`) behind a handshake
/// gate (`authorize`) that looks the session token up in the same database; the
/// build served from its own description with kolt's fingerprint-aware
/// `cache_build`; and the `Document` shell (`const asset::read` in its head) for
/// every other path. The program lives in `native/kolt_shape_server.vl` and is
/// written from scratch — kolt is never copied into this tree.
///
/// Over ONE server: six HTTP exchanges, each byte for byte against node's
/// (status line, the headers the program and std set, the body): a register, a
/// good login (whose answer carries the session token), a wrong password, a
/// malformed call, a deep link answered by the shell, and the client bundle
/// with its validator. Then two node clients over the WebSocket upgrade: one
/// with the token — `whoami` is the identity the handshake settled, a PER-KEY
/// subscription sees its key's writes and no other — and one with a bogus
/// token, refused at the handshake. Both clients' stdout compared whole.
///
/// Non-vacuous by content: the bodies and the client's lines are asserted
/// verbatim, and the two logins differ only in the password.
///
/// **F40: the REAL password path.** The shape hashes as kolt's `store.vl` does —
/// PBKDF2-HMAC-SHA-512 at 100,000 rounds through a node:crypto `pbkdf2Sync` the
/// program binds itself, read back through the `Buffer`'s `toString("hex")`, a
/// salt and a session token from `std::crypto::random_bytes` — so both legs run
/// `vilan-rt-crypto`'s arithmetic against node's. The tokens are random by
/// design and are compared MASKED ([`mask_session_tokens`]); the authorized
/// client carries the real one, so a token the store did not keep is a refused
/// client. PBKDF2's bytes themselves are held to node's in
/// [`the_crypto_surface_answers_nodes_bytes_on_both_backends`]; kolt's own
/// `server.vl`, built natively on a scratch copy, is measured beside the
/// order's census (`sweeps/order42/native-42/`), where one backend's hash is
/// verified by the other over one database file.
#[test]
fn the_kolt_server_shape_serves_a_login_and_a_keyed_subscription_from_a_native_build() {
    let staged = stage();
    for (name, contents) in [
        (
            "native_kolt_server.vl",
            include_str!("native/kolt_shape_server.vl"),
        ),
        (
            "native_kolt_client.vl",
            include_str!("native/kolt_shape_client.vl"),
        ),
        ("server-head.html", include_str!("native/server-head.html")),
    ] {
        std::fs::write(staged.join(name), contents).expect("stage the exit program");
    }
    let dist = staged.join("dist");
    std::fs::create_dir_all(&dist).expect("create the build directory");
    std::fs::write(dist.join("client.js"), "console.log(\"client\");\n")
        .expect("write the artifact");
    std::fs::write(
        dist.join("client.chunks.json"),
        "{\"leg\":\"client\",\"entry\":\"client.js\",\"styles\":null,\
         \"classic_script\":false,\"chunks\":[],\"assets\":[]}",
    )
    .expect("write the build manifest");
    build_client(&staged, "native_kolt_client.vl");
    let (mut native_command, mut node_command) = both_servers(&staged, "native_kolt_server.vl");

    let serve = |command: &mut Command| {
        let server = ServerUnderTest::spawn(command);
        let port = server.port();
        let credentials = "[[\"username\",\"ada\"],[\"password\",\"lovelace1\"]]";
        let exchanges = vec![
            ServedRequest::exchange(port, "POST", "/api/register", credentials),
            ServedRequest::exchange(port, "POST", "/api/login", credentials),
            ServedRequest::exchange(
                port,
                "POST",
                "/api/login",
                "[[\"username\",\"ada\"],[\"password\",\"wrong-one\"]]",
            ),
            ServedRequest::exchange(port, "POST", "/api/login", "[[\"username\",\"ada\"]]"),
            ServedRequest::exchange(port, "GET", "/some/deep/link", ""),
            ServedRequest::exchange(port, "GET", "/client.js", ""),
        ];
        let token = exchanges[1]
            .body
            .split("\"token\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default()
            .to_string();
        let authorized = run_client(
            &staged,
            "native_kolt_client.vl",
            &[("KOLT_PORT", port.to_string()), ("KOLT_TOKEN", token)],
        );
        let refused = run_client(
            &staged,
            "native_kolt_client.vl",
            &[
                ("KOLT_PORT", port.to_string()),
                ("KOLT_TOKEN", "bogus".to_string()),
            ],
        );
        (exchanges, authorized, refused)
    };
    let mut native = serve(&mut native_command);
    let mut javascript = serve(&mut node_command);
    // F40: the salt and the session token are `random_bytes(32).to_hex()`
    // on both legs, as in kolt, so each body is compared with its tokens
    // MASKED — and the tokens themselves are held to what random ones must
    // be: 64 lowercase hex digits, fresh per session, never the other leg's.
    let native_tokens = mask_session_tokens(&mut native.0);
    let node_tokens = mask_session_tokens(&mut javascript.0);
    assert_eq!(
        native.0, javascript.0,
        "the six HTTP exchanges must be the same from both servers"
    );
    for tokens in [&native_tokens, &node_tokens] {
        assert_eq!(tokens.len(), 2, "register and login each open a session");
        assert_ne!(tokens[0], tokens[1], "a session token is fresh per session");
    }
    assert!(
        native_tokens
            .iter()
            .all(|token| !node_tokens.contains(token)),
        "two processes never draw the same token: {native_tokens:?} {node_tokens:?}"
    );
    assert_eq!(
        native.1, javascript.1,
        "the authorized client must see the same wire from both servers"
    );
    assert_eq!(
        native.2, javascript.2,
        "the refused client must be refused the same way by both servers"
    );

    let bodies: Vec<&str> = native
        .0
        .iter()
        .map(|exchange| exchange.body.as_str())
        .collect();
    assert_eq!(
        bodies[..4],
        [
            "{\"ok\":true,\"token\":\"<session token>\",\"message\":\"welcome ada\"}",
            "{\"ok\":true,\"token\":\"<session token>\",\"message\":\"welcome ada\"}",
            "{\"ok\":false,\"token\":\"\",\"message\":\"wrong password\"}",
            "malformed call",
        ]
    );
    assert_eq!(native.0[3].status, "HTTP/1.1 400 Bad Request");
    assert!(
        bodies[4].contains("<title>Kolt</title>")
            && bodies[4].contains("<meta name=\"shape\" content=\"kolt\">"),
        "the shell, with the head `const asset::read` baked in:\n{}",
        bodies[4]
    );
    assert_eq!(bodies[5], "console.log(\"client\");\n");
    assert!(
        native.0[5]
            .headers
            .iter()
            .any(|line| line == "Cache-Control: no-cache"),
        "an unfingerprinted artifact is validated, not immutable: {:?}",
        native.0[5].headers
    );
    for line in [
        "who:ada",
        "post:1",
        "m2:ada:world",
        "m2:ada:world again",
        "fault:false",
    ] {
        assert!(
            native.1.lines().any(|answered| answered == line),
            "the authorized client's `{line}` over the native server:\n{}",
            native.1
        );
    }
    assert!(
        !native.1.contains("m1"),
        "a per-key subscription sees ITS key and no other:\n{}",
        native.1
    );
    assert_eq!(native.2.trim(), "err:RpcError::Unauthorized");
}

/// Replaces every session token in `exchanges`' bodies — a run of exactly 64
/// lowercase hex digits, which is `random_bytes(32).to_hex()` — with a
/// placeholder, and answers the tokens in order. Anything that LOOKS like a
/// token but is not 64 lowercase hex stays in the body and fails the compare.
fn mask_session_tokens(exchanges: &mut [ServedRequest]) -> Vec<String> {
    let mut tokens = Vec::new();
    for exchange in exchanges {
        let mut masked = String::new();
        let mut rest = exchange.body.as_str();
        while let Some(start) = rest.find("\"token\":\"") {
            let (before, after) = rest.split_at(start + "\"token\":\"".len());
            masked.push_str(before);
            let end = after.find('"').unwrap_or(after.len());
            let token = &after[..end];
            if token.len() == 64
                && token
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                tokens.push(token.to_string());
                masked.push_str("<session token>");
            } else {
                masked.push_str(token);
            }
            rest = &after[end..];
        }
        masked.push_str(rest);
        exchange.body = masked;
    }
    tokens
}

/// The three exchanges the exit drives, over one spawned server.
struct ServedLogin {
    exchanges: Vec<ServedRequest>,
}

impl ServedLogin {
    fn take(mut command: Command) -> ServedLogin {
        let server = ServerUnderTest::spawn(&mut command);
        let port = server.port();
        let exchanges = [
            ("POST", "/api/login", "[\"ada\",\"lovelace1\"]"),
            ("POST", "/api/login", "[\"ada\",\"wrong\"]"),
            ("GET", "/", ""),
        ]
        .into_iter()
        .map(|(method, path, body)| ServedRequest::exchange(port, method, path, body))
        .collect();
        ServedLogin { exchanges }
    }
}

/// One request answered by a spawned server, and the pieces of the answer the
/// two backends can be held to.
#[derive(Debug, PartialEq, Eq)]
struct ServedRequest {
    status: String,
    headers: Vec<String>,
    body: String,
    announced_line: String,
}

impl ServedRequest {
    /// One request to an ALREADY-RUNNING server, so a test can drive several
    /// over one process. The body carries a `Content-Length`, which is the
    /// only framing `vilan_rt::http` accepts on the way in (a chunked request
    /// is refused with `411`, by design).
    ///
    /// `announced_line` is empty here: it belongs to the server, and a caller
    /// driving several exchanges has it from the spawn.
    fn exchange(port: u16, method: &str, path: &str, body: &str) -> ServedRequest {
        ServedRequest::exchange_with(port, method, path, "", body)
    }

    /// [`ServedRequest::exchange`] with extra request header lines (each ending
    /// `\r\n`) — how a revalidation sends its `If-None-Match`.
    fn exchange_with(
        port: u16,
        method: &str,
        path: &str,
        extra_headers: &str,
        body: &str,
    ) -> ServedRequest {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))
            .expect("connect to the port the server announced");
        stream
            .write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\
                     {extra_headers}Connection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .expect("send the request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read the response");
        let (head, body) = response
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("a response with a head and a body, got {response:?}"));
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default().to_string();
        ServedRequest {
            status,
            // node adds a `Date` of its own, which is dropped here so the two
            // legs can be compared whole — every other field, in order (F152
            // made the native head node's). See the exit's own comment for why
            // that is written down rather than normalised away silently.
            headers: lines
                .filter(|line| !line.starts_with("Date:"))
                .map(str::to_string)
                .collect(),
            body: body.to_string(),
            announced_line: String::new(),
        }
    }

    /// Spawns `command`, waits for the port IT bound, fetches `GET /`, and
    /// reaps the child.
    ///
    /// The child is killed on the way out of this function on every path,
    /// including a panic inside it, because [`ServerUnderTest`] owns it and its
    /// `Drop` does the kill — a failed assertion must not leak a listener into
    /// the rest of the suite.
    fn take(mut command: Command) -> ServedRequest {
        let server = ServerUnderTest::spawn(&mut command);
        let port = server.port();
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))
            .expect("connect to the port the server announced");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .expect("send the request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read the response");
        let (head, body) = response
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("a response with a head and a body, got {response:?}"));
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default().to_string();
        ServedRequest {
            status,
            headers: lines.map(str::to_string).collect(),
            body: body.to_string(),
            announced_line: server.announcement.clone(),
        }
    }
}

/// A spawned server whose port is the one it actually bound, killed on drop.
///
/// `support/port.rs` is the same mechanism for the e2e suites; this binary has
/// no `mod support`, and the twenty lines are cheaper than giving it one for a
/// single test.
struct ServerUnderTest {
    child: std::process::Child,
    announcement: String,
    port: u16,
}

impl ServerUnderTest {
    fn spawn(command: &mut Command) -> ServerUnderTest {
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("spawn the server");
        let stdout = child.stdout.take().expect("the server's stdout");
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = ServerUnderTest {
            child,
            announcement: String::new(),
            port: 0,
        };
        // A LIVENESS bound, not a claim about how fast a server boots: a green
        // spawn returns the moment the line lands.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "the server never announced its port");
            match lines.recv_timeout(remaining) {
                Ok(line) => {
                    if let Some(number) = line
                        .split_whitespace()
                        .find_map(|field| field.strip_prefix("vilan-test-port="))
                    {
                        let port: u16 = number.parse().expect("the announced port is a number");
                        assert_ne!(
                            port, 0,
                            "the server reported the port it ASKED for, not one it bound"
                        );
                        server.announcement = line;
                        server.port = port;
                        return server;
                    }
                }
                Err(_) => panic!("the server's stdout ended before it announced a port"),
            }
        }
    }

    fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for ServerUnderTest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// F45: `Server::stop()` ends a native server program as it ends a node one —
/// the listener closes, `on_stop` fires, the loop runs out of work, and the
/// process exits 0 — and `on_start` runs AFTER the turn that called
/// `start()`, as node's `'listening'` does (it ran inside `start()`
/// natively, so `print("main returned")` came second; found building this).
#[test]
fn a_stopped_server_ends_the_program_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_stop.vl"), STOP_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_stop.vl"),
        Verdict::Identical,
        "a server that stops itself must end the program, printing the same lines in the same \
         order on both backends"
    );
}

const STOP_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::http::{ BodyLimits, Server, Response, ServerTimeouts };\n",
    "import std::option::Option::None;\n",
    "\n",
    "fun main() {\n",
    "\tlet server = Server {\n",
    "\t\tport = 0,\n",
    "\t\thost = None,\n",
    "\t\trequest_handler = |request| Response::builder().body(\"hello\\n\").build(),\n",
    "\t\ton_start = |started| {\n",
    "\t\t\tprint(\"started\");\n",
    "\t\t\tstarted.stop();\n",
    "\t\t},\n",
    "\t\ton_stop = |stopped| print(\"stopped\"),\n",
    "\t\tupgrade_handler = None,\n",
    "\t\tbody_limits = BodyLimits::new(),\n",
    "\t\ttimeouts = ServerTimeouts::new(),\n",
    "\t\tnode = None,\n",
    "\t};\n",
    "\tserver.start();\n",
    "\tprint(\"main returned\");\n",
    "}\n",
);

/// A native server built from `program` and spawned with `environment`: the
/// child and the port it announced.
#[cfg(unix)]
struct SignalledServer {
    child: std::process::Child,
    port: u16,
}

#[cfg(unix)]
impl SignalledServer {
    fn spawn(staged: &Path, program: &str, environment: &[(&str, &str)]) -> SignalledServer {
        let built = vilan(staged)
            .args(["build", "--backend", "rust", program])
            .output()
            .expect("build the server natively");
        assert!(
            built.status.success(),
            "the native leg did not build:\n{}{}",
            String::from_utf8_lossy(&built.stdout),
            String::from_utf8_lossy(&built.stderr)
        );
        // The graceful stop is linked only by a program that serves.
        let manifest = std::fs::read_to_string(
            staged
                .join("dist")
                .join("native")
                .join(program.trim_end_matches(".vl"))
                .join("Cargo.toml"),
        )
        .expect("read the generated manifest");
        assert!(
            manifest.contains("vilan-rt-signal"),
            "a program that starts a server links the signal crate:\n{manifest}"
        );
        // F160: and the readiness wait its loop blocks in.
        assert!(
            manifest.contains("vilan-rt-poll"),
            "a program that starts a server links the readiness wait:\n{manifest}"
        );
        let binary = String::from_utf8_lossy(&built.stdout)
            .lines()
            .find_map(|line| line.split(" -> ").nth(1).map(str::to_string))
            .expect("`vilan build` says where the binary is");
        let mut command = Command::new(staged.join(&binary));
        command
            .current_dir(staged)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (name, value) in environment {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("spawn the server");
        let stdout = child.stdout.take().expect("the server's stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        let port = loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .expect("read the server's stdout");
            assert!(
                read > 0,
                "the server's stdout ended before it announced a port"
            );
            if let Some(number) = line.trim().strip_prefix("vilan-test-port=") {
                break number.parse().expect("the announced port is a number");
            }
        };
        SignalledServer { child, port }
    }

    fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .args([name, &self.child.id().to_string()])
            .status()
            .expect("run kill");
        assert!(sent.success(), "kill {name} must succeed");
    }

    /// Waits for the process to end — a LIVENESS bound, not a claim about how
    /// fast it stops — and answers its exit status and its stderr.
    fn finish(mut self) -> (std::process::ExitStatus, String) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("poll the server") {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server did not end after the signal"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        (status, stderr)
    }
}

#[cfg(unix)]
impl Drop for SignalledServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// F45 (Order 43's R-i, RULED: build): a native server STOPS on SIGTERM and
/// reaches its process end, so the leak census reads a server's cells at exit.
///
/// The kolt shape answers a login, takes a SIGTERM, and exits 0 — where node,
/// with no handler, dies of the signal — printing the census line the runtime
/// prints only after the program's thread has ended. A `#[cfg(unix)]` pin: the
/// signal is sent with `kill`, and Windows has no console equivalent a test
/// could send.
#[cfg(unix)]
#[test]
fn a_native_server_stops_on_sigterm_and_reaches_its_process_end() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_kolt_exit.vl"), KOLT_SHAPE_PROBE)
        .expect("write the probe program");
    let server = SignalledServer::spawn(
        &staged,
        "native_probe_kolt_exit.vl",
        &[("VILAN_NATIVE_LEAK_CENSUS", "1")],
    );
    let login =
        ServedRequest::exchange(server.port, "POST", "/api/login", "[\"ada\",\"lovelace1\"]");
    assert_eq!(login.body, "{\"ok\":true,\"message\":\"welcome ada\"}");
    server.signal("-TERM");
    let (status, stderr) = server.finish();
    assert_eq!(
        status.code(),
        Some(0),
        "a SIGTERM'd native server drains and exits 0 (stderr: {stderr})"
    );
    let census = stderr
        .lines()
        .find(|line| line.starts_with("vilan-native: cells minted="))
        .unwrap_or_else(|| panic!("the program reached no process end:\n{stderr}"));
    assert_eq!(
        census, KOLT_SHAPE_EXIT_CENSUS,
        "the kolt shape's exit census moved; a live cell is a cycle — read it before moving \
         this line"
    );
}

/// What the kolt shape's counted cells are at process end after one login and
/// a SIGTERM — F45's exit row, C14's gate reading a server for the first time.
#[cfg(unix)]
const KOLT_SHAPE_EXIT_CENSUS: &str = "vilan-native: cells minted=1 live=0";

/// F45: the SECOND termination signal ends the process at once — the answer
/// for a server whose open response never ends. The first stops the listener
/// (a new connection is refused, which is how the harness knows it landed —
/// no sleep stands in for it) while the open stream keeps the program alive;
/// the second exits 1 with the runtime's sentence.
#[cfg(unix)]
#[test]
fn a_second_termination_signal_ends_a_server_whose_stream_never_closes() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_open_stream.vl"),
        OPEN_STREAM_PROBE,
    )
    .expect("write the probe program");
    let mut server = SignalledServer::spawn(&staged, "native_probe_open_stream.vl", &[]);
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", server.port))
        .expect("connect to the announced port");
    stream
        .write_all(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .expect("send the request");
    let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            reader.read_line(&mut line).expect("read the stream") > 0,
            "the stream ended before its first chunk"
        );
        if line.contains("first") {
            break;
        }
    }
    server.signal("-TERM");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::net::TcpStream::connect(("127.0.0.1", server.port)).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first SIGTERM never closed the listener"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        server.child.try_wait().expect("poll the server").is_none(),
        "the open stream keeps the program alive after the first signal"
    );
    server.signal("-TERM");
    let (status, stderr) = server.finish();
    assert_eq!(
        status.code(),
        Some(1),
        "the second signal exits 1 (stderr: {stderr})"
    );
    assert!(
        stderr.contains("stopped by a second termination request"),
        "the runtime says why it stopped: {stderr}"
    );
    drop(stream);
}

/// F157: a termination ends the program once its servers have drained,
/// WHATEVER ELSE is pending — node, with no handler, dies of the signal and
/// abandons it all. Two shapes, each of which kept the native process alive
/// after the listener closed (the second signal then blamed "open
/// connections" that did not exist): a detached forever-loop task sleeping an
/// hour (kolt's `keep_storage_tidy`), and an `async fun main` that is itself
/// still suspended on an hour-long sleep, which ends without its value and
/// without a failure line. Each exits 0 on the FIRST signal with nothing on
/// stderr; the 60-second bound in `finish` is liveness only.
#[cfg(unix)]
#[test]
fn f157_a_termination_ends_the_program_whatever_else_is_pending() {
    let staged = stage();
    for (file, source) in [
        ("native_probe_detached_forever.vl", DETACHED_FOREVER_PROBE),
        ("native_probe_suspended_main.vl", SUSPENDED_MAIN_PROBE),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        let server = SignalledServer::spawn(&staged, file, &[]);
        let answered = ServedRequest::exchange(server.port, "GET", "/", "");
        assert_eq!(answered.body, "ok", "{file}");
        server.signal("-TERM");
        let (status, stderr) = server.finish();
        assert_eq!(
            status.code(),
            Some(0),
            "{file}: one SIGTERM ends it (stderr: {stderr})"
        );
        assert_eq!(stderr, "", "{file}: a graceful end says nothing");
    }
}

#[cfg(unix)]
const DETACHED_FOREVER_PROBE: &str = concat!(
    "import std::http::{ Response, Server };\n",
    "import std::time::sleep;\n",
    "\n",
    "fun tidy() {\n",
    "\tasync {\n",
    "\t\tfor {\n",
    "\t\t\tsleep(3600000);\n",
    "\t\t}\n",
    "\t};\n",
    "}\n",
    "\n",
    "async fun main() {\n",
    "\ttidy();\n",
    "\tServer::builder()\n",
    "\t\t.port(0)\n",
    "\t\t.on_request(|request| Response::builder().code(200).body(\"ok\").build())\n",
    "\t\t.on_start(|server| print(i\"vilan-test-port={server.port()}\"))\n",
    "\t\t.build()\n",
    "\t\t.start();\n",
    "}\n",
);

#[cfg(unix)]
const SUSPENDED_MAIN_PROBE: &str = concat!(
    "import std::http::{ Response, Server };\n",
    "import std::time::sleep;\n",
    "\n",
    "async fun main() {\n",
    "\tServer::builder()\n",
    "\t\t.port(0)\n",
    "\t\t.on_request(|request| Response::builder().code(200).body(\"ok\").build())\n",
    "\t\t.on_start(|server| print(i\"vilan-test-port={server.port()}\"))\n",
    "\t\t.build()\n",
    "\t\t.start();\n",
    "\tsleep(3600000);\n",
    "\tprint(\"main ended\");\n",
    "}\n",
);

#[cfg(unix)]
const OPEN_STREAM_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::http::{ BodyLimits, Server, Response, ServerTimeouts };\n",
    "import std::option::Option::None;\n",
    "\n",
    "fun main() {\n",
    "\tlet server = Server {\n",
    "\t\tport = 0,\n",
    "\t\thost = None,\n",
    "\t\trequest_handler = |request| Response::builder()\n",
    "\t\t\t.streaming(|stream| stream.send(\"first\\n\"))\n",
    "\t\t\t.build(),\n",
    "\t\ton_start = |started| print(i\"vilan-test-port={started.port()}\"),\n",
    "\t\ton_stop = |stopped| {},\n",
    "\t\tupgrade_handler = None,\n",
    "\t\tbody_limits = BodyLimits::new(),\n",
    "\t\ttimeouts = ServerTimeouts::new(),\n",
    "\t\tnode = None,\n",
    "\t};\n",
    "\tserver.start();\n",
    "}\n",
);

/// F25: a program that FAILS answers the same exit code on both backends, and
/// the native binary does not print Rust's panic banner.
///
/// Node prints the error and exits 1; Rust prints
/// `thread 'main' panicked at src/main.rs:N:M:`, a `note: run with
/// RUST_BACKTRACE=1` line, and exits 101. stdout is what the differential
/// compares and it was already identical, so this is about what a SHELL sees —
/// and a shell reading 101 where the JS build gave it 1 is one program
/// answering two different things.
///
/// Both the synchronous and the `async fun main` paths, because they are two
/// different emitted shapes: one wraps the body, the other wraps the
/// `block_on`.
/// **F32 (RULED (b), Order 40)**: `BigInt` is an `i128` natively, and the limit
/// is enforced at BOTH ends.
///
/// The two corpus programs that hold the inside of the range are in
/// [`DEFAULT_SUITE`]; this pin is the two edges, which no corpus program can
/// carry because each one fails on purpose. A literal past `i128` is refused at
/// COMPILE time naming the value and the range (and the JS backend builds the
/// same program, which is what makes the refusal a backend limit rather than a
/// language one). An operation that leaves the range TRAPS at run time with the
/// same sentence, where the JS backend — arbitrary precision — simply answers
/// the bigger number; the pin reads both, so a native build that wrapped to a
/// negative would red.
#[test]
fn a_bigint_past_the_native_limit_is_refused_and_an_overflow_traps() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_bigint.vl"), BIGINT_LIMIT_PROBE)
        .expect("write the probe");
    let refused = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_bigint.vl",
        ])
        .output()
        .expect("build the literal probe natively");
    assert!(!refused.status.success(), "the literal must be refused");
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(
        message.contains("is outside the native backend's range"),
        "the refusal names the rule: {message}"
    );
    assert!(
        message.contains("170141183460469231731687303715884105728"),
        "and the value it refused: {message}"
    );
    // The same program on the JS backend, where a `BigInt` really is arbitrary
    // precision — so this is a BACKEND limit and the message is honest.
    let javascript = vilan(&staged)
        .args(["run", "native_probe_bigint.vl"])
        .output()
        .expect("run the literal probe on the JS backend");
    assert!(javascript.status.success(), "the JS backend builds it");
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        "170141183460469231731687303715884105728n\n"
    );

    std::fs::write(
        staged.join("native_probe_bigint_trap.vl"),
        BIGINT_TRAP_PROBE,
    )
    .expect("write the trap probe");
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_bigint_trap.vl"])
        .output()
        .expect("run the trap probe natively");
    assert!(!native.status.success(), "the overflow ends the program");
    assert!(
        String::from_utf8_lossy(&native.stderr).contains("left the native backend's range"),
        "the trap names the rule: {}",
        String::from_utf8_lossy(&native.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "170141183460469231731687303715884105727n\n",
        "the value INSIDE the range printed first, with node's `n`"
    );
    let javascript = vilan(&staged)
        .args(["run", "native_probe_bigint_trap.vl"])
        .output()
        .expect("run the trap probe on the JS backend");
    assert!(
        javascript.status.success(),
        "arbitrary precision does not trap"
    );
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        "170141183460469231731687303715884105727n\n\
         170141183460469231731687303715884105728n\n"
    );
}

/// N120: a program whose arithmetic rustc can see overflowing at compile time
/// is refused by the native build — `deny(arithmetic_overflow)` — and the CLI
/// says so as the PROGRAM's overflow, naming the expression rustc underlined,
/// rather than accusing the backend. A conforming program does not overflow
/// (spec §7.2a; I5's ruling 2), and the JS backend runs on past one: the second
/// half of this pin is that very program printing on the JS backend.
///
/// Red before N120: the refusal ended in "`cargo build` refused the emitted
/// Rust. That is a BACKEND defect, not a defect in the vilan program".
#[test]
fn a_constant_overflow_is_reported_as_the_programs_not_the_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_overflow.vl"), OVERFLOW_PROBE)
        .expect("write the probe");
    let native = vilan(&staged)
        .args(["build", "--backend", "rust", "native_probe_overflow.vl"])
        .output()
        .expect("build the overflow probe natively");
    assert!(
        !native.status.success(),
        "rustc refuses the constant overflow"
    );
    let message = String::from_utf8_lossy(&native.stderr);
    assert!(
        message.contains("the PROGRAM overflows: rustc evaluated `((a_")
            // the emitted path is `src/main.rs` on unix and `src\main.rs` on windows
            && message.contains("+ (1i32)))` (the emitted Rust, src")
            && message.contains("main.rs:")
            && message.contains("attempt to compute `i32::MAX + 1_i32`, which would overflow")
            && message.contains("the JavaScript backend would have run on past it"),
        "the refusal names the program's overflow and the expression: {message}"
    );
    assert!(
        !message.contains("BACKEND defect"),
        "an overflow the program wrote is not a backend defect: {message}"
    );
    // N216: cargo's output is passed through as it runs now, and a failure is
    // not printed a second time from what was kept for the reading above:
    // rustc's refusal and cargo's trailer each appear ONCE, before the CLI's
    // own sentence.
    assert_eq!(
        message
            .matches("error: this arithmetic operation will overflow")
            .count(),
        1,
        "rustc's refusal is shown once: {message}"
    );
    assert_eq!(
        message.matches("error: could not compile").count(),
        1,
        "cargo's trailer is shown once: {message}"
    );
    assert!(
        message.find("error: could not compile") < message.find("the PROGRAM overflows"),
        "cargo's account first, then the reading of it: {message}"
    );
    let javascript = vilan(&staged)
        .args(["run", "native_probe_overflow.vl"])
        .output()
        .expect("run the overflow probe on the JS backend");
    assert!(
        javascript.status.success(),
        "the JS backend runs on past it"
    );
    assert_eq!(String::from_utf8_lossy(&javascript.stdout), "2147483648\n");
}

const OVERFLOW_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tlet a: i32 = 2147483647;\n",
    "\tprint(a + 1);\n",
    "}\n",
);

const BIGINT_LIMIT_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tprint(170141183460469231731687303715884105728n);\n",
    "}\n",
);

const BIGINT_TRAP_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tlet near = 170141183460469231731687303715884105727n;\n",
    "\tprint(near);\n",
    "\tprint(near + 1n);\n",
    "}\n",
);

/// **F18 slice 3's two seams**: node:crypto's SHA-1 behind `std::rpc::server`'s
/// `ws_accept_key`, and `std::time`'s host clock — the two host bindings, beside
/// F33's `Bytes`, that stood between `Server::builder()` and the native backend.
///
/// The accept key is RFC 6455 §1.3's own example (the client key
/// `dGhlIHNhbXBsZSBub25jZQ==` is answered `s3pPLMBiTxaQ9kYGzzhZRbK+xOo=`),
/// asserted verbatim as well as compared, so a native SHA-1 or base64 that
/// agreed with nothing would still red; the empty key is the second vector
/// because its digest is the one whose base64 ends in a single `=`. The clock
/// is compared only in what two processes a moment apart CAN agree on — it is
/// whole milliseconds since 1970 (the unit and the epoch, the two things a
/// wrong conversion gets wrong) and `now()` is not before it.
///
/// Red at the Order 40 seal (refused by name: `digest`, `now_millis`).
#[test]
fn the_websocket_accept_key_and_the_host_clock_agree_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_seams.vl"), SEAMS_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_seams.vl"),
        Verdict::Identical,
        "the accept key and the clock must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_seams.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\nKfh9QIsMVZcl6xEPYxPHzW8SZ8w=\ntrue true\ntrue\n",
        "RFC 6455's own accept key, and a clock in whole milliseconds since 1970"
    );
}

const SEAMS_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::rpc::server::ws_accept_key;\n",
    "import std::time::{ now, now_millis };\n",
    "\n",
    "fun main() {\n",
    "\tprint(ws_accept_key(\"dGhlIHNhbXBsZSBub25jZQ==\"));\n",
    "\tprint(ws_accept_key(\"\"));\n",
    "\tlet sampled = now_millis();\n",
    "\tprint(i\"{sampled > 1790000000000.0} {sampled == sampled.floor()}\");\n",
    "\tlet later = now();\n",
    "\tprint(i\"{later.millis >= sampled.as_i53()}\");\n",
    "}\n",
);

/// **F40 (RULED (a))**: `std::crypto`'s OS randomness, SHA-384/512, HMAC and
/// PBKDF2 natively, through the separate `vilan-rt-crypto` crate — and
/// node:crypto's `pbkdf2Sync` bound by the PROGRAM, with the `Buffer` it answers
/// declared as an `external struct` of the program's own naming and read back
/// through `toString(encoding)`, which is how kolt's `store.vl` hashes a
/// password.
///
/// Every deterministic line is compared byte for byte against node AND held
/// verbatim (each value is node's own answer), so a digest, an HMAC or a PBKDF2
/// that is wrong in any bit reds here; the random lines print only what two
/// processes can agree on — the lengths, that two draws differ, the UUID's
/// version nibble. The last line is `Shared::identity`'s stamp, which counts
/// from 1 in first-ask order on both backends (the native `i64` address it had
/// been did not even compile against std's `i32` declaration, which is the wall
/// kolt's server met past its host gaps).
///
/// And the reach is RECORDED: this program's manifest names `vilan-rt-crypto`,
/// and a program that reaches no crypto names neither optional crate.
///
/// Red before F40: refused by name (`random_bytes`, `sha384`, `sha512`,
/// `hmac_sha512`, `pbkdf2_sha512`, `pbkdf2_sync`, `to_string_encoded`).
#[test]
fn the_crypto_surface_answers_nodes_bytes_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_crypto.vl"), CRYPTO_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_crypto.vl"),
        Verdict::Identical,
        "the crypto surface must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_crypto.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        concat!(
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f\n",
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7\n",
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737\n",
            "e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53cf76cab2868a39b9f7840edce4fef5a82be67335c77a6068e04112754f27ccf4e\n",
            "9c549ce63c45f8df93229c0fac3d6457dc31b241409e21ef1b4e45c97c11001333ddb86821b04cb42fdfa9e3cb9996f4cee97ff6a7e62be799a5b23a83fc5a7f\n",
            "6mwBTcctb4zNHtkqzh1B8NjeiVc=\n",
            "rk0Mla9rRtMtCt_5KPBt0CowP47zwlHf1uLYWpVHTEM\n",
            "32 64 false\n",
            "36 4\n",
            "1 2 1\n",
        ),
        "node's own answers, and what two processes can agree on about randomness"
    );
    let manifest_of = |program: &str| {
        std::fs::read_to_string(
            staged
                .join("dist")
                .join("native")
                .join(program)
                .join("Cargo.toml"),
        )
        .expect("read the generated manifest")
    };
    let manifest = manifest_of("native_probe_crypto");
    assert!(
        manifest.contains("vilan-rt-crypto") && !manifest.contains("vilan-rt-sqlite"),
        "a program reaching `std::crypto`'s randomness names the crypto crate, and only it:\n\
         {manifest}"
    );
    let plain = vilan(&staged)
        .args(["build", "--backend", "rust", "bool.vl"])
        .output()
        .expect("build a program that reaches no optional crate");
    assert!(plain.status.success());
    let manifest = manifest_of("bool");
    assert!(
        !manifest.contains("vilan-rt-crypto")
            && !manifest.contains("vilan-rt-sqlite")
            && !manifest.contains("vilan-rt-image")
            && !manifest.contains("vilan-rt-poll"),
        "a program that reaches none names none (M185: the image crate included; F160: \
         the readiness wait too):\n{manifest}"
    );
}

const CRYPTO_PROBE: &str = concat!(
    "import std::bytes::encode_utf8;\n",
    "import std::crypto::{ hmac_sha512, pbkdf2_sha512, random_bytes, random_uuid, sha384, sha512 };\n",
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "\n",
    "external struct HashBuffer;\n",
    "\n",
    "impl HashBuffer {\n",
    "\t[extern(method, \"toString\")]\n",
    "\texternal fun to_string_encoded(self, encoding: str): str;\n",
    "}\n",
    "\n",
    "[extern(\"node:crypto\", \"pbkdf2Sync\")]\n",
    "external fun pbkdf2_sync(password: str, salt: str, iterations: i32, key_length: i32, digest: str): HashBuffer;\n",
    "\n",
    "async fun main() {\n",
    "\tprint(sha512(encode_utf8(\"abc\")).to_hex());\n",
    "\tprint(sha384(encode_utf8(\"abc\")).to_hex());\n",
    "\tprint(hmac_sha512(encode_utf8(\"Jefe\"), encode_utf8(\"what do ya want for nothing?\")).to_hex());\n",
    "\tprint(pbkdf2_sha512(encode_utf8(\"password\"), encode_utf8(\"salt\"), 2, 512).to_hex());\n",
    "\tlet derived = pbkdf2_sync(\"lovelace1\", \"0123456789abcdef\", 100000, 64, \"sha512\");\n",
    "\tprint(derived.to_string_encoded(\"hex\"));\n",
    "\tprint(pbkdf2_sync(\"password\", \"salt\", 2, 20, \"sha1\").to_string_encoded(\"base64\"));\n",
    "\tprint(pbkdf2_sync(\"password\", \"salt\", 2, 32, \"SHA256\").to_string_encoded(\"base64url\"));\n",
    "\tlet first = random_bytes(32);\n",
    "\tlet second = random_bytes(32);\n",
    "\tprint(i\"{first.len()} {first.to_hex().len()} {first.to_hex() == second.to_hex()}\");\n",
    "\tlet uuid = random_uuid();\n",
    "\tprint(i\"{uuid.len()} {uuid.substring(14, 15)}\");\n",
    "\tlet cell = Shared::new(1);\n",
    "\tlet other = Shared::new(2);\n",
    "\tlet same = cell;\n",
    "\tprint(i\"{cell.identity()} {other.identity()} {same.identity()}\");\n",
    "}\n",
);

/// **F35's find — a native MISCOMPILE**: an assignment evaluates its place's
/// SUBSCRIPTS before its value, in source order, as JavaScript does.
///
/// Rust evaluates an assignment's right-hand side BEFORE its place, so
/// `list[next()] = next() * 10` gave the first draw to the value and the second
/// to the index, and wrote `10` into slot 2 where node writes `20` into slot 1 —
/// no error anywhere, a different answer. `list-cell.vl`'s random walk met it
/// (`edited[next_random(size)] = next_random(100)` edited a different element,
/// and `map_each` then ran `g` 1,105 times against node's 1,081). One line per
/// place shape: a subscript, two nested subscripts, a subscript under a field
/// write, and the compound form (B105's hoist, unchanged, as the control).
#[test]
fn an_assignment_evaluates_its_subscripts_before_its_value_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_order.vl"), ORDER_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_order.vl"),
        Verdict::Identical,
        "an assignment's order of evaluation must be the same on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_order.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "0 20 0 0\n0 5 0 0 0\n7 0\n9 20\n",
        "node's answers: every subscript drawn before the value"
    );
}

const ORDER_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "\n",
    "let counter: Shared<i32> = Shared::new(0);\n",
    "\n",
    "fun next(): i32 {\n",
    "\tcounter.write() = counter.read() + 1;\n",
    "\tcounter.read()\n",
    "}\n",
    "\n",
    "struct Point {\n",
    "\tx: i32,\n",
    "\ty: i32,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut list = [0, 0, 0, 0];\n",
    "\tlist[next().as_usize()] = next() * 10;\n",
    "\tprint(i\"{list[0]} {list[1]} {list[2]} {list[3]}\");\n",
    "\tmut grid = [[0, 0, 0], [0, 0, 0], [0, 0, 0]];\n",
    "\tgrid[(next() - 3).as_usize()][(next() - 3).as_usize()] = next();\n",
    "\tprint(i\"{grid[0][0]} {grid[0][1]} {grid[1][0]} {grid[1][2]} {grid[2][1]}\");\n",
    "\tmut points = [Point { x = 0, y = 0 }, Point { x = 0, y = 0 }];\n",
    "\tpoints[(next() - 6).as_usize()].x = next();\n",
    "\tprint(i\"{points[0].x} {points[1].x}\");\n",
    "\tlist[(next() - 8).as_usize()] += next();\n",
    "\tprint(i\"{list[0]} {list[1]}\");\n",
    "}\n",
);

/// **F35**: the three lowering classes `ListCell` and `map_each` met past the
/// `any` wall the item was filed on (which an earlier order had already
/// lifted — the premise, re-measured, had moved):
///
/// 1. a NAMED FUNCTION in a value position (`apply(values, twice)`, `let named =
///    twice`) — the emitted instance behind the same counted handle a closure
///    literal is;
/// 2. a `&mut self` method whose later argument READS the receiver
///    (`self.place(self.size(), value)`, a trait default's `push` over
///    `splice`) — the value is evaluated ahead of the `&mut` borrow, since
///    Rust's two-phase borrow covers only an autoref method receiver (E0502);
/// 3. a `&mut` the source WROTE over a binding that is already a `&mut` loan
///    (`fill(&mut target)` with `target: &mut Stack`) — a reborrow, not a
///    `&mut &mut` (E0596).
///
/// Each line is node's answer; each class was a refusal or a rustc error
/// before F35.
#[test]
fn a_named_function_value_and_a_forwarded_loan_build_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_loans.vl"), LOANS_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_loans.vl"),
        Verdict::Identical,
        "the three classes must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_loans.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "1 102 203 304\n2 4 6 42\n"
    );
}

const LOANS_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Stack {\n",
    "\titems: List<i32>,\n",
    "}\n",
    "\n",
    "impl Stack {\n",
    "\tfun size(self): i32 {\n",
    "\t\tself.items.len().as_i32()\n",
    "\t}\n",
    "\n",
    "\tfun place(&mut self, at: i32, value: i32) {\n",
    "\t\tself.items.push(at * 100 + value);\n",
    "\t}\n",
    "\n",
    "\tfun push(&mut self, value: i32) {\n",
    "\t\tself.place(self.size(), value);\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun fill(target: &mut Stack) {\n",
    "\ttarget.push(1);\n",
    "\ttarget.push(2);\n",
    "}\n",
    "\n",
    "fun refill(target: &mut Stack) {\n",
    "\tfill(&mut target);\n",
    "\ttarget.push(3);\n",
    "}\n",
    "\n",
    "fun twice(value: i32): i32 {\n",
    "\tvalue * 2\n",
    "}\n",
    "\n",
    "fun apply(values: List<i32>, f: |i32| i32): List<i32> {\n",
    "\tvalues.map(f)\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut stack = Stack { items = [] };\n",
    "\trefill(&mut stack);\n",
    "\tstack.push(4);\n",
    "\tprint(i\"{stack.items[0]} {stack.items[1]} {stack.items[2]} {stack.items[3]}\");\n",
    "\tlet doubled = apply([1, 2, 3], twice);\n",
    "\tlet named = twice;\n",
    "\tprint(i\"{doubled[0]} {doubled[1]} {doubled[2]} {named(21)}\");\n",
    "}\n",
);

/// **F36 (a)**: interpolating a GENERIC call's result. The call's recorded type
/// is the callee's own parameter (`Source<T>::get`'s `T`), which is neither a
/// scalar nor a `str` until the call's substitution binds it — so every
/// `i"{source.get()}"` was refused as "a value with its own `render`". The
/// operand is now judged at the type THIS call binds (`i32`, `str`, `bool`),
/// through the substitution the call itself is emitted under.
///
/// Written over `Source` BOUNDS, not `SignalCell` return types, so reactive-42's
/// combinator flip (`map` answering a node) keeps it green: `show` and `shout`
/// take any `S: Source<..>`, and the derived value is only ever handed to one.
#[test]
fn a_generic_calls_result_interpolates_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_interpolate.vl"),
        INTERPOLATE_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_interpolate.vl"),
        Verdict::Identical,
        "an interpolated generic call must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_interpolate.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "count 1\ndoubled 10\nname ada <ada> true 6\n"
    );
}

const INTERPOLATE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ SignalCell, Source };\n",
    "\n",
    "fun show<S: Source<i32>>(label: str, source: S) {\n",
    "\tprint(i\"{label} {source.get()}\");\n",
    "}\n",
    "\n",
    "fun shout<S: Source<str>>(source: S): str {\n",
    "\ti\"<{source.get()}>\"\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet count = SignalCell::new(1);\n",
    "\tshow(\"count\", count);\n",
    "\tlet doubled = count.derive(|n| n * 2).memo();\n",
    "\tcount.set(5);\n",
    "\tshow(\"doubled\", doubled);\n",
    "\tlet name = SignalCell::new(\"ada\");\n",
    "\tlet flag = SignalCell::new(true);\n",
    "\tprint(i\"name {name.get()} {shout(name)} {flag.get()} {count.get() + 1}\");\n",
    "}\n",
);

/// **F36 (b), premise CORRECTED**: `encode_json` over a `List<i32>` — the item
/// recorded rustc's E0596 (a `&mut` through an immutable binding), and on this
/// base every shape re-measured builds and prints node's bytes: a local, a
/// `mut` local, a parameter, a field through `self`, a call's result, a
/// closure's parameter, a literal, a `List<usize>`, a cell's value, a nested
/// list, and a `[derive(Wire)]` struct holding one. The lowering that closed it
/// is the loan REBORROW native-41 landed for `[derive(Wire)]`'s `describe`
/// handing its serializer on; this is its regression pin, green from the
/// first run — there was nothing left to turn red.
#[test]
fn encode_json_over_a_list_prints_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_encode.vl"), ENCODE_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_encode.vl"),
        Verdict::Identical,
        "`encode_json` over a list must print the same bytes on both backends"
    );
}

const ENCODE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::json::encode_json;\n",
    "import std::reactive::{ SignalCell, Source };\n",
    "import std::wire::Wire;\n",
    "\n",
    "[derive(Wire)]\n",
    "struct Bag {\n",
    "\tvalues: List<i32>,\n",
    "\tname: str,\n",
    "}\n",
    "\n",
    "impl Bag {\n",
    "\tfun text(self): str {\n",
    "\t\tencode_json(self.values)\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun make(): List<i32> {\n",
    "\t[4, 5]\n",
    "}\n",
    "\n",
    "fun show(values: List<i32>): str {\n",
    "\tencode_json(values)\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet values: List<i32> = [1, 2, 3];\n",
    "\tprint(encode_json(values));\n",
    "\tmut grown: List<i32> = [1];\n",
    "\tgrown.push(2);\n",
    "\tprint(encode_json(grown));\n",
    "\tprint(show(values));\n",
    "\tlet bag = Bag { values, name = \"h\" };\n",
    "\tprint(bag.text());\n",
    "\tprint(encode_json(bag));\n",
    "\tprint(encode_json(make()));\n",
    "\tlet render = |list: List<i32>| encode_json(list);\n",
    "\tprint(render([9]));\n",
    "\tprint(encode_json([1, 2, 3]));\n",
    "\tlet sizes: List<usize> = [1, 2];\n",
    "\tprint(encode_json(sizes));\n",
    "\tlet cell = SignalCell::new([6, 7]);\n",
    "\tprint(encode_json(cell.get()));\n",
    "\tlet nested: List<List<i32>> = [[1], [2, 3]];\n",
    "\tprint(encode_json(nested));\n",
    "}\n",
);

/// F36's boundary, CLOSED by B425: `blanket-impl.vl` met a call that threaded
/// FEWER context arguments than its callee's instance declared
/// (`badge("static")` from `main`). The instance declared the ambient `Owner`
/// because the context pass read `label.bind(..)` — a dispatch through `V:
/// MaybeSignal<str>`, the program's OWN trait — as reaching every member
/// NAMED `bind`, std's `MaybeSignal::bind` (whose reactive impl registers an
/// effect) among them, while coverage, which narrows, found no need. A
/// generic-member site's candidates are now the bound's traits' members only,
/// so nothing is declared that no caller supplies: the program is identical
/// on both backends (it was refused by name here, and before that rustc's
/// E0061).
#[test]
fn a_call_missing_a_context_argument_is_refused_by_name() {
    let staged = stage();
    assert_eq!(
        compare(&staged, "blanket-impl.vl"),
        Verdict::Identical,
        "`blanket-impl.vl` must mean the same thing on both backends"
    );
}

/// **F38**: `and_then<U>`'s `U` — a callee's OWN generic parameter that no
/// written argument names and the analyzer records nothing for — is closed
/// from the closure the call is handed: the declared `|T| Result<U, E>`
/// against the literal's parameters and its body's tail. A tail the analyzer
/// typed nowhere (`Ok(n * 2)`) is read through the constructor's arguments,
/// an arithmetic operand through its left side, a concatenation as `str`.
/// `Result` and `Option` both, chained, on the `Err` path, and at a `U` that is
/// not the receiver's `T` (`str`, `bool`).
///
/// Red before F38: refused by name, "a value of an unbound generic type
/// parameter (parameter 1 of `and_then`)".
#[test]
fn and_thens_own_parameter_is_closed_from_its_closure_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_and_then.vl"), AND_THEN_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_and_then.vl"),
        Verdict::Identical,
        "`and_then` must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_and_then.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "20\n-1\n-2\ntext 10\n4\ntrue\n"
    );
}

const AND_THEN_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun half(n: i32): Result<i32, str> {\n",
    "\tif n % 2 == 0 {\n",
    "\t\tOk(n / 2)\n",
    "\t} else {\n",
    "\t\tErr(i\"odd {n}\")\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet ok: Result<i32, str> = Ok(10);\n",
    "\tlet err: Result<i32, str> = Err(\"boom\");\n",
    "\tprint(ok.and_then(|n| Ok(n * 2)).unwrap_or(0));\n",
    "\tprint(err.and_then(|n| Ok(n * 2)).unwrap_or(-1));\n",
    "\tprint(ok.and_then(|n| half(n)).and_then(|n| half(n)).unwrap_or(-2));\n",
    "\tprint(ok.and_then(|n| Ok(i\"text {n}\")).unwrap_or(\"none\"));\n",
    "\tlet some: Option<i32> = Some(3);\n",
    "\tprint(some.and_then(|n| Some(n + 1)).unwrap_or(0));\n",
    "\tprint(some.and_then(|n| Some(n > 2)).unwrap_or(false));\n",
    "}\n",
);

/// F38's boundary, moved by B424 and closed by B454: `result-combinators.vl`
/// stopped at `or_else<F>` over an `Ok`-only closure (`err.or_else(|e|
/// Ok(7))`), whose `F` nothing in the program constrained — the ruling (R-h,
/// door (b)) gives that `F` the input's error type, and `err.or(Ok(3))`'s
/// likewise — and then at `ok.and(Ok(5))`, whose result lost the receiver's
/// `E`: the argument, typed in `Result`'s own terms, reconciled `E` back to
/// itself over the receiver's `str` (a self-binding is no evidence now). The
/// whole program builds natively and prints node's bytes.
#[test]
fn result_combinators_is_identical_on_both_backends() {
    let staged = stage();
    assert_eq!(
        compare(&staged, "result-combinators.vl"),
        Verdict::Identical,
        "every combinator of `result-combinators.vl` must build natively and agree"
    );
}

/// **F37**: a PARTIAL move where the source's order asks for one, and the
/// conservative copies the last-use rule used to take at a field or on an
/// exclusive branch.
///
/// The item's own repro (`let h = r.live; push(copy_of(r))`) already built on
/// this base — native-41's consumed-FIELD copy covered it, conservatively.
/// What F37 builds is the PRECISION: the liveness pass reads a field by its
/// PATH (a field read is its field's last use when every later read of the
/// binding touches a disjoint field, so `Rec { live = r.live, name = r.name,
/// n = r.n }` moves all three), and it forks at an `if`/`else` chain and an
/// unguarded `match` (a read that is last on its own exclusive path moves).
/// `keep` is the attach order reactive-41 had to write around — the handle
/// built first from two fields, the record handed on whole as its last use —
/// and it builds and answers node's bytes. The overlap cases keep their copies:
/// a field read twice, and a nested path followed by its parent.
///
/// The copy count is held too: 5 copied / 5 moved. With the path and the
/// branch halves planted out ("a field never moves, and branches are walked
/// in sequence") the same program takes 7 copies and moves 1. (It read 5 / 3
/// until native-45 made a `match` leg's body and a closure's body consuming
/// positions (F63, F64): two reads that were already moves — a leg handing
/// back a binding at its last use — are counted as elided copies now. No copy
/// was added.)
#[test]
fn a_field_and_a_branch_read_move_at_their_own_last_use_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_moves.vl"), MOVES_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_moves.vl"),
        Verdict::Identical,
        "partial moves must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_moves.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        "a 1 false\nb 2\ncc\nxxy\nd!\ne\nf\n"
    );
    assert_eq!(
        copy_census_of(&staged, "native_probe_moves.vl"),
        (5, 5),
        "the copies the path- and branch-aware last use leaves"
    );
}

/// **M199**: a pattern over a `Shared` read that only VIEWS what it binds
/// reads the cell in place natively — the scrutinee is the cell's shared
/// borrow (`&(*(cell).borrow()).value`) and every capture a reference into it
/// — where it had copied the payload out whole to look at it (kolt's
/// dictionary deep-copied a 123,702-entry map per word checked). The analyzer
/// admits a construct only when no write of the cell, rebind included, can
/// run while it does (B457's write summaries), nothing in it suspends, and
/// every capture is immutable, at no value seam and read by no closure.
///
/// Seven forms borrow: a `match` over a field spine (lending `&task`), an
/// `if .. is` over the bare read, a nested tuple pattern under a let-chain,
/// a comparison, a nested variant payload, an `is` with a `let _` binder,
/// and a capture STORED into a constructor (the copy moves to the store,
/// `Some((xs).clone())`, where rule 1 owes it). Seven keep the copy, and
/// each prints the value the match found: a write in the arm, a write
/// through a call, a REBIND in the arm (which a live borrow would meet as a
/// reentrant write), a capture an escaping closure reads, a `mut` capture,
/// a guard clause (its capture outlives any construct), and an arm that
/// awaits while another task rebinds the cell.
#[test]
fn m199_a_viewed_only_pattern_over_a_shared_read_borrows_the_cell_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_cell_borrows.vl"),
        CELL_BORROWS_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_cell_borrows.vl"),
        Verdict::Identical,
        "the borrowed and the copied forms must print the same bytes on both backends"
    );
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_cell_borrows.vl"])
        .output()
        .expect("run the native backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        concat!(
            "7\n3\n6\ntrue\n3\ntrue\n",
            "writes_in_arm 2 3\nwrites_through_a_call 2\n3\nrebinds_in_arm 2\n",
            "stores Some([1, 2, 3]) Some([1, 2])\nescapes 2\n",
            "mutable_capture 3 Some([1, 2])\nguarded 2\nawaits 2\n",
        )
    );
    let output = vilan(&staged)
        .env("VILAN_NATIVE_REPORT_COPIES", "1")
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_cell_borrows.vl",
        ])
        .output()
        .expect("emit the program");
    assert!(output.status.success(), "the probe must emit");
    let source = String::from_utf8_lossy(&output.stdout);
    let census = source
        .lines()
        .find(|line| line.starts_with("vilan-native: consumed-copies="))
        .expect("a copy census");
    assert!(
        census.ends_with("cell-read-copies=7 cell-read-borrows=7"),
        "seven forms borrow and seven copy: {census}"
    );
    let body = |name: &str| -> String {
        let start = source
            .find(&format!("fn {name}_"))
            .unwrap_or_else(|| panic!("no `{name}` in:\n{source}"));
        let end = source[start..]
            .find("\n}\n")
            .map_or(source.len(), |offset| start + offset);
        source[start..end].to_string()
    };
    for name in [
        "viewed_match",
        "viewed_is",
        "viewed_nested",
        "viewed_compare",
        "viewed_variant_payload",
        "has",
        "stores",
    ] {
        let text = body(name);
        assert!(
            text.contains(").borrow())") && !text.contains(").get()"),
            "`{name}` must read the cell in place:\n{text}"
        );
    }
    for name in [
        "writes_in_arm",
        "writes_through_a_call",
        "rebinds_in_arm",
        "escapes",
        "mutable_capture",
        "guarded",
        "awaits",
    ] {
        let text = body(name);
        assert!(
            !text.contains(").borrow())"),
            "`{name}` must keep its copy:\n{text}"
        );
    }
}

const CELL_BORROWS_PROBE: &str = r#"import std::io::print;
import std::shared::Shared;
import std::time::sleep;

[derive(PartialEq)]
struct Task {
	title: str,
	tags: List<str>,
}

struct Holder {
	value: Option<Task>,
	pair: (List<i32>, i32),
}

fun tag_count(task: &Task): usize {
	task.tags.len()
}

// Viewed only: each binds by reference natively and shares on JS.
fun viewed_match(cell: Shared<Holder>): usize {
	match cell.read().value {
		Some(let task) => task.tags.len() + task.title.len() + tag_count(&task),
		None => 0,
	}
}

fun viewed_is(cell: Shared<Option<List<i32>>>): usize {
	if cell.read() is Some(let items) {
		ret items.len();
	}
	0
}

fun viewed_nested(cell: Shared<Holder>): i32 {
	if cell.read().pair is (let xs, let n) && n > 0 {
		ret xs[0] + n;
	}
	-1
}

fun viewed_compare(cell: Shared<Holder>, other: Task): bool {
	match cell.read().value {
		Some(let task) => task == other && other == task,
		None => false,
	}
}

fun viewed_variant_payload(cell: Shared<Option<Option<Task>>>): usize {
	match cell.read() {
		Some(Some(let task)) => task.title.len(),
		Some(None) => 100,
		None => 200,
	}
}

fun has(cell: Shared<Holder>): bool {
	cell.read().value is Some(let _)
}

// Must still copy: the old value is what each prints.
fun writes_in_arm(cell: Shared<(List<i32>, i32)>) {
	if cell.read() is (let xs, let n) {
		cell.write().0.push(9);
		cell.write().1 = 99;
		print(i"writes_in_arm {xs.len()} {n}");
	}
}

fun poke(cell: Shared<(List<i32>, i32)>) {
	cell.write().0.push(9);
}

fun writes_through_a_call(cell: Shared<(List<i32>, i32)>) {
	match cell.read() {
		(let xs, _) => {
			poke(cell);
			print(i"writes_through_a_call {xs.len()}");
		}
	}
}

fun rebinds_in_arm(cell: Shared<Option<List<i32>>>) {
	if cell.read() is Some(let xs) {
		cell.write() = Some([]);
		print(i"rebinds_in_arm {xs.len()}");
	}
}

fun stores(cell: Shared<Option<List<i32>>>): Option<List<i32>> {
	if cell.read() is Some(let xs) {
		ret Some(xs);
	}
	None
}

fun escapes(cell: Shared<Option<List<i32>>>): || usize {
	if cell.read() is Some(let xs) {
		ret || xs.len();
	}
	ret || 0;
}

fun mutable_capture(cell: Shared<Option<List<i32>>>): usize {
	match cell.read() {
		Some(mut xs) => {
			xs.push(1);
			xs.len()
		}
		None => 0,
	}
}

fun guarded(cell: Shared<Option<List<i32>>>): usize {
	cell.read() is Some(let xs) else ret 0;
	xs.len()
}

fun awaits(cell: Shared<Option<List<i32>>>) {
	let _writer = async {
		sleep(10);
		cell.write() = Some([]);
	};
	if cell.read() is Some(let xs) {
		sleep(300);
		print(i"awaits {xs.len()}");
	}
}

fun main() {
	let task = Task { title = "abc", tags = ["x", "y"] };
	let holder = Shared::new(Holder { value = Some(task), pair = ([4, 5], 2) });
	print(viewed_match(holder));
	print(viewed_is(Shared::new(Some([1, 2, 3]))));
	print(viewed_nested(holder));
	print(viewed_compare(holder, task));
	print(viewed_variant_payload(Shared::new(Some(Some(task)))));
	print(has(holder));
	writes_in_arm(Shared::new(([1, 2], 3)));
	let pair = Shared::new(([1, 2], 3));
	writes_through_a_call(pair);
	print(pair.read().0.len());
	rebinds_in_arm(Shared::new(Some([1, 2])));
	let kept = Shared::new(Some([1, 2]));
	mut taken = stores(kept);
	if &mut taken is Some(let xs) {
		xs.push(3);
	}
	print(i"stores {taken.debug()} {kept.read().debug()}");
	let closed = Shared::new(Some([1, 2]));
	let count = escapes(closed);
	closed.write() = Some([]);
	print(i"escapes {count()}");
	let counted = Shared::new(Some([1, 2]));
	print(i"mutable_capture {mutable_capture(counted)} {counted.read().debug()}");
	print(i"guarded {guarded(counted)}");
	awaits(Shared::new(Some([1, 2])));
}
"#;

const MOVES_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::shared::Shared;\n",
    "\n",
    "struct Rec {\n",
    "\tlive: Shared<bool>,\n",
    "\tname: str,\n",
    "\tn: i32,\n",
    "}\n",
    "\n",
    "struct Handle {\n",
    "\tlive: Shared<bool>,\n",
    "\tname: str,\n",
    "}\n",
    "\n",
    "struct Inner {\n",
    "\tlabel: str,\n",
    "}\n",
    "\n",
    "struct Outer {\n",
    "\tinner: Inner,\n",
    "\ttag: str,\n",
    "}\n",
    "\n",
    "// The attach order reactive-41 had to avoid: the handle built FIRST from two\n",
    "// fields, then the record handed on whole as its last use.\n",
    "fun keep(record: Rec, into: Shared<List<Rec>>): Handle {\n",
    "\tlet made = Handle { live = record.live, name = record.name };\n",
    "\tinto.write().push(record);\n",
    "\tmade\n",
    "}\n",
    "\n",
    "// Four disjoint fields, each its own last use.\n",
    "fun rebuild(record: Rec): Rec {\n",
    "\tRec { live = record.live, name = record.name, n = record.n }\n",
    "}\n",
    "\n",
    "// An overlapping later read keeps the earlier copy: the name is read twice.\n",
    "fun twice(record: Rec): str {\n",
    "\tlet first = record.name;\n",
    "\tfirst + record.name\n",
    "}\n",
    "\n",
    "// A nested path, then its parent — the parent read overlaps.\n",
    "fun nested(outer: Outer): str {\n",
    "\tlet label = outer.inner.label;\n",
    "\tlet inner = outer.inner;\n",
    "\tlabel + inner.label + outer.tag\n",
    "}\n",
    "\n",
    "// Exclusive arms: each arm's read is its path's last.\n",
    "fun choose(record: Rec, flag: bool): str {\n",
    "\tif flag {\n",
    "\t\trecord.name\n",
    "\t} else if record.n > 1 {\n",
    "\t\trecord.name + \"!\"\n",
    "\t} else {\n",
    "\t\t\"none\"\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun pick(value: Option<Rec>, fallback: Rec): Rec {\n",
    "\tmatch value {\n",
    "\t\tSome(let found) => found,\n",
    "\t\tNone => fallback,\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet into: Shared<List<Rec>> = Shared::new([]);\n",
    "\tlet handle = keep(Rec { live = Shared::new(true), name = \"a\", n = 1 }, into);\n",
    "\thandle.live.write() = false;\n",
    "\tprint(i\"{handle.name} {into.read().len()} {into.read()[0].live.read()}\");\n",
    "\tlet again = rebuild(Rec { live = Shared::new(true), name = \"b\", n = 2 });\n",
    "\tprint(i\"{again.name} {again.n}\");\n",
    "\tprint(twice(Rec { live = Shared::new(true), name = \"c\", n = 3 }));\n",
    "\tprint(nested(Outer { inner = Inner { label = \"x\" }, tag = \"y\" }));\n",
    "\tprint(choose(Rec { live = Shared::new(true), name = \"d\", n = 2 }, false));\n",
    "\tprint(choose(Rec { live = Shared::new(true), name = \"e\", n = 2 }, true));\n",
    "\tprint(pick(None, Rec { live = Shared::new(true), name = \"f\", n = 0 }).name);\n",
    "}\n",
);

/// **F39 (decided: the compile-time check follows aliases)**: a reentrant read
/// through an ALIAS of the cell being `update`d is refused by name, as the
/// same-place read already was — `let t2 = todos;` copies the cell's HANDLES,
/// so `t2.get()` inside `todos.update(..)` is the same cell, and so is the
/// reverse. The control stays identical: a VALUE read out of the cell before
/// the update (`let before = todos.get();`) is a copy of the list, not an
/// alias of the cell, and a field alias of a DIFFERENT cell is not the cell.
#[test]
fn a_reentrant_read_through_an_alias_is_refused_by_name() {
    let staged = stage();
    for (name, body) in [
        (
            "native_probe_alias_forward.vl",
            "\tlet t2 = todos;\n\ttodos.update(|&mut list| {\n\t\tlist.push(2);\n\t\tprint(t2.get().len());\n\t});\n",
        ),
        (
            "native_probe_alias_reverse.vl",
            "\tlet t2 = todos;\n\tt2.update(|&mut list| {\n\t\tlist.push(2);\n\t\tprint(todos.get().len());\n\t});\n",
        ),
        (
            "native_probe_alias_chain.vl",
            "\tlet t2 = todos;\n\tlet t3 = t2;\n\tt3.update(|&mut list| {\n\t\tlist.push(2);\n\t\tprint(todos.get().len());\n\t});\n",
        ),
    ] {
        std::fs::write(
            staged.join(name),
            format!(
                "import std::io::print;\nimport std::reactive::{{ Signal, SignalCell }};\n\nfun main() {{\n\tlet todos: SignalCell<List<i32>> = Signal::new([1]);\n{body}}}\n"
            ),
        )
        .expect("write the probe");
        match compare(&staged, name) {
            Verdict::Refused(reason) => assert!(
                reason.contains("reads the same place again"),
                "{name}: refused, and for this reason: {reason}"
            ),
            other => panic!("{name}: a reentrant read through an alias must be refused: {other:?}"),
        }
    }
    std::fs::write(
        staged.join("native_probe_alias_value.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::reactive::{ Signal, SignalCell };\n",
            "\n",
            "fun main() {\n",
            "\tlet todos: SignalCell<List<i32>> = Signal::new([1]);\n",
            "\tlet before = todos.get();\n",
            "\ttodos.update(|&mut list| {\n",
            "\t\tlist.push(before.len().as_i32() + 1);\n",
            "\t});\n",
            "\tprint(todos.get());\n",
            "}\n",
        ),
    )
    .expect("write the control");
    assert_eq!(
        compare(&staged, "native_probe_alias_value.vl"),
        Verdict::Identical,
        "a value read before the update is not an alias of the cell"
    );
}

/// **F39's runtime half**: an alias no static walk can see — the SAME cell
/// handed to two parameters — still stops natively (the JS backend answers
/// the in-progress value, which safe Rust has no second view of storage to
/// read), but with the runtime's own sentence and node's exit code, not
/// Rust's `already mutably borrowed`. Outside the differential by
/// construction: the two backends answer differently, and that is the claim.
#[test]
fn a_reentrant_read_the_compiler_cannot_see_stops_with_the_runtimes_sentence() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_alias_parameter.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::reactive::{ Signal, SignalCell };\n",
            "\n",
            "fun touch(a: SignalCell<List<i32>>, b: SignalCell<List<i32>>) {\n",
            "\ta.update(|&mut list| {\n",
            "\t\tlist.push(2);\n",
            "\t\tprint(b.get().len());\n",
            "\t});\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet todos: SignalCell<List<i32>> = Signal::new([1]);\n",
            "\ttouch(todos, todos);\n",
            "}\n",
        ),
    )
    .expect("write the probe");
    let native = vilan(&staged)
        .args([
            "run",
            "--backend",
            "rust",
            "native_probe_alias_parameter.vl",
        ])
        .output()
        .expect("run the native backend");
    assert_eq!(
        native.status.code(),
        Some(1),
        "node's exit code for a throw"
    );
    let stderr = String::from_utf8_lossy(&native.stderr);
    assert!(
        stderr.contains("a cell was read while it is being updated"),
        "the runtime names the shape:\n{stderr}"
    );
    assert!(
        !stderr.contains("already mutably borrowed"),
        "not Rust's own sentence:\n{stderr}"
    );
    let javascript = vilan(&staged)
        .args(["run", "native_probe_alias_parameter.vl"])
        .output()
        .expect("run the JS backend");
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        "2\n",
        "the JS backend answers the in-progress value"
    );
}

/// **C14, re-scoped: the NATIVE LEAK GATE** — the counted-`Shared` census S4's
/// exit test became once F1 S1a made `Shared`/`Weak` a real `Rc`/`Weak`
/// natively (retain on clone, release on drop, by construction).
///
/// `VILAN_NATIVE_LEAK_CENSUS=1` runs the program on a thread of its own and,
/// after that thread has exited — `main`'s frame gone, the event loop drained,
/// every thread-local (the module-level bindings, the executor's queues)
/// destroyed — prints how many cells it minted and how many are still live.
/// What is live then is what NOTHING can release: a cycle of counted cells.
///
/// The table is [`DEFAULT_SUITE`] plus the board probe, as the copy census is.
/// Its claim is `live = 0` wherever the program's cells form no cycle; a
/// non-zero row is a leak, found, and named in the report that moved it —
/// not a number to regenerate past. Regenerate with
/// `VILAN_REGENERATE_NATIVE_LEAK_CENSUS=1` only after reading the difference.
///
/// The F18/F40 exit — kolt's server and its shape — is not a row of THIS
/// table, whose rows run to their own end: a server runs until it is told to
/// stop. Since F45 it can be told — SIGTERM stops it gracefully and the
/// census reads it at process end — and the kolt shape's exit line is held by
/// [`a_native_server_stops_on_sigterm_and_reaches_its_process_end`].
///
/// **One row is live by design** (F50): [`CAPTURED_CYCLE_PROBE`], a binding
/// captured by a closure stored in the binding's own value. Natively the
/// boxed binding's cell holds the closure that holds the cell — an `Rc` cycle
/// JS's collector reclaims and a counted cell cannot (spec §6.9's native
/// limit). The row pins the limit, `live = 1`, so it is a measured boundary
/// rather than a hidden failure.
#[test]
fn the_native_leak_census_matches_its_table() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_board.vl"), BOARD_PROBE)
        .expect("write the board probe");
    std::fs::write(
        staged.join("native_probe_captured_cycle.vl"),
        CAPTURED_CYCLE_PROBE,
    )
    .expect("write the captured-cycle probe");
    let programs: Vec<&str> = DEFAULT_SUITE
        .iter()
        .copied()
        .chain(["native_probe_board.vl", "native_probe_captured_cycle.vl"])
        .collect();
    let rows = legs_in_parallel("leaks", programs, |program, target| {
        let (minted, live) = leak_census_of_in(&staged, program, target);
        format!("{}\t{minted}\t{live}", program.trim_end_matches(".vl"))
    });
    let measured = format!(
        "{}{}\n",
        concat!(
            "# Counted cells each program MINTED, and the ones still LIVE after its\n",
            "# thread (and every thread-local) is gone: a live cell is a cycle (C14's\n",
            "# native leak gate). Regenerate with\n",
            "# VILAN_REGENERATE_NATIVE_LEAK_CENSUS=1 cargo test -p vilan-cli \
             --test native_differential\n",
        ),
        rows.join("\n")
    );
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(NATIVE_LEAK_CENSUS);
    if std::env::var_os("VILAN_REGENERATE_NATIVE_LEAK_CENSUS").is_some() {
        std::fs::write(&path, &measured).expect("write the census");
        return;
    }
    let committed = std::fs::read_to_string(&path).expect("read the committed census");
    assert_eq!(
        committed, measured,
        "the native leak census moved; read the difference, then regenerate with \
         VILAN_REGENERATE_NATIVE_LEAK_CENSUS=1"
    );
}

const NATIVE_LEAK_CENSUS: &str = "crates/vilan-cli/tests/native-leak-census.tsv";

/// closure-captures-on-native.md's p10 (F50): `holder`'s second value holds a
/// closure that captures `holder`, so natively the boxed binding's cell and
/// the closure keep each other alive past the program's end.
const CAPTURED_CYCLE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "struct Holder {\n",
    "\tn: i32,\n",
    "\trun: || i32,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut holder = Holder { n = 1, run = || 0 };\n",
    "\tholder = Holder { n = 2, run = || holder.n };\n",
    "\tprint((holder.run)());\n",
    "}\n",
    "\n",
    "main();\n",
);

/// Runs `program` natively under `VILAN_NATIVE_LEAK_CENSUS=1` and answers
/// `(minted, live)` from the line the runtime prints on stderr.
fn leak_census_of(staged: &Path, program: &str) -> (u64, u64) {
    leak_census_of_in(staged, program, &shared_target())
}

/// [`leak_census_of`] building into `target` ([`legs_in_parallel`]).
fn leak_census_of_in(staged: &Path, program: &str, target: &Path) -> (u64, u64) {
    let output = vilan_in(staged, target)
        .env("VILAN_NATIVE_LEAK_CENSUS", "1")
        .args(["run", "--backend", "rust", program])
        .output()
        .expect("run the program natively");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find(|line| line.starts_with("vilan-native: cells minted="))
        .unwrap_or_else(|| panic!("{program} reported no leak census:\n{stderr}"));
    let mut numbers = line
        .split(|character: char| !character.is_ascii_digit())
        .filter(|piece| !piece.is_empty())
        .map(|piece| piece.parse::<u64>().expect("a count"));
    let minted = numbers.next().expect("the minted count");
    let live = numbers.next().expect("the live count");
    (minted, live)
}

/// The leak gate's instrument, held both ways: a program whose cells form no
/// cycle — module-level cells included, which are released with their
/// thread-locals — ends with none live, and a program that closes ONE cycle (a
/// `Link` whose `next` cell is written to hold the link itself) ends with
/// exactly that cell live. A census that could not see a cycle would pass the first and
/// fail the second.
#[test]
fn the_leak_census_sees_a_cycle_and_nothing_else() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_no_cycle.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::shared::Shared;\n",
            "\n",
            "let counter: Shared<i32> = Shared::new(0);\n",
            "\n",
            "fun main() {\n",
            "\tlet cell: Shared<List<|| i32>> = Shared::new([]);\n",
            "\tlet other: Shared<i32> = Shared::new(3);\n",
            "\tcell.write().push(|| other.read());\n",
            "\tcounter.write() = counter.read() + 1;\n",
            "\tprint(cell.read().len());\n",
            "}\n",
        ),
    )
    .expect("write the acyclic probe");
    std::fs::write(
        staged.join("native_probe_cycle.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::option::Option::{ self, None, Some };\n",
            "import std::shared::Shared;\n",
            "\n",
            "struct Link {\n",
            "\tname: str,\n",
            "\tnext: Shared<Option<Link>>,\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet link = Link { name = \"loop\", next = Shared::new(None) };\n",
            "\tlink.next.write() = Some(link);\n",
            "\tprint(link.name);\n",
            "}\n",
        ),
    )
    .expect("write the cyclic probe");
    let (minted, live) = leak_census_of(&staged, "native_probe_no_cycle.vl");
    assert_eq!(live, 0, "no cycle, nothing live ({minted} minted)");
    let (_, live) = leak_census_of(&staged, "native_probe_cycle.vl");
    assert_eq!(live, 1, "the one cell the closure closes a cycle through");
}

/// **F18 slice 2**: a closure declared SYNCHRONOUS, answering nothing, whose
/// body awaits.
///
/// node drops the promise such a callback returns — the call site does not
/// wait, and the body finishes later — so the native backend SPAWNS the body
/// and the closure answers `()`. `std::http`'s `upgrade_handler` is the shape
/// this was built for (`|NodeRequest, NodeSocket, Bytes| void`, with A40's
/// `authorize` hook awaiting inside it).
///
/// The pin is the ORDER, which is the whole claim: `before`, `after`, then the
/// handler's line, because the call returns before the awaited body resumes.
/// A backend that simply ran the body to completion at the call would print
/// them in a different order and still "work".
///
/// Non-vacuous by its neighbour: `adapt.vl`, whose closures answer a VALUE,
/// stays refused by name in [`every_async_corpus_program_is_identical_or_named`]
/// — and the first spelling of the void test floated those three too and was
/// caught there by `expected i32, found ()`.
#[test]
fn a_void_closure_whose_body_awaits_floats_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_float.vl"), FLOAT_PROBE).expect("write the probe");
    assert_eq!(
        compare(&staged, "native_probe_float.vl"),
        Verdict::Identical
    );
    let javascript = vilan(&staged)
        .args(["run", "native_probe_float.vl"])
        .output()
        .expect("run the JS backend");
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        "before\nafter\nhandled 7\n",
        "the call returns BEFORE the awaited body resumes"
    );
}

const FLOAT_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::time::sleep;\n",
    "\n",
    "struct Sink {\n",
    "\ton_event: |i32| void,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet sink = Sink {\n",
    "\t\ton_event = |value| {\n",
    "\t\t\tsleep(1);\n",
    "\t\t\tprint(i\"handled {value}\");\n",
    "\t\t},\n",
    "\t};\n",
    "\tprint(\"before\");\n",
    "\t(sink.on_event)(7);\n",
    "\tprint(\"after\");\n",
    "}\n",
);

#[test]
fn a_failing_program_exits_one_on_both_backends_without_rusts_banner() {
    let staged = stage();
    for (file, source, expected_stdout) in [
        ("native_probe_panic.vl", PANIC_PROBE, "before the panic\n"),
        (
            "native_probe_panic_async.vl",
            ASYNC_PANIC_PROBE,
            "before the async panic\n",
        ),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        let native = vilan(&staged)
            .args(["run", "--backend", "rust", file])
            .output()
            .expect("run the failing probe natively");
        let javascript = vilan(&staged)
            .args(["run", file])
            .output()
            .expect("run the failing probe on the JS backend");
        assert_eq!(
            native.status.code(),
            Some(1),
            "{file}: the native binary must exit 1, not Rust's 101:\n{}",
            String::from_utf8_lossy(&native.stderr)
        );
        assert_eq!(
            javascript.status.code(),
            Some(1),
            "{file}: the JS leg is the oracle and it exits 1"
        );
        assert_eq!(
            String::from_utf8_lossy(&native.stdout),
            String::from_utf8_lossy(&javascript.stdout),
            "{file}: stdout up to the failure must still be identical"
        );
        assert_eq!(
            String::from_utf8_lossy(&native.stdout),
            expected_stdout,
            "{file}: the probe must get as far as its own output, or this pin is \
             asserting nothing about the failure"
        );
        let stderr = program_stderr(&native);
        // Rust's banner names its THREAD (`thread 'main' panicked at
        // src/main.rs:..`); a vilan panic's own report (debugging.md S0) is
        // `panicked at <the .vl site>: <message>`, which node prints too.
        assert!(
            !stderr.contains("thread '") && !stderr.contains(".rs:"),
            "{file}: Rust's panic banner must not reach stderr: {stderr:?}"
        );
        assert!(
            !stderr.contains("RUST_BACKTRACE"),
            "{file}: Rust's backtrace note must not reach stderr: {stderr:?}"
        );
        // ONE line about the failure, and it is the program's own message —
        // node prints one too. Two was the shape before the executor stopped
        // reporting the root task as an unobserved failure.
        let said: Vec<&str> = stderr.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(
            said.len(),
            1,
            "{file}: one line about one failure: {said:?}"
        );
        assert!(
            said[0].contains("boom"),
            "{file}: and it is the program's own message: {said:?}"
        );
    }
}

const PANIC_PROBE: &str = concat!(
    "import std::io::{ print, panic };\n",
    "\n",
    "fun main() {\n",
    "\tprint(\"before the panic\");\n",
    "\tpanic(\"boom\");\n",
    "}\n",
);

const ASYNC_PANIC_PROBE: &str = concat!(
    "import std::io::{ print, panic };\n",
    "import std::time::sleep;\n",
    "\n",
    "async fun main() {\n",
    "\tprint(\"before the async panic\");\n",
    "\tsleep(1);\n",
    "\tpanic(\"boom\");\n",
    "}\n",
);

/// F25: printing a host handle is refused where it is WRITTEN (a function
/// prints its type on both backends since E293).
///
/// Order 38 answered both with a runtime panic carrying the reason, which is
/// honest and one release too late — what node prints there is its own object
/// inspection (`Promise { <pending> }`, `[Function (anonymous)]`), so the
/// program cannot work and nothing is gained by letting it build.
///
/// F130: the same refusal for a task whose callee never SUSPENDS — `async
/// work()` there was typed `Promise<i32>` (no `std::task` in the program),
/// which has no native rendering, so the rendered test never saw it: the
/// build went through and the run panicked. It is refused by its vilan type —
/// `Task<i32>` since B618 (an `async` seeds `std::task`), the same refusal
/// the suspending callee's task gets.
#[test]
fn printing_a_host_handle_is_refused_at_compile_time() {
    let staged = stage();
    for (file, source, needle) in [
        (
            "native_probe_print_task.vl",
            PRINT_HANDLE_PROBE,
            "`print` of the host handle `Task`",
        ),
        (
            "native_probe_f130_print_ready_task.vl",
            PRINT_READY_TASK_PROBE,
            "`print` of the host handle `Task`",
        ),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        let output = vilan(&staged)
            .args(["build", "--backend", "rust", "--stdout", file])
            .output()
            .expect("build the probe");
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{file} must be refused rather than built"
        );
        assert!(
            message.contains(needle),
            "{file} must be refused by name (`{needle}`); it said:\n{message}"
        );
        // Non-vacuous: the JS backend BUILDS the same program, so the refusal
        // is the native backend's answer and not a defect in the probe.
        let javascript = vilan(&staged)
            .args(["build", file])
            .output()
            .expect("build the probe on the JS backend");
        assert!(
            javascript.status.success(),
            "{file} must be a program the JS backend accepts:\n{}",
            String::from_utf8_lossy(&javascript.stderr)
        );
    }
}

const PRINT_READY_TASK_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "async fun work(): i32 {\n",
    "\t7\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet task = async work();\n",
    "\tprint(task);\n",
    "}\n",
);

const PRINT_HANDLE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::time::sleep;\n",
    "\n",
    "async fun work(): i32 {\n",
    "\tsleep(1);\n",
    "\t7\n",
    "}\n",
    "\n",
    "async fun main() {\n",
    "\tlet task = async work();\n",
    "\tprint(task);\n",
    "}\n",
);

/// A124 R3: the two object shapes the native backend does not lower are
/// refused BY NAME, and the JS backend builds both — so each refusal is the
/// native answer, not a broken probe. A `&mut self` slot would write through a
/// counted pointer every copy of the object shares (the JS backend copies the
/// pair instead); an async member's slot would answer a future no object slot
/// is built to carry.
#[test]
fn an_object_the_native_backend_cannot_lower_is_refused_by_name() {
    let staged = stage();
    for (file, source, needle) in [
        (
            "native_probe_dyn_mut.vl",
            DYN_MUT_SELF_PROBE,
            "`Counter::bump` through a `dyn` object (a `&mut self` slot",
        ),
        (
            "native_probe_dyn_async.vl",
            DYN_ASYNC_PROBE,
            "the async member `Fetch::get` through a `dyn` object",
        ),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        let output = vilan(&staged)
            .args(["build", "--backend", "rust", "--stdout", file])
            .output()
            .expect("build the probe");
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{file} must be refused rather than built"
        );
        assert!(
            message.contains(needle),
            "{file} must be refused by name (`{needle}`); it said:\n{message}"
        );
        let javascript = vilan(&staged)
            .args(["build", file])
            .output()
            .expect("build the probe on the JS backend");
        assert!(
            javascript.status.success(),
            "{file} must be a program the JS backend accepts:\n{}",
            String::from_utf8_lossy(&javascript.stderr)
        );
    }
}

const DYN_MUT_SELF_PROBE: &str = concat!(
    "trait Counter { fun get(self): i32; fun bump(&mut self): void; }\n",
    "struct C { n: i32 }\n",
    "impl C with Counter {\n",
    "\tfun get(self): i32 { self.n }\n",
    "\tfun bump(&mut self): void { self.n = self.n + 1; }\n",
    "}\n",
    "fun main() {\n",
    "\tmut a: dyn Counter = C { n = 1 };\n",
    "\ta.bump();\n",
    "\tprint(a.get());\n",
    "}\n",
);

const DYN_ASYNC_PROBE: &str = concat!(
    "trait Fetch { async fun get(self): str; }\n",
    "struct Local { u: str }\n",
    "impl Local with Fetch { fun get(self): str { \"local\" } }\n",
    "fun show(f: dyn Fetch) { print(f.get()); }\n",
    "fun main() { show(Local { u = \"b\" }); }\n",
);

/// S1b's monomorphisation, held to the shape rather than to one program: a
/// generic function, a generic struct and a generic enum each emit ONE Rust
/// item per instantiation, and two instantiations of one declaration are two
/// distinct items.
///
/// Written as an inline probe rather than over the corpus because the corpus
/// has no program that instantiates one declaration at two types AND prints
/// both — which is precisely the case a single-instance emitter would pass.
#[test]
fn one_declaration_at_two_types_emits_two_rust_items() {
    let staged = stage();
    let probe = staged.join("native_probe_mono.vl");
    std::fs::write(&probe, MONO_PROBE).expect("write the probe program");
    let output = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_mono.vl",
        ])
        .output()
        .expect("build the probe");
    let source = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "the monomorphisation probe was refused:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Two instances of the function, two of the struct, two of the enum. The
    // names carry the declaration's id and a per-declaration sequence number,
    // so counting the DECLARED items is counting the instances.
    let count = |needle: &str| source.matches(needle).count();
    assert_eq!(
        count("fn identity_"),
        2,
        "two instances of `identity`:\n{source}"
    );
    assert_eq!(
        count("struct Pair_"),
        2,
        "two instances of `Pair`:\n{source}"
    );
    assert_eq!(count("enum Tree_"), 2, "two instances of `Tree`:\n{source}");
    // And the instantiations are really distinct: one `Pair` holds an i32 left,
    // the other a string one.
    assert!(source.contains("left: i32"), "{source}");
    assert!(source.contains("left: vilan_rt::Str"), "{source}");
    // A NON-generic declaration keeps S1a's plain `{name}_{id}` — the property
    // that leaves every program the previous slice emitted byte-identical.
    assert!(
        source.contains("fn plain_"),
        "a non-generic function keeps its unsuffixed name:\n{source}"
    );

    let run = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_mono.vl"])
        .output()
        .expect("run the probe natively");
    let javascript = vilan(&staged)
        .args(["run", "native_probe_mono.vl"])
        .output()
        .expect("run the probe on the JS backend");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&javascript.stdout),
        "the two backends disagree about the monomorphised program"
    );
}

/// The monomorphisation probe: one generic function, one generic struct and
/// one generic enum, each at TWO instantiations, plus a non-generic function
/// whose emitted name must not move.
const MONO_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun identity<T>(value: T): T { value }\n",
    "\n",
    "fun plain(n: i32): i32 { n + 1 }\n",
    "\n",
    "struct Pair<A, B> { left: A, right: B }\n",
    "\n",
    "enum Tree<T> { Leaf(T), Empty }\n",
    "\n",
    "fun main() {\n",
    "\tprint(identity(3));\n",
    "\tprint(identity(\"hi\"));\n",
    "\tprint(plain(1));\n",
    "\tlet a = Pair { left = 1, right = \"two\" };\n",
    "\tlet b = Pair { left = \"a\", right = 2 };\n",
    "\tprint(a.left);\n",
    "\tprint(b.right);\n",
    "\tlet leaf: Tree<i32> = Tree::Leaf(7);\n",
    "\tlet word: Tree<str> = Tree::Leaf(\"x\");\n",
    "\tmatch leaf {\n",
    "\t\tTree::Leaf(let v) => { print(v); },\n",
    "\t\tTree::Empty => { print(0); },\n",
    "\t}\n",
    "\tmatch word {\n",
    "\t\tTree::Leaf(let v) => { print(v); },\n",
    "\t\tTree::Empty => { print(\"\"); },\n",
    "\t}\n",
    "}\n",
);

/// A string literal's ESCAPES mean the same thing on both backends.
///
/// S1a wrote a literal's source text straight into a Rust literal and escaped
/// its backslashes, so `print("a\nb")` printed `a\nb` natively against the JS
/// backend's two lines — and because no program in the accepted corpus carried
/// an escape, the differential never saw it. This is that class, as a probe,
/// covering every escape the lexer admits and a literal backslash.
///
/// B652: until Order 55 the decoder knew six escapes and kept every other one
/// VERBATIM on both backends alike — `"\x41"` was four characters, `"\u{1F600}"`
/// nine — so agreement alone hid it. The probe's output is now pinned whole,
/// beside the agreement: the three lengths of the item, the `\u0301` combining
/// mark of its five-`let` file (`q\u{301}b` is three units), a surrogate pair,
/// and an escape on each side of an interpolation hole.
#[test]
fn a_string_literals_escapes_mean_the_same_thing_on_both_backends() {
    let staged = stage();
    let probe = staged.join("native_probe_escapes.vl");
    std::fs::write(&probe, ESCAPE_PROBE).expect("write the probe program");
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", "native_probe_escapes.vl"])
        .output()
        .expect("run the escape probe natively");
    assert!(
        native.status.success(),
        "{}",
        String::from_utf8_lossy(&native.stderr)
    );
    let javascript = vilan(&staged)
        .args(["run", "native_probe_escapes.vl"])
        .output()
        .expect("run the escape probe on the JS backend");
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        String::from_utf8_lossy(&javascript.stdout),
        "the two backends disagree about a string literal's escapes"
    );
    // Non-vacuous by construction: the JS side really does interpret them.
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        ESCAPE_PROBE_OUTPUT,
        "the probe's escapes must decode to their values"
    );
}

const ESCAPE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tprint(\"a\\nb\");\n",
    "\tprint(\"tab\\there\");\n",
    "\tprint(\"cr\\rhere\");\n",
    "\tprint(\"quote\\\"q\");\n",
    "\tprint(\"back\\\\slash\");\n",
    "\tprint(\"unicode\\u0041escape\");\n",
    "\tprint(\"\\x41\".len());\n",
    "\tprint(\"\\u{1F600}\".len());\n",
    "\tprint(\"a\\u{10FFFF}\".len());\n",
    "\tprint(\"\\uD83D\\uDE00\" == \"\\u{1F600}\");\n",
    "\tprint(i\"{\"\\b\".code_at(0)} {\"\\f\".code_at(0)} {\"\\v\".code_at(0)} {\"\\0\".code_at(0)} {\"\\'\"} {\"\\{\\}\"}\");\n",
    "\tlet mark = \"\\u0301\";\n",
    "\tprint(i\"q{mark}b\".len());\n",
    "\tprint(\"q\\u0301b\".len());\n",
    "\tprint(i\"\\x41{1}\\u{1F600}\".len());\n",
    "}\n",
);

const ESCAPE_PROBE_OUTPUT: &str = "a\nb\ntab\there\ncr\rhere\nquote\"q\nback\\slash\nunicodeAescape\n1\n2\n3\ntrue\n8 12 11 0 ' {}\n3\n3\n4\n";

/// C15's measurement, as a pin rather than as a number in a report: the
/// emitter's boxed-binding count is REACHABLE, and it is zero over a program
/// with no mutably-captured binding and non-zero over one that has.
///
/// R3 ruled that v1 boxes every mutably-captured binding and that the count is
/// what pays for the by-value capture optimisation later. A measurement nothing
/// holds to a shape is a measurement that silently stops being taken.
#[test]
fn the_boxed_binding_count_is_reachable_and_counts_the_right_bindings() {
    let staged = stage();
    let none = staged.join("native_probe_boxed_none.vl");
    std::fs::write(
        &none,
        "import std::io::print;\n\nfun main() {\n\tlet n = 1;\n\tlet f = || { n + 1 };\n\tprint(f());\n}\n",
    )
    .expect("write the probe");
    let some = staged.join("native_probe_boxed_some.vl");
    std::fs::write(
        &some,
        "import std::io::print;\n\nfun main() {\n\tmut n = 1;\n\tlet bump = || { n = n + 1; };\n\tbump();\n\tbump();\n\tprint(n);\n}\n",
    )
    .expect("write the probe");

    let count = |program: &str| {
        let output = vilan(&staged)
            .env("VILAN_NATIVE_REPORT_BOXED", "1")
            .args(["build", "--backend", "rust", program])
            .output()
            .expect("build the probe");
        assert!(
            output.status.success(),
            "{program}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .find_map(|line| line.strip_prefix("vilan-native: boxed-bindings="))
            .unwrap_or_else(|| panic!("{program} printed no boxed-bindings line:\n{text}"))
            .trim()
            .parse::<usize>()
            .expect("a count")
    };
    assert_eq!(
        count("native_probe_boxed_none.vl"),
        0,
        "a binding a closure only READS is not boxed"
    );
    assert_eq!(
        count("native_probe_boxed_some.vl"),
        1,
        "a binding a closure WRITES is boxed (spec §6.9: a closure captures the binding)"
    );
}

/// A numeric literal in an ASSIGNMENT takes its width from the position, the
/// way one in a `let` already did (B370's law, on the paths the native emitter
/// had not carried it down).
///
/// `mut i: u53 = 5; i -= 1;` emitted `i - (1i32)` against a `u64` and rustc
/// refused the program — a BACKEND defect, and one the byte gate could not see
/// because no corpus program assigns a literal to a non-default width. Four
/// positions are in here, because each carries the expectation down a
/// different path: a plain binding, a subscript, a field, a counted cell's
/// `write()`, and a module-level binding's own initializer. The subscripts are
/// deliberately literal: an index is an index whatever the assignment expects,
/// and a first fix made `xs[1]` come out `xs[(1u64)]`.
const LITERAL_WIDTH_PROBE: &str = concat!(
    "import std::shared::Shared;\n",
    "\n",
    "struct Counter { n: u53 }\n",
    "\n",
    "mut level: u32 = 10;\n",
    "\n",
    "fun main() {\n",
    "\tmut a: u53 = 5;\n",
    "\ta -= 1;\n",
    "\ta += 2;\n",
    "\ta *= 3;\n",
    "\tmut b: i53 = 9;\n",
    "\tb = b - 1;\n",
    "\tmut c: u32 = 7;\n",
    "\tc /= 2;\n",
    "\tmut d: u8 = 200;\n",
    "\td -= 100;\n",
    "\tmut e: i8 = -5;\n",
    "\te += 3;\n",
    "\tmut f: f64 = 1.5;\n",
    "\tf *= 2;\n",
    "\tmut xs: List<u53> = [5u53, 6u53];\n",
    "\txs[0] -= 1;\n",
    "\txs[1] = xs[1] + 2;\n",
    "\tmut counter = Counter { n = 9 };\n",
    "\tcounter.n -= 4;\n",
    "\tlet cell: Shared<u53> = Shared::new(3u53);\n",
    "\tcell.write() = cell.read() + 1;\n",
    "\tlevel -= 3;\n",
    "\tprint(xs);\n",
    "\tprint(i\"{a} {b} {c} {d} {e} {f} {counter.n} {cell.read()} {level}\");\n",
    "}\n",
);

#[test]
fn a_literal_assigned_to_a_narrow_binding_takes_the_bindings_width() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_width.vl"), LITERAL_WIDTH_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_width.vl"),
        Verdict::Identical,
        "a literal assigned into a non-default width must take that width — a mismatch is a \
         rustc refusal of the emitted Rust, which is a backend defect"
    );
}

/// B389's five literal positions, natively: an unsuffixed literal takes its
/// context's width where the POSITION states none the emitter can read — the
/// left operand of a comparison and of an arithmetic operator, a `match` arm,
/// a generic call's argument, a list literal's elements, and a bare `let`
/// typed by a later use (through a comparison peer and a binding built from
/// it). The JS backend has one number and never asks; the Rust one wrote
/// `0i32 < n_u64` and `identity((5i32))` for a `u64` instance until the
/// solver recorded each literal's settled width.
const LITERAL_POSITIONS_PROBE: &str = concat!(
    "fun take(count: u53): u53 { count }\n",
    "fun half(value: f64): f64 { value / 2 }\n",
    "fun identity<T>(value: T): T { value }\n",
    "\n",
    "fun main() {\n",
    "\tlet n: u53 = 4;\n",
    "\tprint(take(1 + n));\n",
    "\tif 0 < n { print(\"positive\"); }\n",
    "\tlet m = 10 - n;\n",
    "\tprint(take(m));\n",
    "\tlet xs: List<u32> = [0, 1, 2];\n",
    "\tprint(xs[2]);\n",
    "\tmatch n {\n",
    "\t\t4 => print(\"four\"),\n",
    "\t\t_ => print(\"other\"),\n",
    "\t}\n",
    "\tlet k: i53 = identity(5);\n",
    "\tprint(k);\n",
    "\tlet bare = 7;\n",
    "\tprint(take(bare));\n",
    "\tmut i = 0;\n",
    "\tlet limit: u53 = 3;\n",
    "\tfor i < limit { i += 1; }\n",
    "\tprint(take(i));\n",
    "\tlet one = 1;\n",
    "\tlet halved = one / 2;\n",
    "\tprint(half(one));\n",
    "\tprint(halved);\n",
    "\tlet x: f64 = 3;\n",
    "\tprint(1 / x);\n",
    "\tprint(3 / 2.0);\n",
    "\tlet quarter = 1 / 4.0;\n",
    "\tprint(quarter);\n",
    "}\n",
);

#[test]
fn the_five_literal_positions_take_their_contexts_width_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_literal_positions.vl"),
        LITERAL_POSITIONS_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_literal_positions.vl"),
        Verdict::Identical,
        "a literal must take its context's width in every position B389 names — a mismatch is \
         a rustc refusal of the emitted Rust, which is a backend defect"
    );
}

/// B397: `combine` over a source whose value is itself a TUPLE. The JS
/// backend read it wrong (`x=1,2 y=c l=undefined`) until the comprehension was
/// emitted unrolled for that instance; the native one refuses a mapped tuple by
/// name today. The claim held here is the differential's own: whatever the
/// native backend does with this program, it is never a DIFFERENT answer — a
/// refusal now, the same bytes once it lowers comprehensions.
const COMBINE_TUPLE_ELEMENT_PROBE: &str = concat!(
    "import std::reactive::{ SignalCell, combine };\n",
    "\n",
    "fun main() {\n",
    "\tlet point = SignalCell::new((1, 2));\n",
    "\tlet label = SignalCell::new(\"c\");\n",
    "\tlet both = combine((point, label)).memo();\n",
    "\tlet ((x, y), l) = both.get();\n",
    "\tprint(i\"{x} {y} {l}\");\n",
    "\tpoint.set((3, 4));\n",
    "\tlet ((x2, y2), l2) = both.get();\n",
    "\tprint(i\"{x2} {y2} {l2}\");\n",
    "}\n",
);

#[test]
fn combine_over_a_tuple_valued_source_is_never_a_different_answer_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_combine_tuple.vl"),
        COMBINE_TUPLE_ELEMENT_PROBE,
    )
    .expect("write the probe program");
    let verdict = compare(&staged, "native_probe_combine_tuple.vl");
    assert!(
        !matches!(verdict, Verdict::Broken(_)),
        "the native backend must refuse this program by name or print what node prints: \
         {verdict:?}"
    );
}

/// F31's trap, in one program: the read whose binding was declared OUTSIDE the
/// loop keeps its copy, and the read whose binding the loop body itself
/// declares moves.
///
/// "No later read" alone gets the first one wrong — `weigh(names)` IS the last
/// read of `names` in the text, and moving there empties the binding the second
/// iteration reads. Nothing reads `names` after the loop, deliberately: a read
/// after it would make the loop read not-last for the trivial reason and the
/// pin would measure nothing. The rule asks "deeper in a repeating region than
/// the DECLARATION", which answers both halves with one question, and the two
/// are in one program so a fix that satisfies either alone fails here.
const LOOP_TRAP_PROBE: &str = concat!(
    "struct Row { id: usize, tags: List<str> }\n",
    "\n",
    "fun weigh(tags: List<str>): usize { tags.len() }\n",
    "fun weigh_row(row: Row): usize { row.tags.len() + row.id }\n",
    "\n",
    "fun main() {\n",
    "\tlet names = [\"alpha\", \"beta\"];\n",
    "\tmut total = 0;\n",
    "\tmut i = 0;\n",
    "\tfor i < 3 {\n",
    "\t\ttotal = total + weigh(names);\n",
    "\t\tlet row = Row { id = i, tags = [\"one\"] };\n",
    "\t\ttotal = total + weigh_row(row);\n",
    "\t\ti = i + 1;\n",
    "\t}\n",
    "\tprint(total);\n",
    "}\n",
);

#[test]
fn a_last_use_inside_a_loop_keeps_its_copy_and_one_declared_inside_it_moves() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_loop_trap.vl"), LOOP_TRAP_PROBE)
        .expect("write the probe program");
    assert_eq!(
        copy_census_of(&staged, "native_probe_loop_trap.vl"),
        (1, 1),
        "the read of a binding declared OUTSIDE the loop must copy, and the read of one the \
         loop body declares must move"
    );
    assert_eq!(
        compare(&staged, "native_probe_loop_trap.vl"),
        Verdict::Identical,
        "and the program still prints the same bytes on both backends"
    );
}

/// F31's census: the consumed place reads the native emitter COPIES, and the
/// ones it moves because the read is its binding's last use.
///
/// The committed table, beside `copy-elision-census.tsv` and for the same
/// reason its own head gives: the byte gate above already holds every one of
/// these programs identical on both backends, so a change in elision cannot
/// ship unnoticed — but it arrives as an unlabelled behaviour, and elision is
/// exactly where the gate and the meaning come apart. A program that loses a
/// copy is a win; a program that GAINS one is a regression in the liveness
/// walk, and byte-identical output says the same thing about both.
///
/// **What is counted** is not every `.clone()` in the emitted Rust — a refcount
/// bump on a handle is one of those and is not a copy. It is the copies
/// `copy_a_consumed_place_read` decides: the consumed positions rule 1's own
/// marking never reached (a closure call's arguments, a variant constructor's,
/// a destructure's), which are exactly the ones the native liveness pass is
/// answerable for.
///
/// **The capture column** (F50) counts what that consumed-read count cannot
/// see: the copies a closure's capture prelude takes when the closure is
/// created (`let items = items.clone();` ahead of the `move`), excluding the
/// handle bumps (a boxed binding's cell, a closure, a counted host handle, a
/// `str`) and scalars. It is the number closure-captures-on-native.md §4.2's
/// shared-capture work has to move.
///
/// **The programs** are [`DEFAULT_SUITE`] plus the paper's board probe, because
/// that is the set the byte gate runs on every build; the whole corpus is one
/// list away and costs an emit per program.
const NATIVE_COPY_CENSUS: &str = "crates/vilan-cli/tests/native-copy-census.tsv";

/// One program's consumed-read census — copied, elided — as the compiler
/// reports it under `VILAN_NATIVE_REPORT_COPIES=1`.
fn copy_census_of(staged: &Path, program: &str) -> (usize, usize) {
    let (copied, elided, _) = copy_census_line_of(staged, program);
    (copied, elided)
}

/// One program's whole census line: copied, elided, and the capture copies.
fn copy_census_line_of(staged: &Path, program: &str) -> (usize, usize, usize) {
    let output = vilan(staged)
        .env("VILAN_NATIVE_REPORT_COPIES", "1")
        .args(["build", "--backend", "rust", "--stdout", program])
        .output()
        .expect("emit the program");
    assert!(
        output.status.success(),
        "{program} must emit for the census:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|line| line.starts_with("vilan-native: consumed-copies="))
        .unwrap_or_else(|| panic!("{program} reported no copy census"));
    let mut numbers = line
        .split(|character: char| !character.is_ascii_digit())
        .filter(|piece| !piece.is_empty())
        .map(|piece| piece.parse::<usize>().expect("a count"));
    let copied = numbers.next().expect("the copied count");
    let elided = numbers.next().expect("the elided count");
    let captured = numbers.next().expect("the capture count");
    (copied, elided, captured)
}

/// F50: the capture column counts a closure-creation COPY and nothing else.
/// The probe's one closure captures six bindings and copies exactly one of
/// them: the list. The `Shared`, the `str` (an `Rc<str>`), the closure (an
/// `Rc`) and the boxed `mut` binding (its `Captured` cell) are handle bumps,
/// and the `i32` is a scalar.
#[test]
fn the_capture_column_counts_a_copied_capture_and_no_handle() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_capture_copies.vl"),
        concat!(
            "import std::io::print;\n",
            "import std::shared::Shared;\n",
            "\n",
            "fun main() {\n",
            "\tlet items = [1, 2, 3];\n",
            "\tlet cell = Shared::new(4);\n",
            "\tlet name = \"n\";\n",
            "\tlet twice = |k: i32| k * 2;\n",
            "\tlet count = 5;\n",
            "\tmut seen = 0;\n",
            "\tlet report = || {\n",
            "\t\tseen += 1;\n",
            "\t\tprint(i\"{name} {items.len()} {cell.read()} {twice(count)} {seen}\");\n",
            "\t};\n",
            "\treport();\n",
            "}\n",
            "\n",
            "main();\n",
        ),
    )
    .expect("write the probe program");
    let (_, _, captured) = copy_census_line_of(&staged, "native_probe_capture_copies.vl");
    assert_eq!(captured, 1, "only the list is copied into the closure");
    assert_eq!(
        compare(&staged, "native_probe_capture_copies.vl"),
        Verdict::Identical,
        "and the program prints the same bytes on both backends"
    );
}

#[test]
fn the_native_copy_census_matches_its_table() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_board.vl"), BOARD_PROBE)
        .expect("write the board probe");
    let programs: Vec<&str> = DEFAULT_SUITE
        .iter()
        .copied()
        .chain(std::iter::once("native_probe_board.vl"))
        .collect();
    // An emission (`build --stdout`) runs no cargo: the worker's target is
    // never written.
    let rows = legs_in_parallel("copies", programs, |program, _| {
        let (copied, elided, captured) = copy_census_line_of(&staged, program);
        format!(
            "{}\t{copied}\t{elided}\t{captured}",
            program.trim_end_matches(".vl")
        )
    });
    let measured = format!(
        "{}{}\n",
        concat!(
            "# Consumed place reads the NATIVE emitter copied, and the ones it\n",
            "# moved at a last use (tracker F31); then the values a closure's\n",
            "# capture prelude copied at its creation (F50). Regenerate with\n",
            "# VILAN_REGENERATE_NATIVE_COPY_CENSUS=1 cargo test -p vilan-cli \
             --test native_differential\n",
        ),
        rows.join("\n")
    );
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(NATIVE_COPY_CENSUS);
    if std::env::var_os("VILAN_REGENERATE_NATIVE_COPY_CENSUS").is_some() {
        std::fs::write(&path, &measured).expect("write the census");
        return;
    }
    let committed = std::fs::read_to_string(&path).expect("read the committed census");
    assert_eq!(
        committed, measured,
        "the native copy census moved; read the difference, then regenerate with \
         VILAN_REGENERATE_NATIVE_COPY_CENSUS=1"
    );
}

/// F29: a program whose host bindings sit ONLY inside a refused call — in its
/// arguments, and in the body of a closure among them.
///
/// `host_name` is reached nowhere but inside the argument of the refused
/// `set_priority` call; `range_i32` nowhere but inside the body of the closure
/// the refused `on_exit` takes. Neither was in the census before
/// the walk continued past a refusal, which is how `createServer`'s handler hid
/// nine bindings from the census that sized F18.
///
/// The argument pair is the PROGRAM's own `node:os` bindings, which no backend
/// table will ever answer: the pair had been `random_bytes(random_uuid()..)`,
/// and F40 lowered both, which turned the pin's shape into a program with
/// nothing hidden in it. A pair the runtime cannot grow into keeps it measuring
/// the walk rather than the runtime's coverage. The closure-taking refusal is
/// the program's own for the same reason: it had been std's
/// `hmr_register_teardown`, which F1 S1b lowered (inert: a native build has no
/// HMR shim).
const CENSUS_PROBE: &str = concat!(
    "import std::random::range_i32;\n",
    "import std::io::print;\n",
    "\n",
    "[extern(\"node:os\", \"hostname\")]\n",
    "external fun host_name(): str;\n",
    "\n",
    "[extern(\"node:os\", \"setPriority\")]\n",
    "external fun set_priority(name: str): i32;\n",
    "\n",
    "[extern(\"node:process\", \"on\", retains)]\n",
    "external fun on_exit(handler: || void);\n",
    "\n",
    "fun main() {\n",
    "\tprint(set_priority(host_name()));\n",
    "\ton_exit(|| { print(range_i32(1, 4)); });\n",
    "}\n",
);

/// F29's pin: the host census reports what a REFUSAL stands in front of.
///
/// The census answers "what host surface does this program still need", and a
/// walk that stops at the first refusal answers a smaller question. The two
/// bindings asserted here are each reachable through exactly ONE refused
/// construct, so a walk that stops names neither — which is what makes this
/// pin measure the continuation rather than the program.
#[test]
fn the_host_census_walks_past_a_refusal_into_its_arguments_and_closure_bodies() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_census.vl"), CENSUS_PROBE)
        .expect("write the probe program");
    let output = vilan(&staged)
        .env("VILAN_NATIVE_HOST_CENSUS", "1")
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_census.vl",
        ])
        .output()
        .expect("census the probe");
    assert!(
        output.status.success(),
        "the census emit failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let census = String::from_utf8_lossy(&output.stdout);
    for hidden in [
        // Reached only inside the ARGUMENT of a refused host binding's call.
        "the host binding `host_name`",
        // Reached only inside the BODY of a closure handed to a refused one.
        "the intrinsic `RandomInt`",
    ] {
        assert!(
            census.contains(hidden),
            "the census must walk past a refusal and report `{hidden}`:\n{census}"
        );
    }
    // And the refusals themselves are still reported, which is what the walk is
    // a continuation OF.
    for refused in [
        "the host binding `set_priority`",
        "the host binding `on_exit`",
    ] {
        assert!(
            census.contains(refused),
            "the census must still name the refusal itself `{refused}`:\n{census}"
        );
    }
}

/// F30: a binding that lives in a CELL, mutated IN PLACE through every spelling
/// the language has for it.
///
/// A module-level binding is a `thread_local!` and a mutably-captured one is a
/// `Captured` cell; a read of either answers a VALUE, which is right for a value
/// and silently wrong for a place — the mutation lands in a temporary that is
/// dropped at the end of the statement. Every line below printed the
/// UNMUTATED value natively while the JS backend printed the mutated one, and
/// none of them was visible to the whole-set differential because every mutated
/// module binding in the corpus holds a `Shared`, whose copy is the same cell.
///
/// The last two lines are the borrow's own hazard rather than the copy's: the
/// cell is borrowed for the whole of the mutating call, so a read of the same
/// binding among the ARGUMENTS has to happen before the borrow is taken.
const CELL_PLACE_PROBE: &str = concat!(
    "struct Counter { n: i32 }\n",
    "\n",
    "impl Counter {\n",
    "\tfun bump(&mut self) { self.n = self.n + 1; }\n",
    "}\n",
    "\n",
    "mut counts: List<usize> = [1, 2];\n",
    "mut counter: Counter = Counter { n = 0 };\n",
    "\n",
    "fun record(value: usize) { counts.push(value); }\n",
    "\n",
    "fun grow(xs: &mut List<usize>, by: usize) { xs.push(by); }\n",
    "\n",
    "fun main() {\n",
    "\trecord(7);\n",
    "\tprint(counts);\n",
    "\tcounter.bump();\n",
    "\tcounter.bump();\n",
    "\tprint(counter.n);\n",
    "\tcounter.n = 41;\n",
    "\tprint(counter.n);\n",
    "\tcounts[0] = 5;\n",
    "\tprint(counts);\n",
    "\tgrow(&mut counts, 9);\n",
    "\tprint(counts);\n",
    "\tmut seen: List<usize> = [];\n",
    "\tmut inner: Counter = Counter { n = 0 };\n",
    "\tlet bump = || { seen.push(seen.len()); inner.bump(); };\n",
    "\tbump();\n",
    "\tbump();\n",
    "\tprint(seen);\n",
    "\tprint(inner.n);\n",
    "\tcounts.push(counts.len());\n",
    "\tprint(counts);\n",
    "\tgrow(&mut counts, counts.len());\n",
    "\tprint(counts);\n",
    "}\n",
);

/// F30's pin: every cell-resident binding above is mutated IN PLACE, on both
/// backends, to the same bytes.
///
/// It is written as ONE program because it is one defect seen from seven
/// sides — a mutating intrinsic's receiver, a `&mut self` method, a field
/// write, an index write, a `&mut` argument, and the two argument orders the
/// borrow constrains — and because a program that mixes them is the one that
/// catches a fix applied at only one of them.
#[test]
fn a_binding_that_lives_in_a_cell_is_mutated_in_place_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_cell_place.vl"), CELL_PLACE_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_cell_place.vl"),
        Verdict::Identical,
        "a module-level or mutably-captured binding mutated in place must be mutated in the CELL, \
         not in a copy of its value"
    );
}

/// `native-apps.md`'s probe, verbatim from
/// `proposals/projects/vilan/proposal/native-apps-probe/board.vl` — copied
/// rather than referenced because the proposals repository is not a build
/// input.
const BOARD_PROBE: &str = concat!(
    "import std::reactive::{ Owner, SignalCell };\n",
    "\n",
    "struct Todo { id: i32, title: str, done: bool }\n",
    "\n",
    "struct Board { name: str, todos: List<Todo> }\n",
    "\n",
    "impl Board {\n",
    "\tfun new(name: str): Board { Board { name, todos = [] } }\n",
    "\tfun add(&mut self, todo: Todo) { self.todos.push(todo); }\n",
    "\tfun open(self): i32 {\n",
    "\t\tmut n = 0;\n",
    "\t\tfor todo in self.todos { if !todo.done { n = n + 1; } }\n",
    "\t\tn\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut board = Board::new(\"inbox\");\n",
    "\tboard.add(Todo { id = 1, title = \"write the paper\", done = false });\n",
    "\tboard.add(Todo { id = 2, title = \"read the census\", done = true });\n",
    "\tmut snapshot = board.todos;\n",
    "\tsnapshot.push(Todo { id = 3, title = \"ghost\", done = false });\n",
    "\tprint(board.todos.len());\n",
    "\tprint(snapshot.len());\n",
    "\tlet count: SignalCell<i32> = SignalCell::new(board.open());\n",
    "\tmut seen: List<i32> = [];\n",
    "\tlet owner = Owner::new();\n",
    "\tlet _sub = owner.take(count.sub(|value| { seen.push(value); }));\n",
    "\tboard.add(Todo { id = 4, title = \"ship it\", done = false });\n",
    "\tcount.set(board.open());\n",
    "\tprint(seen.len());\n",
    "\towner.dispose();\n",
    "\tcount.set(99);\n",
    "\tprint(seen.len());\n",
    "\tprint(count.get());\n",
    "}\n",
);

/// J6's exit: every async corpus program the backend ACCEPTS prints
/// byte-identically, and the ones it refuses say which construct stopped them.
///
/// The census is printed for the same reason the corpus sweep prints its own —
/// the list of refusals IS the work list, and a reader who runs this wants to
/// see it shrink.
#[test]
fn every_async_corpus_program_is_identical_or_named() {
    let staged = stage();
    let mut identical_programs: Vec<String> = Vec::new();
    let mut refused: Vec<(String, String)> = Vec::new();
    let mut broken = Vec::new();
    for program in ASYNC_SUITE {
        match compare(&staged, program) {
            Verdict::Identical => identical_programs.push((*program).to_string()),
            Verdict::Refused(reason) => refused.push(((*program).to_string(), reason)),
            Verdict::Broken(detail) => broken.push(format!("{program}: {detail}")),
        }
    }
    eprintln!(
        "async differential: {} enumerated, {} identical, {} refused by name, {} broken",
        ASYNC_SUITE.len(),
        identical_programs.len(),
        refused.len(),
        broken.len()
    );
    for (program, reason) in &refused {
        eprintln!("  refused  {program}: {reason}");
    }
    for program in &identical_programs {
        eprintln!("  identical  {program}");
    }
    assert!(
        broken.is_empty(),
        "async programs the native backend ACCEPTED and then got wrong:\n{}",
        broken.join("\n")
    );
    // The two that compile today, and they are the right two.
    // `await-postfix.vl` was written as a BYTE-level gate on where the
    // parentheses of an await go, and every helper in it awaits, so every call
    // to one is awaited on the caller's behalf. `nursery.vl` is structured
    // concurrency whole: a helper's spawn, a grandchild spawned by a running
    // child, and a join that must wait for a child list which GREW while it was
    // draining. If either stops being identical the executor or the emitter's
    // async arms have moved.
    // F22: `adapt.vl` joins them. It is the corpus's ADAPTED-INSTANCE program
    // — one `map` called with an async closure at one site and a synchronous
    // one at another, and a `run` the same way — so it is the pin that this
    // emitter monomorphises on asyncness as well as on types. Two instances of
    // each callee come out, one `async fn` and one plain, and the program that
    // proves it is the one whose two answers must be the same bytes.
    for required in ["await-postfix.vl", "nursery.vl", "adapt.vl"] {
        assert!(
            identical_programs.iter().any(|program| program == required),
            "{required} must be byte-identical on both backends; the census was:\n{}",
            refused
                .iter()
                .map(|(program, reason)| format!("  {program}: {reason}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

/// The executor's ORDERING, through an emitted program rather than through a
/// `vilan-rt` unit test (J6).
///
/// `reactive-turns.vl` is the corpus's ordering pin and it is still refused for
/// its generics, so the ordering the backend must reproduce is pinned here
/// instead, on the three rules a reader can check by eye: a spawn is EAGER (its
/// `enter` prints before the line after the spawn expression), the deadline list
/// is ordered (the 5 ms task finishes before the 500 ms one that was spawned
/// FIRST), and a join answers the spawned value.
///
/// The two deadlines are 5 ms and 500 ms because this probe's claim is an
/// ORDER, and the suite's rule for one is at the head (N116): a hundredfold
/// gap, so no scheduling stall on this machine can let the later deadline tie
/// with the earlier and invert the two runtimes' answers.
#[test]
fn the_spawn_and_sleep_ordering_is_byte_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_spawn.vl"), SPAWN_ORDER_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_spawn.vl"),
        Verdict::Identical,
        "the executor's spawn and sleep ordering must match the JS turn model"
    );
    // N116: and the order the two agree on is the order this probe CLAIMS.
    //
    // `compare` asks only whether the two backends print the same bytes, so a
    // change that inverted the deadline list on BOTH of them would satisfy it
    // perfectly — and, before the deadlines were widened, a busy box could
    // invert node's alone, which is what made this pin flaky. Stating the
    // expected stdout costs one more `vilan run` and turns both of those into
    // a red that names the rule.
    let javascript = vilan(&staged)
        .args(["run", "native_probe_spawn.vl"])
        .output()
        .expect("run the JS backend");
    assert!(javascript.status.success(), "{javascript:?}");
    assert_eq!(
        String::from_utf8_lossy(&javascript.stdout),
        // A spawn is EAGER, so both `enter` lines precede `spawned`; the
        // deadline list is ordered, so `early` leaves first although `late`
        // was spawned first; and each join answers its own task's value.
        "enter late\nenter early\nspawned\nleave early\nearly\nleave late\nlate\n",
        "the three rules this probe exists for, spelled out"
    );
}

/// `std::time::Timer`'s memoized verdict, through an emitted program: a fired
/// timer answers `true` twice (from the memo, not from a second timer) and a
/// cancelled one answers `false`.
#[test]
fn a_timers_verdict_is_byte_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_timer.vl"), TIMER_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_timer.vl"),
        Verdict::Identical,
        "`Timer`'s verdict must be the same on both backends"
    );
}

/// `Task::settle_all` and `Task::race` — the two joins on `Task<T>`, through an
/// emitted program (J6).
///
/// `async-promise-all.vl` is the corpus's own pin on `settle_all` and it is
/// still refused, for its `[extern("node:timers/promises", "setTimeout")]`
/// rather than for anything about the join, so the same shape is pinned here
/// over `std::time::sleep`. `settle_all` preserves ORDER whatever the delays
/// are, and `race` answers the first task to settle while its loser keeps
/// running.
#[test]
fn the_two_task_joins_are_byte_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_joins.vl"), TASK_JOIN_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_joins.vl"),
        Verdict::Identical,
        "`Task::settle_all` and `Task::race` must answer the same on both backends"
    );
}

const TASK_JOIN_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::task::Task;\n",
    "import std::time::sleep;\n",
    "\n",
    "fun delayed(label: str, ms: i32): str {\n",
    "\tsleep(ms);\n",
    "\tlabel\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tmut tasks: List<Task<str>> = List::new();\n",
    "\ttasks.push(async delayed(\"a\", 20));\n",
    "\ttasks.push(async delayed(\"b\", 10));\n",
    "\ttasks.push(async delayed(\"c\", 30));\n",
    "\tlet results: List<str> = Task::settle_all(tasks);\n",
    "\tfor result in results {\n",
    "\t\tprint(result);\n",
    "\t}\n",
    "\tmut racers: List<Task<str>> = List::new();\n",
    "\tracers.push(async delayed(\"slow\", 40));\n",
    "\tracers.push(async delayed(\"quick\", 5));\n",
    "\tprint(Task::race(racers));\n",
    "}\n",
);

const SPAWN_ORDER_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::time::sleep;\n",
    "\n",
    "async fun step(label: str, ms: i32): str {\n",
    "\tprint(i\"enter {label}\");\n",
    "\tsleep(ms);\n",
    "\tprint(i\"leave {label}\");\n",
    "\tlabel\n",
    "}\n",
    "\n",
    "fun main() {\n",
    // N116: 1 ms and 12 ms were the deadlines, and under a parallel lane both
    // could be overdue by the time either runtime reached its timer phase —
    // at which point node fires them in INSERTION order (`late` first) while
    // the native executor fires them in DEADLINE order, and the two stdouts
    // part company over nothing. 5 ms and 500 ms is the same claim with a
    // stall budget: the ordering inverts only if a runtime takes half a
    // second to look at its timers.
    "\tlet late = async step(\"late\", 500);\n",
    "\tlet early = async step(\"early\", 5);\n",
    "\tprint(\"spawned\");\n",
    "\tprint(await early);\n",
    "\tprint(await late);\n",
    "}\n",
);

const TIMER_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::time::Timer;\n",
    "\n",
    "fun main() {\n",
    "\tlet fired = Timer::after(1);\n",
    "\tprint(fired.wait());\n",
    "\tprint(fired.wait());\n",
    "\tlet called_off = Timer::after(500);\n",
    "\tcalled_off.cancel();\n",
    "\tprint(called_off.wait());\n",
    "\tprint(\"done\");\n",
    "}\n",
);

#[test]
fn the_enumeration_finds_a_corpus_and_excludes_the_platform_programs() {
    let programs = platform_free_programs();
    assert!(
        programs.len() > 80,
        "the platform-free enumeration found only {} programs, which means the corpus moved or \
         the filter over-reaches",
        programs.len()
    );
    assert!(
        !programs
            .iter()
            .any(|program| program == "db.vl" || program == "file.vl"),
        "a program reaching the filesystem or a database is not platform-free"
    );
    assert!(programs.iter().any(|program| program == "bool.vl"));
}

/// F56: a `[resource]` type with NO `Drop` impl needs no teardown — move-only
/// is the analyzer's, and it reads the same on both backends — so the native
/// build emits it as an ordinary type. A142's pipe nodes are exactly that
/// (Drop-less `[resource]` structs holding closures), and before F56 every
/// program deriving a signal was refused at its first node.
///
/// The cases are Appendix A's prototype (`native/pipe_prototype.vl`): a fused
/// chain sealed once, a counting `switch` selector, a root and a pipe handed to
/// an `own` parameter, two chains sealed in sequence, and a pipe chosen by a
/// branch beside a Drop-less resource ENUM carrying one.
#[test]
fn a_resource_without_drop_builds_the_same_on_both_backends() {
    let staged = stage();
    let library = include_str!("native/pipe_prototype.vl");
    for (name, main) in [
        ("fused", PIPE_FUSED_MAIN),
        ("switch", PIPE_SWITCH_MAIN),
        ("own_parameter", PIPE_OWN_PARAMETER_MAIN),
        ("sealed_twice", PIPE_SEALED_TWICE_MAIN),
        ("branch", PIPE_BRANCH_MAIN),
    ] {
        let program = format!("native_probe_pipe_{name}.vl");
        std::fs::write(staged.join(&program), format!("{library}\n{main}"))
            .expect("write the probe program");
        assert_eq!(
            compare(&staged, &program),
            Verdict::Identical,
            "{program}: a Drop-less resource must build and print the same on both backends"
        );
    }
}

/// F56: a Drop-less resource handed on is MOVED natively, never copied. The
/// source binding is dead (the analyzer's move checker says so on both
/// backends), so a copy would be harmless for a type with no teardown — and
/// wasted, and a second owner of what the language says has one. Two move
/// sites, each of which copied before:
///
/// - a generic field read at a resource instantiation: the outer `Map`'s
///   `start` hands `self.up` — itself a `Map` — to the inner `start`. The
///   analyzer's decision is per instantiation (`UnlessResource`), and this
///   backend read only that a decision EXISTED;
/// - a destructuring `match` over an owned resource parameter, which copied
///   its subject as it does a data place's.
#[test]
fn a_resource_is_moved_not_copied_at_its_move_sites_natively() {
    let staged = stage();
    let library = include_str!("native/pipe_prototype.vl");
    let emit = |program: &str, main: &str| -> String {
        std::fs::write(staged.join(program), format!("{library}\n{main}"))
            .expect("write the probe program");
        let emitted = vilan(&staged)
            .args(["build", "--backend", "rust", "--stdout", program])
            .output()
            .expect("build the probe");
        assert!(
            emitted.status.success(),
            "{program} was refused:\n{}",
            String::from_utf8_lossy(&emitted.stderr)
        );
        String::from_utf8_lossy(&emitted.stdout).into_owned()
    };
    // The function whose signature names a parameter of a Rust type minted
    // from `prefix`, as (its parameter's name, its body).
    let owners_of = |source: &str, prefix: &str, name_prefix: &str| -> Vec<(String, String)> {
        source
            .split("\nfn ")
            .skip(1)
            .filter_map(|function| {
                let signature = function.lines().next()?;
                let marker = format!(": {prefix}");
                let at = signature.find(&marker)?;
                let name = signature[..at].rsplit(['(', ' ']).next()?.to_string();
                name.starts_with(name_prefix)
                    .then(|| (name, function.to_string()))
            })
            .collect()
    };

    // The fused chain: `Map<Map<Cell, ..>, ..>`. The Rust struct whose `up`
    // is itself a `Map` is the outer node.
    let fused = emit("native_probe_pipe_moves_fused.vl", PIPE_FUSED_MAIN);
    let outer = fused
        .split("\nstruct ")
        .skip(1)
        .find(|declaration| {
            declaration
                .lines()
                .nth(1)
                .is_some_and(|field| field.contains("up: Map_"))
        })
        .and_then(|declaration| declaration.split_whitespace().next())
        .unwrap_or_else(|| panic!("no `Map` over a `Map` in the emitted source:\n{fused}"))
        .to_string();
    let starts = owners_of(&fused, &outer, "this");
    assert!(
        !starts.is_empty(),
        "no function takes the outer node `{outer}` by value:\n{fused}"
    );
    for (_, body) in &starts {
        assert!(
            !body.contains("(this.up).clone()"),
            "the outer node's `up` (a resource) is copied where it is moved:\n{body}"
        );
    }

    // A destructuring `match` over an owned resource parameter.
    let branch = emit("native_probe_pipe_moves_branch.vl", PIPE_BRANCH_MAIN);
    let runs = owners_of(&branch, "Stage_", "s_");
    assert!(
        !runs.is_empty(),
        "no function takes a `Stage` by value:\n{branch}"
    );
    for (name, body) in &runs {
        assert!(
            body.contains(&format!("match {name} {{")),
            "the owned resource `{name}` is copied into its `match`:\n{body}"
        );
    }
}

/// F56's other half: a resource ENUM with a `Drop` impl was refused by
/// name until F116 (its body before the variant's payloads); it builds and
/// agrees now, as the STRUCT refused beside it has since F97.
#[test]
fn a_resource_enum_with_drop_and_its_struct_twin_build_natively() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_drop_enum.vl"), DROP_ENUM_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_drop_enum.vl"),
        Verdict::Identical,
        "a resource enum with a `Drop` impl builds natively (F116)"
    );
    std::fs::write(
        staged.join("native_probe_drop_struct.vl"),
        DROP_STRUCT_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_drop_struct.vl"),
        Verdict::Identical,
        "a resource struct with a `Drop` impl builds natively (F97)"
    );
}

const PIPE_FUSED_MAIN: &str = concat!(
    "fun main() {\n",
    "\tlet runs = Shared::new(0);\n",
    "\tlet c = Cell::new(1);\n",
    "\tlet m = c\n",
    "\t\t.derive(|x| {\n",
    "\t\t\truns.write() = runs.read() + 1;\n",
    "\t\t\tx * 2\n",
    "\t\t})\n",
    "\t\t.derive(|x| x + 1)\n",
    "\t\t.memo();\n",
    "\tprint(i\"m={m.get()} runs={runs.read()}\");\n",
    "\tc.set(5);\n",
    "\tprint(i\"m={m.get()} {m.get()} {m.get()} runs={runs.read()}\");\n",
    "}\n",
);

const PIPE_SWITCH_MAIN: &str = concat!(
    "fun main() {\n",
    "\tlet made = Shared::new(0);\n",
    "\tlet flag = Cell::new(true);\n",
    "\tlet count = Cell::new(1);\n",
    "\tlet m = flag\n",
    "\t\t.switch(|on| {\n",
    "\t\t\tmade.write() = made.read() + 1;\n",
    "\t\t\tcount.derive(|x| if on { x * 100 } else { 0 - x })\n",
    "\t\t})\n",
    "\t\t.memo();\n",
    "\tprint(i\"m={m.get()} made={made.read()}\");\n",
    "\tcount.set(2);\n",
    "\tprint(i\"m={m.get()} {m.get()} made={made.read()}\");\n",
    "\tflag.set(false);\n",
    "\tcount.set(3);\n",
    "\tprint(i\"m={m.get()} made={made.read()}\");\n",
    "}\n",
);

const PIPE_OWN_PARAMETER_MAIN: &str = concat!(
    "fun show(label: str, own x: Up<i32>) {\n",
    "\tx.start(|v| print(i\"{label}: {v}\"));\n",
    "}\n",
    "fun main() {\n",
    "\tlet c = Cell::new(1);\n",
    "\tshow(\"root\", c);\n",
    "\tshow(\"root again\", c);\n",
    "\tshow(\"pipe\", c.derive(|x| x * 10));\n",
    "\tc.set(2);\n",
    "}\n",
);

const PIPE_SEALED_TWICE_MAIN: &str = concat!(
    "fun main() {\n",
    "\tlet c = Cell::new(1);\n",
    "\tlet m = c.derive(|x| x * 2).derive(|x| x + 1).memo();\n",
    "\tc.set(5);\n",
    "\tprint(i\"{m.get()}\");\n",
    "\tlet p = c.derive(|x| x * 3);\n",
    "\tlet q = p.derive(|x| x + 1);\n",
    "\tlet n = q.memo();\n",
    "\tprint(i\"{n.get()}\");\n",
    "}\n",
);

const PIPE_BRANCH_MAIN: &str = concat!(
    "[resource]\n",
    "enum Stage {\n",
    "\tDoubled(Map<Cell<i32>, i32, i32>),\n",
    "\tPlain(Cell<i32>),\n",
    "}\n",
    "fun stage(on: bool, c: Cell<i32>): Stage {\n",
    "\tif on {\n",
    "\t\tStage::Doubled(c.derive(|x| x * 2))\n",
    "\t} else {\n",
    "\t\tStage::Plain(c)\n",
    "\t}\n",
    "}\n",
    "fun run(label: str, own s: Stage) {\n",
    "\tmatch s {\n",
    "\t\tStage::Doubled(let p) => p.start(|v| print(i\"{label} doubled {v}\")),\n",
    "\t\tStage::Plain(let c) => c.start(|v| print(i\"{label} plain {v}\")),\n",
    "\t}\n",
    "}\n",
    "fun main() {\n",
    "\tlet c = Cell::new(1);\n",
    "\tlet p = if c.get() > 0 { c.derive(|x| x + 1) } else { c.derive(|x| x - 1) };\n",
    "\tlet m = p.memo();\n",
    "\trun(\"a\", stage(true, c));\n",
    "\trun(\"b\", stage(false, c));\n",
    "\tc.set(7);\n",
    "\tprint(i\"m={m.get()}\");\n",
    "}\n",
);

const DROP_STRUCT_PROBE: &str = concat!(
    "import std::drop::Drop;\n",
    "[resource]\n",
    "struct Guard {\n",
    "\tname: str,\n",
    "}\n",
    "impl Guard with Drop {\n",
    "\tfun drop(&mut self) {\n",
    "\t\tprint(i\"closing {self.name}\");\n",
    "\t}\n",
    "}\n",
    "fun main() {\n",
    "\tlet g = Guard { name = \"a\" };\n",
    "\tprint(g.name);\n",
    "}\n",
);

const DROP_ENUM_PROBE: &str = concat!(
    "import std::drop::Drop;\n",
    "[resource]\n",
    "enum Slot {\n",
    "\tFull(str),\n",
    "\tEmpty,\n",
    "}\n",
    "impl Slot with Drop {\n",
    "\tfun drop(&mut self) {\n",
    "\t\tprint(\"closing\");\n",
    "\t}\n",
    "}\n",
    "fun main() {\n",
    "\tlet s = Slot::Full(\"a\");\n",
    "\tmatch s {\n",
    "\t\tSlot::Full(let name) => print(name),\n",
    "\t\tSlot::Empty => print(\"empty\"),\n",
    "\t}\n",
    "}\n",
);

/// F53: a closure whose BODY is erased to `dyn` — `roots.map(|r| r)` into a
/// `List<dyn Src>`, the very spelling B435's steer gives — wraps its tail
/// natively as the JS emitter pairs it. The expression-bodied closure's tail
/// was rendered without the erasure every other value position applies, and
/// rustc refused the closure (`expected Dyn<..>, found Root`). Beside it: a
/// block-bodied twin, a closure-typed binding and parameter answering `dyn`,
/// whose CALL is then a receiver (it had no recorded type, so the slot call
/// through it was refused by name), and the `Some(r)` shape that always worked.
#[test]
fn a_closure_body_erased_to_an_object_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_f53.vl"), F53_PROBE).expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_f53.vl"),
        Verdict::Identical,
        "a closure body erased to `dyn` must build and print the same on both backends"
    );
}

const F53_PROBE: &str = concat!(
    "trait Src {\n",
    "\tfun get(self): i32;\n",
    "}\n",
    "struct Root {\n",
    "\tn: i32,\n",
    "}\n",
    "impl Root with Src {\n",
    "\tfun get(self): i32 {\n",
    "\t\tself.n\n",
    "\t}\n",
    "}\n",
    "fun apply(f: |Root| dyn Src, r: Root): i32 {\n",
    "\tf(r).get()\n",
    "}\n",
    "fun main() {\n",
    "\tlet roots: List<Root> = [Root { n = 1 }, Root { n = 2 }];\n",
    "\tlet ys: List<dyn Src> = roots.map(|r| r);\n",
    "\tprint(ys[1].get());\n",
    "\tlet zs: List<dyn Src> = roots.map(|r| {\n",
    "\t\tlet doubled = Root { n = r.n * 2 };\n",
    "\t\tdoubled\n",
    "\t});\n",
    "\tprint(zs[1].get());\n",
    "\tlet erase: |Root| dyn Src = |r| r;\n",
    "\tprint(erase(Root { n = 5 }).get());\n",
    "\tprint(apply(|r| r, Root { n = 7 }));\n",
    "\tlet r = Root { n = 3 };\n",
    "\tlet o: Option<dyn Src> = Some(r);\n",
    "\tmatch o {\n",
    "\t\tSome(let s) => print(s.get()),\n",
    "\t\tNone => print(0),\n",
    "\t}\n",
    "}\n",
);

/// A142 parity (reactive-44's `Switch` node): a FIELD read off a `Shared`'s
/// read — `(followed.read().pull)()`, a node calling its current inner
/// instance's closure — builds natively. The read is an intrinsic call with no
/// recorded type of its own, so the field read had no struct to name its field
/// from and was refused by name; its type is the cell's element.
#[test]
fn a_field_read_off_a_shared_read_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_shared_field.vl"),
        SHARED_FIELD_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_shared_field.vl"),
        Verdict::Identical,
        "a field read off a `Shared` read must build and print the same on both backends"
    );
}

const SHARED_FIELD_PROBE: &str = concat!(
    "import std::shared::Shared;\n",
    "\n",
    "struct Inst<T> {\n",
    "\tpull: || T,\n",
    "\tlabel: str,\n",
    "}\n",
    "\n",
    "fun follow<T>(v: T): || T {\n",
    "\tlet followed: Shared<Inst<T>> = Shared::new(Inst<T> { pull = || v, label = \"f\" });\n",
    "\t|| (followed.read().pull)()\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet s: Shared<Inst<i32>> = Shared::new(Inst<i32> { pull = || 1, label = \"s\" });\n",
    "\tprint((s.read().pull)());\n",
    "\tprint(s.read().label);\n",
    "\tprint(follow(\"x\")());\n",
    "}\n",
);

/// F58: `on_change` through the blanket `Flow` impl, reached under a generic
/// bound `S: Source<List<X>>` whose value is a `ListCell<X>`. The blanket's
/// binder `T` grounds from the provider `impl ListCell<type E> with
/// Source<List<E>>` as `List<E>` — written in the PROVIDER's binder, which
/// the substitution never bound, so the instance was refused by name ("an
/// unbound generic type parameter (parameter 1 of struct `ListCell`)"). The
/// provider's own binder now binds from the receiver. Two shapes: a toy
/// source and std's own `ListCell` observed through a generic.
#[test]
fn a_blanket_reached_through_a_list_source_bound_builds_the_same_on_both_backends() {
    let staged = stage();
    for (program, source) in [
        ("native_probe_f58_toy.vl", F58_TOY_PROBE),
        ("native_probe_f58_list_cell.vl", F58_LIST_CELL_PROBE),
    ] {
        std::fs::write(staged.join(program), source).expect("write the probe program");
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: a blanket reached through a `Source<List<X>>` bound must build and \
             print the same on both backends"
        );
    }
}

const F58_TOY_PROBE: &str = concat!(
    "trait Src<T> {\n",
    "\tfun get(self): T;\n",
    "}\n",
    "struct LC<T> {\n",
    "\titems: List<T>,\n",
    "}\n",
    "impl LC<type T> with Src<List<T>> {\n",
    "\tfun get(self): List<T> {\n",
    "\t\tself.items\n",
    "\t}\n",
    "}\n",
    "trait Fl<T> {\n",
    "\tfun now(own self): T;\n",
    "}\n",
    "impl type S: Src<type T> with Fl<T> {\n",
    "\tfun now(own self): T {\n",
    "\t\tself.get()\n",
    "\t}\n",
    "}\n",
    "fun watch<S: Src<List<str>>>(source: S) {\n",
    "\tprint(source.now().len());\n",
    "}\n",
    "fun main() {\n",
    "\twatch(LC<str> { items = [\"a\", \"b\"] });\n",
    "}\n",
);

const F58_LIST_CELL_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::delta::ListCell;\n",
    "import std::reactive::{ Disposable, Source };\n",
    "\n",
    "fun watch<S: Source<List<str>>>(source: S) {\n",
    "\tlet watching = source.on_change(|list| print(i\"changed {list.len()}\"));\n",
    "\tsource.get();\n",
    "\twatching.dispose();\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet source: ListCell<str> = ListCell::new();\n",
    "\twatch(source);\n",
    "\tlet kept = source.on_change(|list| print(i\"kept {list.len()}\"));\n",
    "\tsource.push(\"b\");\n",
    "\tkept.dispose();\n",
    "}\n",
    "main();\n",
);

/// F59: a field read on a call whose return type is INFERRED — `fun make(..)
/// { Square { .. } }` has no written return, and neither has B460's checked
/// return — builds natively. The call's type was read off the written
/// signature alone, so `make(2).side` had no struct to name its field from.
#[test]
fn a_field_read_on_an_inferred_return_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_f59.vl"), F59_PROBE).expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_f59.vl"),
        Verdict::Identical,
        "a field read on an inferred return must build and print the same on both backends"
    );
}

const F59_PROBE: &str = concat!(
    "struct Square {\n",
    "\tside: i32,\n",
    "\tname: str,\n",
    "}\n",
    "fun make_square(side: i32) {\n",
    "\tSquare { side = side, name = \"sq\" }\n",
    "}\n",
    "fun relabel(side: i32) {\n",
    "\tlet made = make_square(side);\n",
    "\tSquare { side = made.side * 2, name = i\"{made.name}!\" }\n",
    "}\n",
    "fun main() {\n",
    "\tprint(make_square(2).side);\n",
    "\tprint(relabel(3).side);\n",
    "\tprint(relabel(3).name);\n",
    "}\n",
);

/// A142 parity: an `Option` of a CELL holding closures — an owner's lazily
/// allocated cleanup list, `Option<Shared<List<|| void>>>` — has reference
/// equality natively (a cell compares by identity, as the JS object does), so
/// the struct holding it builds. It was refused by name, and reactive-44
/// wrote S2's `OwnerCell` around the refusal.
#[test]
fn an_option_of_a_cell_of_closures_builds_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_option_cell.vl"),
        OPTION_CELL_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_option_cell.vl"),
        Verdict::Identical,
        "an `Option` of a cell of closures must build and print the same on both backends"
    );
}

const OPTION_CELL_PROBE: &str = concat!(
    "import std::shared::Shared;\n",
    "\n",
    "struct Cell {\n",
    "\tcleanups: Option<Shared<List<|| void>>>,\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet c: Shared<Cell> = Shared::new(Cell { cleanups = None });\n",
    "\tmatch c.read().cleanups {\n",
    "\t\tSome(let list) => list.write().push(|| print(\"x\")),\n",
    "\t\tNone => {\n",
    "\t\t\tc.write() = Cell { cleanups = Some(Shared::new([|| print(\"first\")])) };\n",
    "\t\t},\n",
    "\t}\n",
    "\tmatch c.read().cleanups {\n",
    "\t\tSome(let list) => list.write().push(|| print(\"second\")),\n",
    "\t\tNone => {},\n",
    "\t}\n",
    "\tmatch c.read().cleanups {\n",
    "\t\tSome(let list) => {\n",
    "\t\t\tfor f in list.read() {\n",
    "\t\t\t\tf();\n",
    "\t\t\t}\n",
    "\t\t},\n",
    "\t\tNone => {},\n",
    "\t}\n",
    "}\n",
);

/// B470's native half: a `[resource]` trait's object is MOVED into its
/// consuming members. `Flow` is declared `[resource]` (A142 R39), so a
/// `dyn Flow<i32>` is move-only and its pointer unique; a slot whose member
/// takes `own self` takes the pointer (`self: Rc<Self>`) and moves the value
/// out of it (`vilan_rt::unshare`), where it copied the pipe out from behind a
/// borrow. Two programs: the mixed-arm selector (`dyn_objects`'
/// `a142_a_mixed_arm_selector_…`), whose arms are a `Derive` pipe and a root,
/// and a `dyn Flow` handed to an `own` parameter and consumed once.
#[test]
fn a_resource_trait_object_is_moved_into_its_consuming_members_natively() {
    let staged = stage();
    for (program, source) in [
        ("native_probe_b470_selector.vl", B470_SELECTOR_PROBE),
        ("native_probe_b470_once.vl", B470_ONCE_PROBE),
    ] {
        std::fs::write(staged.join(program), source).expect("write the probe program");
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: a `dyn Flow` must build and print the same on both backends"
        );
        let emitted = vilan(&staged)
            .args(["build", "--backend", "rust", "--stdout", program])
            .output()
            .expect("build the probe");
        let source = String::from_utf8_lossy(&emitted.stdout);
        // The table's consuming slots move the value out of the pointer.
        let slots: Vec<&str> = source
            .lines()
            .filter(|line| line.contains("fn start(") || line.contains("fn on_change("))
            .filter(|line| line.trim_start().starts_with("fn "))
            .collect();
        assert!(
            !slots.is_empty()
                && slots
                    .iter()
                    .all(|line| line.contains("self: std::rc::Rc<Self>")),
            "{program}: a consuming slot must take the object's pointer:\n{}",
            slots.join("\n")
        );
        assert!(
            source.contains("vilan_rt::unshare(self)") && !source.contains("(self.clone(),"),
            "{program}: the object's value must be moved out, not copied:\n{source}"
        );
    }
    // The object handed to an `own` parameter is consumed by its one call:
    // the parameter's pointer is given over, not bumped and copied.
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_b470_once.vl",
        ])
        .output()
        .expect("build the probe");
    let source = String::from_utf8_lossy(&emitted.stdout);
    let watch = source
        .split("\nfn ")
        .find(|function| function.starts_with("watch_"))
        .unwrap_or_else(|| panic!("no `watch` in the emitted source:\n{source}"));
    assert!(
        watch.contains(").into_object()") && !watch.contains(".clone().into_object()"),
        "the `own` object must be handed over whole:\n{watch}"
    );
}

const B470_SELECTOR_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Flow, MemoCell, Signal, SignalCell, Source };\n",
    "\n",
    "fun arm(on: bool, count: SignalCell<i32>): dyn Flow<i32> {\n",
    "\tif on {\n",
    "\t\tcount.derive(|value| value * 100)\n",
    "\t} else {\n",
    "\t\tcount\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet flag = Signal::new(true);\n",
    "\tlet count = Signal::new(1);\n",
    "\tlet picked: MemoCell<i32> = flag.switch<i32, dyn Flow<i32>>(|on: bool| arm(on, count)).memo();\n",
    "\tprint(i\"{picked.get()}\");\n",
    "\tflag.set(false);\n",
    "\tcount.set(3);\n",
    "\tprint(i\"{picked.get()}\");\n",
    "}\n",
    "\n",
    "main();\n",
);

const B470_ONCE_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::{ Disposable, Flow, Signal, SignalCell, Source, Subscription };\n",
    "\n",
    "fun pick(on: bool, count: SignalCell<i32>): dyn Flow<i32> {\n",
    "\tif on {\n",
    "\t\tcount.derive(|value| value + 1)\n",
    "\t} else {\n",
    "\t\tcount\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun watch(label: str, own flow: dyn Flow<i32>): Subscription {\n",
    "\tflow.on_change(|value| print(i\"{label} {value}\"))\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet count = Signal::new(1);\n",
    "\tlet piped = pick(true, count);\n",
    "\tlet a = watch(\"piped\", piped);\n",
    "\tlet b = watch(\"root\", pick(false, count));\n",
    "\tcount.set(5);\n",
    "\ta.dispose();\n",
    "\tb.dispose();\n",
    "\tcount.set(9);\n",
    "\tprint(\"done\");\n",
    "}\n",
    "\n",
    "main();\n",
);

/// F62: a field read or written through a `Shared` view builds natively and
/// prints what node prints.
///
/// It was refused by name ("a field read of an unresolved subject"): the view
/// call records no type, so the field had no struct to be found in — which is
/// why A142's `OwnerCell` and S6's `TrackRuns` were written WHOLE. Typing the
/// call was half of it. A read through the view holds no borrow past itself
/// now (`read_with`, one borrow per spine, copying only the field), and every
/// site that takes the cell's `borrow_mut` as a place — an assignment, a
/// mutating call's receiver, a `&mut` argument — settles what it reads first,
/// so `a.write().n = a.write().n + 1` and `cell.write().items.push(cell.read()
/// .n)` meet no live borrow. The second probe is the `OwnerCell` shape written
/// field by field, the shape reactive-45 may return to.
#[test]
fn a_field_read_or_written_through_a_shared_view_is_identical_on_both_backends() {
    let staged = stage();
    for (name, program) in [
        (
            "native_probe_shared_view_fields.vl",
            include_str!("native/shared_view_fields.vl"),
        ),
        (
            "native_probe_shared_view_places.vl",
            include_str!("native/shared_view_places.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        assert_eq!(
            compare(&staged, name),
            Verdict::Identical,
            "{name}: a field through a `Shared` view must read and write the same on both backends"
        );
    }
}

/// F90: a compound write through a `Shared` view at a SUBSCRIPT — F83's
/// indexed twin. `counts.write()[0] += 1` re-read `counts.write()[0]` as
/// `(counts).borrow_mut()[i]`, a borrow held to the end of the statement, so the
/// write met it and the program died with "a cell was read while it is being
/// updated". A subscript read through either view is now a scoped borrow, its
/// index settled first. The probe: every place shape (subscript, field, tuple
/// slot, each nested under the others) with a value that reads the same cell,
/// a captured binding and a module-level one, and subscript reads sharing a
/// statement with another touch of the cell (a `&mut` loan, a push, a loop).
#[test]
fn a_compound_write_at_a_subscript_through_a_shared_view_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_shared_indexed_writes.vl"),
        include_str!("native/shared_indexed_writes.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_shared_indexed_writes.vl"),
        Verdict::Identical,
        "a compound write at a subscript through a `Shared` view must not abort natively"
    );
}

/// The emitted Rust of `file`'s `main`, from `fn main()` on — what a pin on
/// the native emission reads, apart from the std functions the crate carries.
fn emitted_main(staged: &Path, file: &str) -> String {
    let output = vilan(staged)
        .args(["build", "--backend", "rust", "--stdout", file])
        .output()
        .expect("build the probe");
    assert!(
        output.status.success(),
        "{file} must build natively:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let emitted = String::from_utf8_lossy(&output.stdout).into_owned();
    let start = emitted
        .find("fn main()")
        .expect("the emitted crate has a `main`");
    emitted[start..].to_string()
}

/// F103: a FIELD read on a BOXED binding (a `mut` local a closure captures,
/// spec §6.9) copied the WHOLE value first — `log.lines.len()` was
/// `log.get().lines.len()`, every list in `log` cloned to read one of them,
/// and std's `write_at` paid six whole-`StoreWoken` copies per `Store` write.
/// A field, a nested field, a tuple slot and a subscript (its index reading
/// the same cell) now read through the cell's scoped borrow, and so do a
/// pattern subject, a `for` iterable and a field handed on by value; the
/// program prints the same on both backends. The emission pin: the only
/// whole-value copy left in `main` is the program's own `let whole = log;`.
#[test]
fn a_field_read_on_a_boxed_binding_copies_the_field_alone_on_both_backends() {
    let staged = stage();
    let file = "native_probe_boxed_field_reads.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/boxed_field_reads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a field read on a boxed binding must read the same on both backends"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches(".get()").count(),
        1,
        "only `let whole = log;` copies the whole boxed value:\n{main}"
    );
    assert!(
        !main.contains(".clone()).clone()"),
        "a read out of a cell is not copied twice:\n{main}"
    );
}

/// F49: a `&self` METHOD CALL — any `&` argument — on a BOXED binding
/// deep-copied the whole value first: `writer.result()` was
/// `result(&writer.get())`, so std's JSON codec cloned its writer, buffer
/// included, on every encoded frame. The call takes a VIEW of the cell for
/// its own length, after its by-value arguments are evaluated — which also
/// fixes the order: `writer.measured(writer.add("c"))` printed 5 natively and
/// 6 on JS, because the copy was taken before the argument wrote the binding.
/// The probe: a `&self` call, a `&` parameter, a field and a subscript handed
/// by `&`, a reading intrinsic, an argument that writes the binding first, a
/// closure argument reading the binding under the view, one writing a field
/// the callee does not read (handed a copy, as before), and a `dyn` object.
/// The emission pin: the two whole-value copies left in `main` are that
/// writing closure's call and the object's construction.
#[test]
fn a_shared_loan_of_a_boxed_binding_reads_through_its_cell_on_both_backends() {
    let staged = stage();
    let file = "native_probe_boxed_self_calls.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/boxed_self_calls.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a `&self` call on a boxed binding must answer the same on both backends"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches(".get()").count(),
        2,
        "only the writing closure's call and the object copy the whole value:\n{main}"
    );
}

/// F102 (closure-captures.md Q3, RULED: refused at compile time, as F39 was):
/// a closure that reaches a captured binding, handed to a call that holds a
/// `&mut` view of that binding. Natively the binding is a cell (§6.9, R3), the
/// view borrows it for the whole call, and the closure's read or write met
/// the borrow: `apply(&mut n, || { n += 1; })` and `c.bump_then(poke)` (with
/// `poke` writing `c.n`) exited 1 with the runtime's reentrancy sentence
/// where the JS backend prints 11 and 102. The shape is refused by name, the
/// span the touch inside the closure — through a `let`-bound closure, an
/// alias of one, a closure the literal calls by name, and a READ as well as a
/// write. The control (`native/closure_beside_a_mut_view.vl`): closures
/// touching other bindings beside the same views build and agree.
#[test]
fn a_closure_reaching_a_binding_under_its_mut_view_is_refused_by_name() {
    let staged = stage();
    let counter = concat!(
        "struct Counter {\n\tn: i32,\n}\n\nimpl Counter {\n",
        "\tfun bump_then(&mut self, f: || void) {\n\t\tself.n += 1;\n\t\tf();\n\t\tself.n += 1;\n\t}\n\n",
        "\tfun bump_all(&mut self, hooks: &List<|| void>) {\n\t\tself.n += 1;\n\t\tfor hook in hooks {\n\t\t\thook();\n\t\t}\n\t\tself.n += 1;\n\t}\n}\n\n",
        "fun apply(x: &mut i32, f: || void) {\n\tf();\n\tx += 10;\n}\n",
    );
    for (name, body) in [
        (
            "native_probe_f102_literal.vl",
            "\tmut n = 0;\n\tapply(&mut n, || {\n\t\tn += 1;\n\t});\n\tprint(n);\n",
        ),
        (
            "native_probe_f102_receiver.vl",
            "\tmut c = Counter { n = 0 };\n\tlet poke = || {\n\t\tc.n += 100;\n\t};\n\tc.bump_then(poke);\n\tprint(c.n);\n",
        ),
        (
            "native_probe_f102_alias.vl",
            "\tmut c = Counter { n = 0 };\n\tlet poke = || {\n\t\tc.n += 100;\n\t};\n\tlet again = poke;\n\tc.bump_then(again);\n\tprint(c.n);\n",
        ),
        (
            "native_probe_f102_called.vl",
            "\tmut n = 0;\n\tlet inc = || {\n\t\tn += 1;\n\t};\n\tapply(&mut n, || inc());\n\tprint(n);\n",
        ),
        (
            "native_probe_f102_read.vl",
            "\tmut n = 0;\n\tlet reset = || {\n\t\tn = 0;\n\t};\n\treset();\n\tapply(&mut n, || print(n));\n\tprint(n);\n",
        ),
        (
            "native_probe_f102_held.vl",
            "\tmut c = Counter { n = 0 };\n\tlet hooks = [|| {\n\t\tc.n += 100;\n\t}];\n\tc.bump_all(&hooks);\n\tprint(c.n);\n",
        ),
    ] {
        std::fs::write(
            staged.join(name),
            format!("import std::io::print;\n\n{counter}\nfun main() {{\n{body}}}\n"),
        )
        .expect("write the probe");
        match compare(&staged, name) {
            Verdict::Refused(reason) => assert!(
                reason.contains("handed to a call that holds a `&mut` view"),
                "{name}: refused, and for this reason: {reason}"
            ),
            other => panic!("{name}: a closure under a `&mut` view must be refused: {other:?}"),
        }
    }
    let control = "native_probe_closure_beside_a_mut_view.vl";
    std::fs::write(
        staged.join(control),
        include_str!("native/closure_beside_a_mut_view.vl"),
    )
    .expect("write the control");
    assert_eq!(
        compare(&staged, control),
        Verdict::Identical,
        "closures touching other bindings beside a `&mut` view build and agree"
    );
}

/// F102's runtime half: a closure the static walk cannot see arrive — pushed
/// into a list after the list was built — that writes a captured binding
/// while a call holds a `&mut` view of it still stops natively, with the
/// runtime's own sentence and node's exit code. Outside the differential by
/// construction: the JS backend answers the in-progress value (102).
#[test]
fn a_closure_under_a_mut_view_the_compiler_cannot_see_stops_with_the_runtimes_sentence() {
    let staged = stage();
    let file = "native_probe_f102_runtime.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::io::print;\n\n",
            "struct Counter {\n\tn: i32,\n}\n\nimpl Counter {\n",
            "\tfun bump_all(&mut self, hooks: &List<|| void>) {\n\t\tself.n += 1;\n",
            "\t\tfor hook in hooks {\n\t\t\thook();\n\t\t}\n\t\tself.n += 1;\n\t}\n}\n\n",
            "fun main() {\n\tmut c = Counter { n = 0 };\n\tmut hooks: List<|| void> = [];\n",
            "\thooks.push(|| {\n\t\tc.n += 100;\n\t});\n\tc.bump_all(&hooks);\n\tprint(c.n);\n}\n",
        ),
    )
    .expect("write the probe");
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", file])
        .output()
        .expect("run the native backend");
    assert_eq!(
        native.status.code(),
        Some(1),
        "node's exit code for a throw"
    );
    let stderr = String::from_utf8_lossy(&native.stderr);
    assert!(
        stderr.contains("a closure touching a captured binding a call holds a view of"),
        "the runtime names the shape:\n{stderr}"
    );
    let javascript = vilan(&staged)
        .args(["run", file])
        .output()
        .expect("run the JS backend");
    assert_eq!(String::from_utf8_lossy(&javascript.stdout), "102\n");
}

/// F107 (B149's native half): a call to a function WRITTEN `async` whose
/// declared return is itself a `Task` answers the task's VALUE — the JS host
/// assimilates the handle the body returns, and B149 types the call as the
/// payload. Natively the call awaited its own future once and kept the inner
/// handle: `make() + 1` was rustc's E0369 ("cannot add `i32` to `Task<i32>`")
/// and `print(make())` was refused as a `print` of the host handle. The
/// probe: a plain handle, a generic payload, a method, the call used in place,
/// bound and printed, beside a plain `async fun` and an interleaving task
/// whose prints keep their order against the extra await.
#[test]
fn an_async_function_returning_a_task_answers_the_value_on_both_backends() {
    let staged = stage();
    let file = "native_probe_async_task_returns.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/async_task_returns.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a call to an `async fun` returning a `Task` must answer its payload natively"
    );
}

/// F104: a closure whose body only DIVERGES — `|| panic("x")`, a block
/// ending in a `panic`, a `match` whose every leg panics — did not build
/// natively: rustc typed the body `!` with the return left to inference, and
/// a `!`-returning closure is no `Rc<dyn Fn() -> ()>` (E0271; five errors on
/// 0.45.0 over this probe). The diverging closure writes its return. The
/// probe builds and holds each shape, beside a block that `ret`s early.
#[test]
fn a_closure_whose_body_diverges_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_diverging_closures.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/diverging_closures.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a closure that only panics must build natively"
    );
}

/// F105: a generic enum's variant built inside a LIST inside another
/// variant — `Tree::Node([Tree::Leaf(1)])` — was refused natively as "a
/// generic type instantiated at `any`", even under an annotation: the inner
/// constructor's `T` is grounded only through the outer one's payload, whose
/// type was resolved at its head alone (`List<Tree<T>>`, still open). The
/// probe: an annotated `let`, a struct field, a call argument, three levels
/// deep, a two-parameter enum and an `Option` around the tree, each walked.
#[test]
fn a_generic_variant_nested_in_a_variants_list_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_nested_generic_variants.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/nested_generic_variants.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a nested generic variant must build at its position's instance"
    );
}

/// F106: a `match` whose SUBJECT is a generic call returning a USER generic
/// enum — `match wrap(3) { Maybe::Just(let v) => .. }` — was refused natively
/// as "an unbound generic type parameter (parameter 1 of `wrap`)": the call
/// records the callee's declared `Maybe<T>`, and the subject's type was read
/// raw where a `let` first, or std's `Option`, built. The probe: a `match`,
/// an `is` test, a conjunction and a destructuring `let` over a free call, a
/// method, a nested call and a call inside a generic instance.
#[test]
fn a_generic_call_as_a_pattern_subject_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_generic_call_subjects.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/generic_call_subjects.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a generic call as a pattern subject must take the call's own instance"
    );
}

/// F92: a GENERIC call's own type was read UNSUBSTITUTED where the call is
/// used in place — a field read off it (`b.unwrap().v`, a trait default's
/// `Self` in `c.twice().value`) and a field read under a `?.` lift
/// (`find("hit")?.title`, whose binder had no type at all) were refused "a
/// field read of an unresolved subject". Three corpus programs had this as
/// their first wall (generic-method-return.vl, lift-chain.vl,
/// self-return.vl). The probe: a generic method, a generic free function, a
/// nested field, a trait default returning `Self`, and lifts over a plain
/// and a generic call, hit and miss.
#[test]
fn a_field_read_off_a_generic_call_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_generic_call_fields.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/generic_call_fields.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a field read off a generic call must name the call's own struct"
    );
    for program in [
        "generic-method-return.vl",
        "lift-chain.vl",
        "self-return.vl",
    ] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F92 was its first wall"
        );
    }
}

/// F108's native half: a refusal raised inside a function body in ANOTHER
/// file named no expression — its span indexed the other file's bytes and
/// the CLI rendered it against the entry: `names.push_many([])` printed one
/// bare `Error:` line, no file and no line, and a refusal inside a user module
/// was drawn over the entry's `import` line. A library body's refusal is now
/// anchored at the user's call that instantiated it, naming the body and its
/// file; a user module's is drawn in that module. (F108's solver half grounds
/// `push_many([])`, and B600 refuses the `Option::None.is_some()` that
/// replaced it at `vilan check` — "cannot infer the type of this value" at the
/// user's call — so the library-body probe now proves that the refusal comes
/// from the CHECK, at the call, before any body is instantiated.) N167: the
/// in-body note's std probe is `std::fs::with_file`, which checks clean and
/// whose body reaches a host type the native backend does not emit (`File`,
/// the handle tier): the refusal is drawn at the user's call and names the
/// body and its file. (It was `copy_dir` over `new_fs_options` until F156
/// gave that body a native twin.)
#[test]
fn a_refusal_inside_another_files_body_names_where_to_look() {
    let staged = stage();
    let file = "native_probe_n167_std_body_refusal.vl";
    std::fs::write(
        staged.join(file),
        "import std::fs::with_file;\n\nfun main() {\n\twith_file(\"a\", |file| 0);\n}\n",
    )
    .expect("write the probe");
    let checked = vilan(&staged)
        .args(["check", file])
        .output()
        .expect("check the probe");
    assert!(
        checked.status.success(),
        "the std-body probe must check clean, so the refusal is the native backend's:\n{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let output = vilan(&staged)
        .args(["build", "--backend", "rust", "--stdout", file])
        .output()
        .expect("build the probe");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "the std-body probe is refused natively"
    );
    assert!(
        stderr.contains(&format!("{file}:4:2"))
            && stderr.contains(
                "The construct is in `with_file`'s body (`fs.vl`), which this call instantiates.",
            ),
        "the refusal inside std's body is drawn at the user's call and names the body:\n{stderr}"
    );
    let file = "native_probe_f108_open_option.vl";
    std::fs::write(
        staged.join(file),
        concat!(
            "import std::io::print;\nimport std::option::Option;\n\n",
            "fun main() {\n\tlet present = Option::None.is_some();\n",
            "\tprint(present);\n}\n",
        ),
    )
    .expect("write the probe");
    let output = vilan(&staged)
        .args(["build", "--backend", "rust", "--stdout", file])
        .output()
        .expect("build the probe");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the probe is refused natively");
    assert!(
        stderr.contains(&format!("{file}:5:16")) && stderr.contains("Option::None.is_some()"),
        "the refusal is drawn at the user's call:\n{stderr}"
    );
    assert!(
        stderr.contains("cannot infer the type of this value: it is `Option<…>`")
            && stderr.contains("that `is_some` is instantiated at"),
        "B600 refuses the open instance at the check, naming the callee:\n{stderr}"
    );
    let module = staged.join("native_probe_f108_module");
    std::fs::create_dir_all(&module).expect("make the package");
    // The module's refusal is F25's, which is by design and stays: `print`
    // of a host handle (a bare closure printed natively since E293).
    std::fs::write(
        module.join("util.vl"),
        "import std::io::print;\nimport std::time::sleep;\n\nasync fun work(): i32 {\n\tsleep(1);\n\t7\n}\n\nexport async fun banner() {\n\tlet task = async work();\n\tprint(task);\n}\n",
    )
    .expect("write the module");
    std::fs::write(
        module.join("main.vl"),
        "import pkg::util::banner;\n\nasync fun main() {\n\tbanner();\n}\n",
    )
    .expect("write the entry");
    let output = vilan(&module)
        .args(["build", "--backend", "rust", "--stdout", "main.vl"])
        .output()
        .expect("build the package");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("util.vl:11:2") && stderr.contains("print(task)"),
        "a user module's refusal is drawn in that module:\n{stderr}"
    );
}

/// F99 (its first half): an `Option` whose payload is a shared VIEW —
/// `Arena::get`'s `Option<&T>` — read anywhere but as a `match` subject was
/// refused by name; `arena.get(a).unwrap_or(-1)` hands it to a generic
/// monomorphised at the POINTEE. A by-value or `&` argument that consumes it
/// where it stands reads the payload out (rule 1's copy of a view read as a
/// value). arena.vl had this as its only wall. The probe: `unwrap_or`,
/// `is_some`, `map`, a struct payload and a user function taking the option.
#[test]
fn an_option_of_a_shared_view_consumed_in_place_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_payload_view_reads.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/payload_view_reads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an `Option<&T>` consumed in place must read its payload out natively"
    );
    assert_eq!(
        compare(&staged, "arena.vl"),
        Verdict::Identical,
        "arena.vl: F99 was its first wall"
    );
}

/// B577: an `Option<&str>` whose payload views a LIST ELEMENT or a scalar
/// field (`Some(&self.items[index])`) handed the `(base, key)` pair to every
/// consumer but a capturing `match` on JS — `unwrap_or`, `map`, `+ 1`, a user
/// function taking the option — where natively F99 reads the payload out.
/// The JS emitter reads it out at the same positions now.
#[test]
fn b577_an_option_viewing_a_list_element_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_payload_view_element_reads.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/payload_view_element_reads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an `Option<&str>` over a list element must read its payload out on both backends"
    );
}

/// B578: `&` of a call's result (or a value `if`/`match`/block) handed to a
/// `&usize` or a generic `&T` at a scalar instance — the callee reads the
/// `(base, key)` pair the view machinery makes of a scalar, and JS passed the
/// bare value (`shown(&xs.len())` threw a TypeError); natively a reference
/// to a temporary. The JS emitter gives the temporary its own cell now.
#[test]
fn b578_a_view_of_a_call_result_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_views_of_call_results.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/views_of_call_results.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a view of a call result must reach a scalar `&T` as a pair on JS"
    );
}

/// B615: `&` of a SCALAR temporary handed to a CONCRETE `&i32`/`&str`/
/// `&bool`/`&f64` parameter — the item's `read(&seven())` threw a TypeError on
/// JS when filed (before B578 landed); B578's one-slot cell reaches every
/// shape here, and this pins them beside its generic `&T`.
#[test]
fn b615_a_view_of_a_scalar_temporary_at_a_concrete_parameter_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_views_of_scalar_temporaries.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/views_of_scalar_temporaries.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a view of a scalar temporary must reach a concrete view parameter as a pair on JS"
    );
}

/// A `main` that answers its EXIT CODE (`fun main(): i32`, resource_exit.vl's
/// shape) emitted its tail followed by the event loop's turn, which rustc
/// refused ("expected `;`"). It exits with the code natively now, after its
/// frame — and its teardowns — have ended, as `process.exit(main())` does.
/// The differential compares a program-chosen code (one other than 0 and 1)
/// as it compares stdout.
#[test]
fn a_main_answering_its_exit_code_exits_with_it_on_both_backends() {
    let staged = stage();
    let file = "native_probe_exit_code_main.vl";
    std::fs::write(staged.join(file), include_str!("native/exit_code_main.vl"))
        .expect("write the probe program");
    let native = vilan(&staged)
        .args(["run", "--backend", "rust", file])
        .output()
        .expect("run the native backend");
    assert_eq!(native.status.code(), Some(7), "the program's own exit code");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an exit-code `main` must answer the same code and stdout on both backends"
    );
}

/// F97: a `[resource]` type WITH a `Drop` impl was refused by name
/// ("destruction.md's teardown is a later slice"). Its `drop` is a Rust
/// `Drop` impl now, its resource fields drop after the body in reverse, and
/// a binding drops after the statement holding its last read, at the extent
/// the JS backend closes its `finally` at (regions widened and nested
/// alike). The probe prints every teardown, so the ORDER is the claim; the
/// corpus programs resource.vl and resource_exit.vl had it as their first
/// wall (resource_take.vl's next is F93's guarded leg).
#[test]
fn a_resource_with_a_drop_impl_tears_down_in_the_same_order_on_both_backends() {
    let staged = stage();
    let file = "native_probe_resource_teardown.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/resource_teardown.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a resource's teardowns must run in the same order on both backends"
    );
    for program in ["resource.vl", "resource_exit.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F97 was its first wall"
        );
    }
}

/// F95: a `for` over anything but a `List` was refused by name — a
/// `HashSet` (set.vl) and a user container's `next_mut` (for-mut-container.vl),
/// each its program's first wall. A set walks its members in insertion order,
/// and `for e in &mut c` drives `next_mut` on the container itself. The
/// probe: numbers and strings, a member re-inserted to the end, a set behind
/// a `&` parameter and one a call returns, a `jump break`, a `next_mut` loop.
#[test]
fn a_for_over_a_set_or_a_containers_next_mut_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_set_and_container_loops.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/set_and_container_loops.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a `for` over a set or a `next_mut` container must agree natively"
    );
    for program in ["set.vl", "for-mut-container.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F95 was its first wall"
        );
    }
}

/// F100: three small lowerings, each its corpus program's first wall — a
/// triple-quoted string (multiline-string.vl), the repeat literal `[value;
/// n]` (fixed-arrays.vl) and `f64::is_finite` (math.vl) — and, behind the
/// repeat, fixed-arrays.vl's other walls: a fixed array's `len()`, an array
/// pattern, a list literal a `[T; n]` position directs. The probe: a raw
/// multiline string, scalar and aggregate repeats (one evaluation, independent
/// slots), `len()` of a place and a call, a destructure, `is_finite` over a
/// finite value, an infinity and NaN; plus the three corpus programs.
#[test]
fn the_small_lowerings_are_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_small_lowerings.vl";
    std::fs::write(staged.join(file), include_str!("native/small_lowerings.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "the small lowerings must agree natively"
    );
    for program in ["multiline-string.vl", "fixed-arrays.vl", "math.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F100 was its first wall"
        );
    }
}

/// F98: a `const` value that is not plain data was refused by name — the
/// first wall of css-block.vl, preflight.vl, style-when.vl, style.vl and
/// theme.vl. The value arrives in the JS layout and the declared type reads
/// it back. The probe: a struct with a nested struct, a list, a nested tuple
/// and two options; a list of enum values with payloads; a `HashMap` and a
/// `HashSet`; a `Style` (whose CSS sidecar both runs write and report); and
/// a `const` call of a `void` function. Plus the five corpus programs.
#[test]
fn a_const_aggregate_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_const_aggregates.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/const_aggregates.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a const aggregate must read back the same natively"
    );
    for program in [
        "css-block.vl",
        "preflight.vl",
        "style-when.vl",
        "style.vl",
        "theme.vl",
    ] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F98 was its first wall"
        );
    }
}

/// F93: a GUARDED `match` leg was refused by name — the first wall of
/// match-patterns.vl and capture-clones.vl, and the last of resource_take.vl
/// (behind F97). A leg's guard is Rust's guard, and a `str`-backed variant
/// nested in a payload or a tuple is a guard over a binder (match-patterns'
/// next wall). capture-clones.vl's next wall was an operator over two numeric
/// widths, which the analyzer refuses since B579 (the program converts). The
/// probe: guarded bindings, variants and tuples, a guard on outer state, a
/// guarded wildcard, a string capture compared in a guard, the nested
/// backed variant beside a guard; plus the two programs F93 completes, and
/// capture-clones.vl, whose operator wall B579 removed.
#[test]
fn a_guarded_match_leg_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_guarded_legs.vl";
    std::fs::write(staged.join(file), include_str!("native/guarded_legs.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a guarded leg must choose the same leg natively"
    );
    for program in ["match-patterns.vl", "resource_take.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F93 was its last wall"
        );
    }
    // B579 (v0.47.0) refuses the mixed-width operator in the analyzer, which
    // was capture-clones.vl's last wall natively: the corpus program converts
    // its operand now, and runs the same on both backends.
    assert_eq!(
        compare(&staged, "capture-clones.vl"),
        Verdict::Identical,
        "capture-clones.vl: B579 took its last wall"
    );
}

/// F94: a SPREAD parameter was refused by name — the first wall of
/// spread-parameters.vl and tuple-spread.vl. It is a call convention over an
/// ordinary tuple parameter, and behind it tuple-spread.vl's walls went too:
/// a tuple literal with spread elements is the concatenation of its parts,
/// the empty pack is the unit, a one-element pack's type is `(T,)`. The
/// probe: fixed and generic packs, a leading parameter, a `mut` pack, a pack
/// handed on, a tuple argument kept whole, the empty and one-element packs,
/// spreads at every position, a nested operand, a forwarded pack. Plus
/// tuple-spread.vl; spread-parameters.vl's next wall is F101's mapped tuple.
#[test]
fn a_spread_parameter_and_a_tuple_spread_are_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_spread_packs.vl";
    std::fs::write(staged.join(file), include_str!("native/spread_packs.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a spread pack must build and agree natively"
    );
    assert_eq!(
        compare(&staged, "tuple-spread.vl"),
        Verdict::Identical,
        "tuple-spread.vl: F94 was its first wall"
    );
}

/// F101: a function over a MAPPED-TUPLE parameter was refused by name ("a
/// value of type `a mapped tuple`"), and the tuple comprehension behind it
/// too — side-effect-let.vl's first wall, and spread-parameters.vl's next
/// after F94. A mapped tuple renders as the tuple its family expands to per
/// instantiation, and a comprehension is unrolled, each slot's body emitted
/// with the binder (and the binder's own generics) at that slot's type. The
/// probe: a field read through the binder, an identity body, a template
/// wrapping each element, per-slot side effects in order, a zipped
/// comprehension, results read by slot; plus the two corpus programs.
#[test]
fn a_mapped_tuple_and_its_comprehension_are_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_mapped_tuples.vl";
    std::fs::write(staged.join(file), include_str!("native/mapped_tuples.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a mapped tuple must expand per instantiation natively"
    );
    for program in ["side-effect-let.vl", "spread-parameters.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F101 was its wall"
        );
    }
}

/// F96: a `?` lift over a USER `Lift` container and a `!` through a USER
/// `Try` impl were refused by name — the walls of expression-lift.vl and
/// try-assert.vl. A user lift calls the container's own `map`/`and_then`
/// with the continuation as a closure over the step's element (a region's
/// later receivers nested inside, so they run only when the container calls
/// on); a user `!` is `verdict(receiver)` with the bad half returned through
/// `from_bad`. The probe: one step, a continuation reading outer state, a
/// region of two receivers, one skipped by a container that never calls on
/// (the fetch count says so), a flattening body, and a `Try` impl's good and
/// bad paths; plus the two corpus programs.
#[test]
fn a_user_lift_container_and_a_user_try_are_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_user_lift_and_try.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/user_lift_and_try.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a user `Lift` and a user `Try` must agree natively"
    );
    for program in ["expression-lift.vl", "try-assert.vl"] {
        assert_eq!(
            compare(&staged, program),
            Verdict::Identical,
            "{program}: F96 was its wall"
        );
    }
}

/// F89: a pattern over an INDEXED element whose payload is not `Copy`. The
/// subject of a destructuring `match`, an `is` capture, a `?` lift and a
/// conjunction was copied for a binding and a field and MOVED for a subscript,
/// so `match names[0] { Some(let name) => .. }` over a `List<Option<str>>` was
/// rustc's E0507 and std bound the element to a `let` first (three sites in
/// `std::reactive::store`/`store_core`, removed with the fix). The probe: an
/// `Option<str>`, an enum with a `Hash` payload, a tuple, a field's and a
/// loaned parameter's element, a nested subscript, an `is` test, a
/// destructuring `let` and a `?` lift.
#[test]
fn a_pattern_over_an_indexed_element_copies_it_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_indexed_match_subjects.vl"),
        include_str!("native/indexed_match_subjects.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_indexed_match_subjects.vl"),
        Verdict::Identical,
        "a pattern over an indexed element must copy it, not move it out of the list"
    );
}

/// F85: a closure literal handed to a GENERIC callee without a written
/// return. Its position was the parameter type with only the head resolved —
/// `|T| U`, the callee's own generics — so the body had no closed return to
/// build a constructor at and `apply(4, |k| Maybe::Just(k * 10))` was refused
/// as instantiated at `any`. The position is now the parameter's type rebuilt
/// under the call's bindings. The probe: a user enum over an `i32`, a `str` and
/// a nested constructor, a list, `Option`, a generic struct literal, a generic
/// METHOD's closure, a call from a generic body, a closure answering a closure.
#[test]
fn a_closure_handed_to_a_generic_callee_builds_at_the_calls_position_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_generic_callee_closures.vl"),
        include_str!("native/generic_callee_closures.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_generic_callee_closures.vl"),
        Verdict::Identical,
        "a closure handed to a generic callee must build at the call's own position"
    );
}

/// F86: a variant constructor as a METHOD RECEIVER with a literal payload —
/// `Maybe::Just(3).and_then(big)` — was refused as instantiated at `any`; the
/// receiver is the call's first argument and takes F85's position. Behind it a
/// second cause: `nest(self): Maybe<Maybe<T>>` was refused even on a bound
/// receiver, because a nested enum's instance re-bound `T` to `Maybe<T>` (its
/// arguments were resolved at the head only). The probe: a trait method, a
/// chain, a `str`, an `f64` and a list payload, a nested constructor receiver,
/// `Option`'s own method, a generic struct literal receiver, `nest` bound.
#[test]
fn a_variant_constructor_as_a_receiver_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_variant_receivers.vl"),
        include_str!("native/variant_receivers.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_variant_receivers.vl"),
        Verdict::Identical,
        "a variant constructor as a method receiver must build at its `self` position"
    );
}

/// F88: `*{ &m }` — the spelled copy of a view a BLOCK's tail names. The
/// tail is a value position, so it was emitted as its copy and then
/// dereferenced (rustc E0614 over a scalar, E0599 over a `str` or a list);
/// F81 had taught the `if` and `match` forms. The probe: a scalar, a `str`, a
/// field, a subscript, a list copied then grown, statements before the tail,
/// nested blocks, a block whose tail is an `if`.
#[test]
fn a_deref_of_a_blocks_view_reads_the_value_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_deref_of_a_block_view.vl"),
        include_str!("native/deref_of_a_block_view.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_deref_of_a_block_view.vl"),
        Verdict::Identical,
        "a deref of a block whose tail is a view must read the value"
    );
}

/// A173 S1 / B?1: both backends read `stdin-lines.vl`'s fixture line for line
/// — `\n`, `\r\n` and a lone `\r` each end one line, a blank line is a line,
/// a non-ASCII line survives whole, a last line with no ending is still one,
/// and past the end `read_line()` stays `None` and `scan()` stays `""`.
///
/// The expected bytes are WRITTEN OUT rather than only compared across the
/// legs: a harness that dropped the fixture would hand both backends an empty
/// stdin, and two programs reading nothing agree perfectly. Under its own
/// program name, as every native test builds (N158).
#[test]
fn a173_both_backends_read_the_corpus_stdin_fixture_line_for_line() {
    let staged = stage();
    for extension in ["vl", "stdin"] {
        std::fs::copy(
            staged.join(format!("stdin-lines.{extension}")),
            staged.join(format!("native_probe_stdin_lines.{extension}")),
        )
        .expect("stage the stdin program under its own name");
    }
    let expected = concat!(
        "scan: [the first line]\n",
        "1: [ends with lf] 12\n",
        "2: [ends with crlf] 14\n",
        "3: [ends with a lone cr] 19\n",
        "4: [between two lone crs] 20\n",
        "5: [] 0\n",
        "6: [blank above] 11\n",
        "7: [] 0\n",
        "8: [wide \u{e9} \u{2713}] 8\n",
        "9: [  padded  ] 10\n",
        "10: [no ending] 9\n",
        "lines after scan: 10\n",
        "read_line past the end is None: true\n",
        "scan past the end: []\n",
    );
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, "native_probe_stdin_lines.vl");
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{backend:?}");
    }
}

/// A173 S2, terminal.md §4.4 step 2 — THE GATE: `stdin-keys.vl` reads its
/// `.stdin` fixture through `process::keys()` and both backends decode the
/// SAME bytes to the SAME keys, byte for byte: the arrows in CSI and SS3,
/// ctrl+Right's modifier parameter, Home and End in their spellings, F1, F5,
/// F12, Alt-x, Ctrl-C as a key, both Backspaces, Tab and Shift+Tab, UTF-8 of
/// three widths, a bracketed paste holding an ESC and a newline (one `Paste`),
/// an unknown sequence dropped whole, ESC ESC `q` (Escape, then Alt-q), and a
/// lone ESC at the end — `Escape` under the pipe rule (§4.3), no timeout.
///
/// The keys are WRITTEN OUT, as the line pin above writes its lines: a harness
/// that dropped the fixture would hand both backends an empty stdin, and two
/// programs reading nothing agree perfectly. Under its own program name (N158).
#[test]
fn a173_s2_both_backends_decode_the_key_fixture_to_the_same_keys() {
    let staged = stage();
    for extension in ["vl", "stdin"] {
        std::fs::copy(
            staged.join(format!("stdin-keys.{extension}")),
            staged.join(format!("native_probe_stdin_keys.{extension}")),
        )
        .expect("stage the key program under its own name");
    }
    let expected = concat!(
        "1: Key::Char(\"a\") | Press { key = Key::Char(\"a\"), ctrl = false, alt = false, shift = false }\n",
        "2: Key::Char(\"Z\") | Press { key = Key::Char(\"Z\"), ctrl = false, alt = false, shift = true }\n",
        "3: Key::Enter | Press { key = Key::Enter, ctrl = false, alt = false, shift = false }\n",
        "4: Key::Up | Press { key = Key::Up, ctrl = false, alt = false, shift = false }\n",
        "5: Key::Down | Press { key = Key::Down, ctrl = false, alt = false, shift = false }\n",
        "6: Key::Right | Press { key = Key::Right, ctrl = true, alt = false, shift = false }\n",
        "7: Key::Home | Press { key = Key::Home, ctrl = false, alt = false, shift = false }\n",
        "8: Key::Home | Press { key = Key::Home, ctrl = false, alt = false, shift = false }\n",
        "9: Key::Home | Press { key = Key::Home, ctrl = false, alt = false, shift = false }\n",
        "10: Key::End | Press { key = Key::End, ctrl = false, alt = false, shift = false }\n",
        "11: Key::End | Press { key = Key::End, ctrl = false, alt = false, shift = false }\n",
        "12: Key::F(1) | Press { key = Key::F(1), ctrl = false, alt = false, shift = false }\n",
        "13: Key::F(5) | Press { key = Key::F(5), ctrl = false, alt = false, shift = false }\n",
        "14: Key::F(12) | Press { key = Key::F(12), ctrl = false, alt = false, shift = false }\n",
        "15: Key::Alt(\"x\") | Press { key = Key::Char(\"x\"), ctrl = false, alt = true, shift = false }\n",
        "16: Key::Ctrl(\"c\") | Press { key = Key::Char(\"c\"), ctrl = true, alt = false, shift = false }\n",
        "17: Key::Backspace | Press { key = Key::Backspace, ctrl = false, alt = false, shift = false }\n",
        "18: Key::Backspace | Press { key = Key::Backspace, ctrl = false, alt = false, shift = false }\n",
        "19: Key::Tab | Press { key = Key::Tab, ctrl = false, alt = false, shift = false }\n",
        "20: Key::BackTab | Press { key = Key::Tab, ctrl = false, alt = false, shift = true }\n",
        "21: Key::Char(\"\u{e9}\") | Press { key = Key::Char(\"\u{e9}\"), ctrl = false, alt = false, shift = false }\n",
        "22: Key::Char(\"\u{2713}\") | Press { key = Key::Char(\"\u{2713}\"), ctrl = false, alt = false, shift = false }\n",
        "23: Key::Char(\"\u{1f600}\") | Press { key = Key::Char(\"\u{1f600}\"), ctrl = false, alt = false, shift = false }\n",
        "24: Key::Paste(\"pa\\u{1b}ste\\nX\") | Press { key = Key::Paste(\"pa\\u{1b}ste\\nX\"), ctrl = false, alt = false, shift = false }\n",
        "25: Key::Char(\"?\") | Press { key = Key::Char(\"?\"), ctrl = false, alt = false, shift = false }\n",
        "26: Key::Enter | Press { key = Key::Enter, ctrl = false, alt = false, shift = false }\n",
        "27: Key::Escape | Press { key = Key::Escape, ctrl = false, alt = false, shift = false }\n",
        "28: Key::Alt(\"q\") | Press { key = Key::Char(\"q\"), ctrl = false, alt = true, shift = false }\n",
        "29: Key::Escape | Press { key = Key::Escape, ctrl = false, alt = false, shift = false }\n",
        "keys: 29\n",
        "next past the end is None: true\n",
    );
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, "native_probe_stdin_keys.vl");
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{backend:?}");
    }
}

/// A173 S2, terminal.md §4.4 step 1: the std `KeyDecoder` fed bytes directly
/// (`key-decoder.vl`), one row per escape-table entry, the malformed and
/// cut-short sequences that are dropped, and the chunk splits the pipe rule
/// decides by the bytes alone — written out, and identical on both backends
/// because both run the one decoder std writes in vilan (§4.1).
#[test]
fn a173_s2_the_key_decoder_table_is_the_same_on_both_backends() {
    let staged = stage();
    std::fs::copy(
        staged.join("key-decoder.vl"),
        staged.join("native_probe_key_decoder.vl"),
    )
    .expect("stage the decoder program under its own name");
    let expected = concat!(
        "arrows CSI\n",
        "  chunk 1: Key::Up\n",
        "  chunk 1: Key::Down\n",
        "  chunk 1: Key::Right\n",
        "  chunk 1: Key::Left\n",
        "arrows SS3\n",
        "  chunk 1: Key::Up\n",
        "  chunk 1: Key::Down\n",
        "  chunk 1: Key::Right\n",
        "  chunk 1: Key::Left\n",
        "home: CSI H, SS3 H, 1~, 7~\n",
        "  chunk 1: Key::Home\n",
        "  chunk 1: Key::Home\n",
        "  chunk 1: Key::Home\n",
        "  chunk 1: Key::Home\n",
        "end: CSI F, SS3 F, 4~, 8~\n",
        "  chunk 1: Key::End\n",
        "  chunk 1: Key::End\n",
        "  chunk 1: Key::End\n",
        "  chunk 1: Key::End\n",
        "insert delete pageup pagedown\n",
        "  chunk 1: Key::Insert\n",
        "  chunk 1: Key::Delete\n",
        "  chunk 1: Key::PageUp\n",
        "  chunk 1: Key::PageDown\n",
        "F1-F4 SS3\n",
        "  chunk 1: Key::F(1)\n",
        "  chunk 1: Key::F(2)\n",
        "  chunk 1: Key::F(3)\n",
        "  chunk 1: Key::F(4)\n",
        "F1-F5 CSI ~\n",
        "  chunk 1: Key::F(1)\n",
        "  chunk 1: Key::F(2)\n",
        "  chunk 1: Key::F(3)\n",
        "  chunk 1: Key::F(4)\n",
        "  chunk 1: Key::F(5)\n",
        "F6-F12 CSI ~\n",
        "  chunk 1: Key::F(6)\n",
        "  chunk 1: Key::F(7)\n",
        "  chunk 1: Key::F(8)\n",
        "  chunk 1: Key::F(9)\n",
        "  chunk 1: Key::F(10)\n",
        "  chunk 1: Key::F(11)\n",
        "  chunk 1: Key::F(12)\n",
        "modified: ctrl+Right shift+Up alt+Left ctrl+Delete shift+F1\n",
        "  chunk 1: Key::Right +ctrl\n",
        "  chunk 1: Key::Up +shift\n",
        "  chunk 1: Key::Left +alt\n",
        "  chunk 1: Key::Delete +ctrl\n",
        "  chunk 1: Key::F(1) +shift\n",
        "Enter: cr\n",
        "  chunk 1: Key::Enter\n",
        "Enter: lf\n",
        "  chunk 1: Key::Enter\n",
        "Enter: crlf is one\n",
        "  chunk 1: Key::Enter\n",
        "Enter: cr cr is two\n",
        "  chunk 1: Key::Enter\n",
        "  chunk 1: Key::Enter\n",
        "Enter: lf cr is two\n",
        "  chunk 1: Key::Enter\n",
        "  chunk 1: Key::Enter\n",
        "Enter: lf lf is two\n",
        "  chunk 1: Key::Enter\n",
        "  chunk 1: Key::Enter\n",
        "Backspace 0x7f and 0x08, Tab, BackTab\n",
        "  chunk 1: Key::Backspace\n",
        "  chunk 1: Key::Backspace\n",
        "  chunk 1: Key::Tab\n",
        "  chunk 1: Key::BackTab +shift\n",
        "Ctrl: c d z, NUL, 0x1c\n",
        "  chunk 1: Key::Ctrl(\"c\") +ctrl\n",
        "  chunk 1: Key::Ctrl(\"d\") +ctrl\n",
        "  chunk 1: Key::Ctrl(\"z\") +ctrl\n",
        "  chunk 1: Key::Ctrl(\" \") +ctrl\n",
        "  chunk 1: Key::Ctrl(\"\\\\\") +ctrl\n",
        "Alt: x, X, Backspace, Ctrl-c, e-acute\n",
        "  chunk 1: Key::Alt(\"x\") +alt\n",
        "  chunk 1: Key::Alt(\"X\") +alt +shift\n",
        "  chunk 1: Key::Backspace +alt\n",
        "  chunk 1: Key::Ctrl(\"c\") +ctrl +alt\n",
        "  chunk 1: Key::Alt(\"\u{e9}\") +alt\n",
        "UTF-8: 2, 3 and 4 bytes\n",
        "  chunk 1: Key::Char(\"\u{e9}\")\n",
        "  chunk 1: Key::Char(\"\u{2713}\")\n",
        "  chunk 1: Key::Char(\"\u{1f600}\")\n",
        "printable ASCII\n",
        "  chunk 1: Key::Char(\" \")\n",
        "  chunk 1: Key::Char(\"~\")\n",
        "  chunk 1: Key::Char(\"0\")\n",
        "  chunk 1: Key::Char(\"9\")\n",
        "  chunk 1: Key::Char(\"A\") +shift\n",
        "  chunk 1: Key::Char(\"z\")\n",
        "lone ESC at the end\n",
        "  end: Key::Escape\n",
        "ESC ESC\n",
        "  chunk 1: Key::Escape\n",
        "  end: Key::Escape\n",
        "ESC [ at the end is Alt-[\n",
        "  end: Key::Alt(\"[\") +alt\n",
        "ESC O at the end is Alt-O\n",
        "  end: Key::Alt(\"O\") +alt +shift\n",
        "paste with ESC and line endings inside\n",
        "  chunk 1: Key::Paste(\"a\\u{1b}[Bb\\r\\nc\")\n",
        "  chunk 1: Key::Char(\"z\")\n",
        "paste never closed\n",
        "  end: Key::Paste(\"abc\")\n",
        "dropped: unknown final, private marker, unknown SS3, stray paste end\n",
        "  chunk 1: Key::Char(\"k\")\n",
        "dropped: CSI cut by a control byte\n",
        "  chunk 1: Key::Ctrl(\"g\") +ctrl\n",
        "dropped: CSI cut by the end\n",
        "dropped: stray continuation, cut scalar, 0xff\n",
        "  chunk 1: Key::Char(\"(\")\n",
        "  chunk 1: Key::Char(\"j\")\n",
        "dropped: scalar cut by the end\n",
        "ESC | [ | A: one Up, nothing early (no timeout on a pipe)\n",
        "  chunk 3: Key::Up\n",
        "ESC | x: Alt-x, the bytes decide\n",
        "  chunk 2: Key::Alt(\"x\") +alt\n",
        "cr | lf: one Enter, at the cr\n",
        "  chunk 1: Key::Enter\n",
        "4-byte scalar one byte at a time\n",
        "  chunk 4: Key::Char(\"\u{1f600}\")\n",
        "paste with its end split\n",
        "  chunk 3: Key::Paste(\"ab\")\n",
        "ESC, then silence, then [A: the timeout resolves Escape\n",
        "  chunk 2: Key::Escape\n",
        "  chunk 3: Key::Char(\"[\")\n",
        "  chunk 3: Key::Char(\"A\") +shift\n",
        "ESC [ 1 ; 5 split mid-parameters\n",
        "  chunk 3: Key::Right +ctrl\n",
    );
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, "native_probe_key_decoder.vl");
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{backend:?}");
    }
}

/// F57: every platform-bound corpus program the backend ACCEPTS prints what
/// node prints, the ones it refuses say which construct stopped them, and the
/// ones it builds today ([`PLATFORM_BOUND_REQUIRED`]) stay built. The census is
/// printed, as the corpus sweep's is: its refusals are the work list.
#[test]
fn every_platform_bound_program_is_identical_or_named() {
    let staged = stage();
    let programs = platform_bound_programs();
    let mut identical_programs: Vec<String> = Vec::new();
    let mut refused: Vec<(String, String)> = Vec::new();
    let mut broken = Vec::new();
    for program in &programs {
        match compare(&staged, program) {
            Verdict::Identical => identical_programs.push(program.clone()),
            Verdict::Refused(reason) => refused.push((program.clone(), reason)),
            Verdict::Broken(detail) => broken.push(format!("{program}: {detail}")),
        }
    }
    eprintln!(
        "platform-bound differential: {} enumerated, {} identical, {} refused by name, {} broken",
        programs.len(),
        identical_programs.len(),
        refused.len(),
        broken.len()
    );
    for (program, reason) in &refused {
        eprintln!("  refused  {program}: {reason}");
    }
    for program in &identical_programs {
        eprintln!("  identical  {program}");
    }
    assert!(
        broken.is_empty(),
        "platform-bound programs the native backend ACCEPTED and then got wrong:\n{}",
        broken.join("\n")
    );
    for required in PLATFORM_BOUND_REQUIRED {
        assert!(
            identical_programs.iter().any(|program| program == required),
            "{required} builds natively and prints node's bytes; it must stay that way"
        );
    }
    for (program, _) in PLATFORM_BOUND_OUTSIDE {
        assert!(
            corpus_dir().join(program).is_file(),
            "{program} is named outside the platform-bound differential but is not a corpus program"
        );
    }
}

/// E243: the JS `vilan run` reports the resources its build bundled on
/// STDERR, so stdout is the program's alone — it printed `Bundled  …` lines on
/// stdout ahead of the program's first line while the native run printed
/// nothing, and `estate.vl` sat outside the platform-bound differential for
/// it. The assertion reads only the word `Bundled` on each stream, never a
/// path, so it holds on Windows, where the destination prints with `\`.
#[test]
fn the_js_run_reports_its_bundled_resources_on_stderr() {
    let staged = stage();
    let run = vilan(&staged)
        .args(["run", "estate.vl"])
        .output()
        .expect("run the JS backend");
    assert!(run.status.success(), "estate.vl runs: {run:?}");
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stdout.contains("Bundled"),
        "stdout is the program's alone:\n{stdout}"
    );
    assert!(
        stderr.contains("Bundled"),
        "the build's report still says what it bundled, on stderr:\n{stderr}"
    );
}

/// F57's second defect: a `match` literal pattern takes the SUBJECT's width,
/// never the expectation around the `match` (the arms' type). It stood behind
/// `crypto.vl`'s E0382 in `std::base64::decode_url`, so the platform-bound pin
/// reaches it only through a platform; this probe holds it platform-free.
#[test]
fn a_literal_pattern_takes_its_subjects_width_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_literal_pattern_width.vl"),
        include_str!("native/literal_pattern_width.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_literal_pattern_width.vl"),
        Verdict::Identical,
        "a literal pattern over a `usize`/`u8`/`u53` subject must build and match the same"
    );
}

/// F60, R-d door (a)'s native half: a pipe that is never consumed — built as a
/// statement and dropped — builds natively and the program runs as it does on
/// JS. The pipe nodes' `[must_use]` (reactive-45) makes the drop a WARNING on
/// both backends; this pin holds the build.
///
/// The item's repro, `outer.flatten();` over a `SignalCell<SignalCell<i32>>`,
/// is not a dropped-pipe defect: KEPT (`let kept = outer.flatten();`) it is
/// refused natively the same way, because the `flatten` it selects is the
/// blanket over `Flow<Option<I: Source<U>>>`, whose bound that receiver does
/// not meet, so `I` and `U` bind to nothing. B476/B477 refuse that selection in
/// the analyzer. Every well-typed dropped pipe already built; this keeps it so.
#[test]
fn a_dropped_pipe_builds_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_dropped_pipes.vl"),
        include_str!("native/dropped_pipes.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_dropped_pipes.vl"),
        Verdict::Identical,
        "a pipe built and dropped must build and run the same on both backends"
    );
}

/// F61: an injected closure's hidden parameters take ONE order natively — the
/// contexts' declaration order, the context pass's own — at the closure literal
/// and at the closure TYPE. The type had followed the clause as written, so a
/// clause out of declaration order (`context (second, first)`) typed its slots
/// `(str, i32)` while the literal landing there took `(i32, str)`, and rustc
/// refused it; std wrote every clause in declaration order, with a comment, to
/// keep out of the way. Two contexts backwards, three rotated with a value
/// parameter ahead of them, and a struct field carrying a backwards clause.
#[test]
fn an_injected_clause_written_out_of_order_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_clause_order.vl"),
        include_str!("native/clause_order.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_clause_order.vl"),
        Verdict::Identical,
        "a `context` clause in any written order must build and thread the same values"
    );
}

/// B596: a struct literal runs its initializers in the order it WRITES them.
/// The JS array lays the struct out in declaration order, and two plain calls
/// written the other way round ran in layout order; a Rust struct literal runs
/// them as written. Two fields swapped, four rotated around a literal, a `mut`
/// read ahead of the call that writes it, and a nested generic literal.
#[test]
fn a_struct_literal_written_out_of_declaration_order_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_struct_literal_written_order.vl"),
        include_str!("native/struct_literal_written_order.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_struct_literal_written_order.vl"),
        Verdict::Identical,
        "a struct literal must run its initializers as written on both backends"
    );
}

/// B599: fill-from-use — a binding whose hole a later use states (an
/// argument at a concrete, bare-trait or bounded parameter, a receiver's
/// call, a push, a binder of the enclosing body) takes the stated type, and
/// both backends build it there: before, `vilan check` refused every one of
/// these (B580), and on JS alone the binding kept the hole.
#[test]
fn a_binding_filled_from_its_use_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_fill_from_use.vl"),
        include_str!("native/fill_from_use.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_fill_from_use.vl"),
        Verdict::Identical,
        "a binding filled from its use must build and print the same on both backends"
    );
}

/// B602: a float beside an integer, or two float types, compute through a
/// conversion (a literal takes the float's type) — the forms the refusal
/// leaves, the same answer on both backends.
#[test]
fn a_float_beside_a_converted_integer_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_float_integer_operands.vl"),
        include_str!("native/float_integer_operands.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_float_integer_operands.vl"),
        Verdict::Identical,
        "a float beside a converted integer must compute the same on both backends"
    );
}

/// B592: a list of array literals under `List<[T; n]>` — the inner literals
/// are the arrays, at a binding, a parameter, a push and a nested level.
#[test]
fn a_list_of_fixed_array_literals_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_list_of_fixed_arrays.vl"),
        include_str!("native/list_of_fixed_arrays.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_list_of_fixed_arrays.vl"),
        Verdict::Identical,
        "a list of fixed-array literals must build and print the same on both backends"
    );
}

/// B593: function items in a list are their closure type — `[double,
/// triple]` has an element type, and an element calls by index, in a loop,
/// beside a closure literal and after a push.
#[test]
fn a_list_of_function_items_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_listed_function_items.vl"),
        include_str!("native/listed_function_items.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_listed_function_items.vl"),
        Verdict::Identical,
        "a list of function items must build and call the same on both backends"
    );
}

/// B595: a blanket's static on a concrete head (`str::tag(1)` over `impl
/// type T: Leaf with Tag`) binds the blanket's binder to the head.
#[test]
fn a_blankets_static_on_a_concrete_head_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_blanket_static_heads.vl"),
        include_str!("native/blanket_static_heads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_blanket_static_heads.vl"),
        Verdict::Identical,
        "a blanket's static on a concrete head must resolve the same on both backends"
    );
}

/// F63: a closure's expression body is the value it hands back, a CONSUMING
/// position like a function body's tail, so a place read there takes rule 1's
/// copy. `id.derive(|index| cells[index])` moved a `str` out of the captured
/// `Vec` (rustc E0507), and `|| row.name` moved a field out of its capture,
/// which made the closure `FnOnce` where every closure type is a `dyn Fn`.
#[test]
fn a_closure_handing_back_an_indexed_element_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_indexed_closure_reads.vl"),
        include_str!("native/indexed_closure_reads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_indexed_closure_reads.vl"),
        Verdict::Identical,
        "a closure handing back an element or a field of a capture must copy it"
    );
}

/// F64: an `Option` of a closure as a field of a GENERIC struct builds natively
/// — stored through a cell's write view, pulled per element, read by a
/// `match` — and a `match` leg handing back a place copies it.
///
/// Two defects stood in front of the field, and neither was the field. A struct
/// literal pushed through `core.holds.write()` had no element type to close
/// `Hold<V>`'s `V` with, because the view call recorded none — refused by name
/// as "an unbound generic type parameter (parameter 1 of struct `Hold`)"; F62
/// typed the view. And a leg's body was read as a plain value, so `None =>
/// self.fallback` over a loaned `self` (E0507) and `None => before` read again
/// after the `match` (E0382) moved; a leg is a block tail's position now.
/// std's collection core (`ElementHold`) holds its closures bare to avoid this
/// shape; with `Option` fields it builds and prints node's bytes.
#[test]
fn an_optional_closure_field_of_a_generic_struct_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_option_closure_fields.vl"),
        include_str!("native/option_closure_fields.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_option_closure_fields.vl"),
        Verdict::Identical,
        "an `Option<|| V>` field of a generic struct must build and read the same"
    );
}

/// F52: a module-level `lazy let` handed to a `lazy` parameter. Natively the
/// binding is a `thread_local!` initialized at its first read — the deferral
/// `lazy` promises — and not a `Lazy` cell, so the analyzer's FORWARD (hand
/// the cell on) named a local nothing declares, and a binding reached only
/// that way was never emitted (rustc E0425). The parameter takes a thunk that
/// reads the binding: never forced, the initializer never runs; forced twice,
/// it runs once; forwarded on, it still runs once.
#[test]
fn a_lazy_module_binding_handed_to_a_lazy_parameter_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_lazy_module_forward.vl"),
        include_str!("native/lazy_module_forward.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_lazy_module_forward.vl"),
        Verdict::Identical,
        "a module `lazy let` at a `lazy` parameter must defer and initialize once"
    );
}

/// F54: a comparison answers a `bool`, so the expectation around it is never
/// its operands' — a literal in it takes its comparand's type.
/// `let two = if n > 2 { 1 } else { 2 }` over `n: u53` rendered `2` at the
/// arms' `i32` (the `if`'s value expectation reached its condition), and rustc
/// refused `u64 > i32` (E0308). `&&`/`||` beside `i16`/`f64` arms, a `bool`
/// binding, and a `while` condition inside an `i32`-valued block hold the same
/// rule.
#[test]
fn a_comparison_literal_takes_its_comparands_width_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_comparison_literal_width.vl"),
        include_str!("native/comparison_literal_width.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_comparison_literal_width.vl"),
        Verdict::Identical,
        "a comparison's literal must take its comparand's width"
    );
}

/// F55: an annotated `Option`/`Result` binding nothing reads builds natively.
/// The binding's annotation is not written (a view binding's type is its
/// pointee's, so writing every annotation would be wrong), and `Option` and
/// `Result` are Rust's own enums, whose bare path names no instance — so
/// `let ok: Result<i32, str> = Ok(10)`, never read, left `E` open (rustc
/// E0282). A written annotation over an `Option`/`Result` variant is written
/// natively now. (Writing the variant's own type arguments instead —
/// `Ok::<i32, Str>(10)` everywhere — was tried and is wrong: the arguments a
/// constructor records inside a generic instance are not reliable, and Rust's
/// inference had been covering for them.)
#[test]
fn an_unread_annotated_variant_binding_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_unread_annotated_variants.vl"),
        include_str!("native/unread_annotated_variants.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_unread_annotated_variants.vl"),
        Verdict::Identical,
        "an annotated `Option`/`Result` binding nothing reads must build"
    );
}

/// M91: a churned native `HashMap`/`HashSet` walks its live entries in the
/// order node's `Map` does — insertion order, a removed-then-re-inserted key at
/// the end, an overwritten one in place — through the compactions the native
/// map makes as its removed slots come to outnumber its live ones. The bound
/// itself (slots at most twice the live count, the storage released) is
/// `vilan-rt`'s `a_churned_map_compacts_and_keeps_insertion_order`: this suite
/// reads no clock (N116), so the 2,000 walks here are the shape, not a timing.
#[test]
fn a_churned_hash_map_walks_in_insertion_order_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_churned_map_walk.vl"),
        include_str!("native/churned_map_walk.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_churned_map_walk.vl"),
        Verdict::Identical,
        "a churned map and set must walk in insertion order on both backends"
    );
}

/// B689 / M182 (hash-map-lend.md §4.8): `HashMap::peek`/`modify`/`update`
/// and the store's keyed step that lends through them answer alike on both
/// backends — a miss reads `None`, a write through `modify` is what the next
/// read sees, `None` removes the key everywhere, `Some` under an absent key
/// goes last while a present key keeps its place, `update` makes `missing`
/// only on a miss, and a read, a write, an insert and a removal through
/// `Store<HashMap<K, V>>::at(key)` land in the map. The runtime half (the
/// value-side tombstone, `lend_mut`'s order and compaction) is `vilan-rt`'s
/// `lend_mut_writes_in_place_inserts_last_and_removes_on_none`.
#[test]
fn b689_hash_map_lends_in_place_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_hash_map_lend.vl"),
        include_str!("native/hash_map_lend.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_hash_map_lend.vl"),
        Verdict::Identical,
        "a map read and written in place must answer alike on both backends"
    );
}

/// B690: a module binding read ONLY inside a body an operator reaches — a
/// comparison through `PartialOrd`'s inherited default, `==`/`!=` and `+`
/// through the impl's own members, an operator on a bounded generic and on
/// `self` inside a trait default, a concatenation rendering a bounded operand,
/// and a module initializer whose operator reads a LATER binding. The JS
/// emitter declared none of them (the call graph held no edge at an operator)
/// and the first use threw `ReferenceError`; natively every binding is
/// emitted. `inference::traits`' `b690_*` pins hold the JS values per channel.
#[test]
fn b690_an_operator_reads_a_module_binding_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_operator_reads_a_module_binding.vl"),
        include_str!("native/operator_reads_a_module_binding.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_operator_reads_a_module_binding.vl"),
        Verdict::Identical,
        "a module binding an operator's impl reads must be declared on both backends"
    );
}

/// B691: an enum with a payload is a value at every seam — a binding, a `mut`
/// parameter, a struct literal's field, a list element, a `*view` read, a
/// return of one, a closure answering `*slot`, a scalar payload, a user enum,
/// and `to_array`'s answer. JS shared the `[index, ..data]` array at each, so a
/// write through one copy's payload showed in the other; natively each was
/// its own value. `inference::borrows`' `b691_*` pins hold the JS values per
/// seam.
#[test]
fn b691_an_enum_is_a_value_at_every_seam_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_enum_value_seams.vl"),
        include_str!("native/enum_value_seams.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_enum_value_seams.vl"),
        Verdict::Identical,
        "an enum must copy at every value seam on both backends"
    );
}

/// B748: a payload-less plain enum is a value at every seam too — a binding,
/// an assignment, a field in and out, a list element, a return, a closure
/// capture, a `mut` parameter, a `mut` capture, a destructure — written through
/// a `&mut` parameter, a `&mut self` method direct and generic, and a generic
/// `&mut T`. JS shared the `[index]` array and the whole-value write
/// (`__replace`) moved every copy; natively each was its own value.
/// `inference::borrows`' `b748_*` pins hold the JS values per seam.
#[test]
fn b748_a_payload_less_enum_is_a_value_at_every_seam_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_payload_less_enum_value_seams.vl"),
        include_str!("native/payload_less_enum_value_seams.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_payload_less_enum_value_seams.vl"),
        Verdict::Identical,
        "a payload-less enum must copy at every value seam on both backends"
    );
}

/// B695: a cut inside a surrogate pair rounds to the code point on BOTH
/// backends — `substring` at every position across `"a😀b"`, `code_at` of each
/// half, `split("")`, `replace("", ..)` — where JS answered half a pair and the
/// native substring counted characters, not UTF-16 units, so every index past
/// a non-BMP character was off by one. `index_of` is not here: the native
/// backend refuses its host binding (S1b), and its answers are code-point
/// boundaries by construction (`inference::std_surface::b695_*`).
#[test]
fn b695_a_cut_inside_a_surrogate_pair_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_surrogate_cuts.vl"),
        include_str!("native/surrogate_cuts.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_surrogate_cuts.vl"),
        Verdict::Identical,
        "a cut inside a surrogate pair must answer alike on both backends"
    );
}

/// B693 (store-assume-keeper.md §4.5): an assumed handle's fallback is kept by
/// a feed on its variant's flag and read in place on both backends — every way
/// a variant ends (the enum's own handle, `Option` → `None`, a key removed by
/// `set(None)` and by `remove`, a whole-state write, an outer variant) leaves
/// the payload as it stood, a write after the end lands nowhere, a new `Some` is
/// read live, and the keeper stands while its owner does.
#[test]
fn b693_an_assumed_handle_keeps_the_payload_at_its_end_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_assume_keeper.vl"),
        include_str!("native/store_assume_keeper.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_assume_keeper.vl"),
        Verdict::Identical,
        "an assumed handle must keep its payload alike on both backends"
    );
}

/// F65 (native-45 STOPPED it as the analyzer's; solver-b-45 fixed the record):
/// a generic function whose return is inferred, called at two instantiations,
/// emitted ONE instantiation's return type for every instance. `wrap<T>(x: T):
/// Source<T> { SignalCell::new(x) }` at `i32` and `str` emits both instances
/// returning the `str` cell, and the `i32` caller's reads meet the wrong
/// struct (rustc E0308). The same holds with no return written at all, so it
/// is not B460's opacity: `inferred_return_types` records the function's
/// return as the LAST call site's `SignalCell<str>` rather than
/// `SignalCell<T>`, and both call expressions share that one type id — so
/// nothing per call carries the instance's return for the emitter to read.
/// The record is written only under an empty substitution now — in the
/// function's own terms — so each instance substitutes its own.
#[test]
fn a_generic_inferred_return_is_per_instance_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_generic_inferred_return.vl"),
        include_str!("native/generic_inferred_return.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_generic_inferred_return.vl"),
        Verdict::Identical,
        "each instance of a generic inferred-return function returns its own type"
    );
}

/// B473: a member a supertrait declares, reached through a SUB-trait — a
/// bound, a deeper bound over a parameterized chain, a qualified call at a
/// generic and at a concrete receiver, a `for` loop's `next` — answers out of
/// the receiver's impl of the declaring trait: the override, then the default.
/// Both backends took the default over the override (`inference::traits`'
/// `b473_*` pins hold the JS values; this is the native half).
#[test]
fn a_supertrait_override_is_dispatched_through_a_subtrait_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b473.vl"), B473_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b473.vl"),
        Verdict::Identical,
        "a supertrait's override must answer through a sub-trait on both backends"
    );
}

/// B511: a qualified call to a blanket impl's member is monomorphized on both
/// backends — a struct by view and bare, a scalar, a `str`, the blanket's trait
/// default, a caller's parameter whose bound reaches the blanket, and a tuple
/// subject. JS emitted the blanket's body un-instanced (`self === other`) and the
/// native backend refused "a value of an unbound generic type parameter";
/// `inference::traits`' `b511_*` pins hold the JS values.
#[test]
fn a_qualified_call_to_a_blankets_member_is_monomorphized_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b511.vl"), B511_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b511.vl"),
        Verdict::Identical,
        "a qualified call to a blanket's member must answer as the method form does on both backends"
    );
}

/// B514: `*` over a value `if`/`match` of scalar views reads the value on both
/// backends — a scalar, a `str`, a `bool`, an `else if` chain, a bound result,
/// and an aggregate beside them. JS printed the chosen place's `(base, key)`
/// pair. (`*{ &m }`, a block tail, is held out: the native backend refuses it at
/// rustc, E0614, on 0.43.0 as well — a native find; `inference::borrows`' `b514_*`
/// pin holds the JS value.)
#[test]
fn a_dereferenced_conditional_of_scalar_views_reads_the_value_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b514.vl"), B514_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b514.vl"),
        Verdict::Identical,
        "a dereferenced conditional of scalar views must read the value on both backends"
    );
}

/// B498: a static call on an impl's NESTED binder (`N::default()` under `type R:
/// IntoFlow<type N: Default>`) is grounded when the member is reached through a
/// generic bound, on both backends. The JS emitter bound the impl's binders from
/// the receiver's shape alone and raised "internal: a call resolved to
/// `Default`'s requirement `default`"; native printed the values.
#[test]
fn a_static_call_on_a_nested_binder_reached_through_a_bound_is_grounded_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b498.vl"), B498_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b498.vl"),
        Verdict::Identical,
        "a nested binder must be grounded through a bound on both backends"
    );
}

/// B510: a trait default handing `self` to a generic over its own trait runs on
/// both backends — the observer passed on, wrapped in a closure literal, and
/// through a sub-trait's default. Both refused "Expected T, but got i32" (the
/// first implementor answered for `Self`); past that, JS raised "internal: a call
/// resolved to `Obs`'s requirement `start`".
#[test]
fn a_trait_default_passing_self_to_a_generic_over_its_trait_runs_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b510.vl"), B510_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b510.vl"),
        Verdict::Identical,
        "a trait default passing self to a generic over its trait must run on both backends"
    );
}

/// B502: a trait object binds a bound's arguments from what it carries — a
/// `dyn Shape<str>` whose type implements `Shape` twice, both objects in one
/// program, and a list of objects — on both backends. Both refused "'dyn
/// Shape<str>' does not implement trait 'Shape<i32>'" (the first impl answered
/// for the object).
#[test]
fn a_trait_object_binds_a_bounds_arguments_from_its_own_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b502.vl"), B502_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b502.vl"),
        Verdict::Identical,
        "a trait object must bind a bound's arguments from its own on both backends"
    );
}

/// B489: `SignalCell::new(None)` under a `Source<Option<i32>>` return types
/// from the annotation's arguments — natively it was refused "an unresolved
/// type". With it, opaque-returns.md's find 2 (a generic bare-trait return
/// instantiated twice, which JS's pin cannot see): already right on this base,
/// pinned so it stays so.
#[test]
fn a_bare_trait_returns_arguments_reach_the_body_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b489.vl"), B489_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b489.vl"),
        Verdict::Identical,
        "a bare-trait return's arguments must reach the body on both backends"
    );
}

/// B539: a trait-annotated binding's arguments reach its initializer
/// (`let a: Source<Option<i32>> = SignalCell::new(None)`). Natively the `None`
/// was "an unresolved type".
#[test]
fn a_trait_annotated_bindings_arguments_reach_its_initializer_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b539.vl"), B539_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b539.vl"),
        Verdict::Identical,
        "a trait-annotated binding's arguments must reach its initializer on both backends"
    );
}

/// B540: a `mut` binding grounded by a nullary variant takes its payload type
/// from its reassignment, and a method called on it before then waits for it.
/// Natively it was "instantiated at `any`".
#[test]
fn a_nullary_variant_binding_grounds_from_its_reassignment_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b540.vl"), B540_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b540.vl"),
        Verdict::Identical,
        "a nullary-variant binding must ground from its reassignment on both backends"
    );
}

/// B532: an object over a SUB-trait answers a supertrait's member from the
/// supertrait's instantiation the clause chain passes (`dyn Named<str>` over
/// `Named<T> with Shape<T>` answers `area` from `Shape<str>`). JS answered from
/// `Shape<i32>`; natively rustc refused the emitted table (E0308).
#[test]
fn an_object_over_a_subtrait_answers_from_the_supertraits_instantiation_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b532.vl"), B532_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b532.vl"),
        Verdict::Identical,
        "an object over a sub-trait must answer from the supertrait's instantiation on both backends"
    );
}

/// B467: a closure whose `&mut` is its own PARAMETER is stored in a struct
/// field and called through it on both backends — the analyzer refused it as a
/// view escape before. (`inference::borrows`' `b467_*` pin covers the other
/// depths on JS; natively a closure VALUE reached through a match capture, a
/// loop binding or a nested closure parameter does not yet carry its view
/// parameters to the call site — a native find filed from this lane.)
#[test]
fn a_closure_with_its_own_view_parameter_is_stored_in_a_field_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b467.vl"), B467_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b467.vl"),
        Verdict::Identical,
        "a closure with its own view parameter must store and run the same on both backends"
    );
}

/// R-c (B483 + B466 + B465): a value taken out of a place the binding does not
/// own is copied, on both backends. `Shared::new`/`ListCell::of`/`with_limit`
/// take their argument `own` (natively the constructor's argument was MOVED,
/// rustc E0382 at the caller's next read); `*view` of an aggregate is copied
/// where it is bound, returned or wrapped (natively a move out of a reference,
/// E0507); and a closure literal at a view position of its closure type reads
/// the element through `*c` (natively a value was passed where the type wants
/// a reference). `inference::borrows`' `b483_*`/`b466_*`/`b465_*` pins hold
/// the JS values.
#[test]
fn a_value_taken_out_of_a_place_it_does_not_own_is_copied_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_rc.vl"), RC_PROBE).expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_rc.vl"),
        Verdict::Identical,
        "a value taken out of a place it does not own must be a copy on both backends"
    );
}

/// B474: `sub` called through an `S: Source<T>` bound is `Flow`'s member (the
/// trait answers through a bound, B408's rule) — not `RemoteSource`'s
/// inherent `sub(|T|)`, which the native emitter picked by name and rustc
/// refused (E0308) — while the same `sub` on the concrete mirror is still the
/// inherent one. `inference::markdown`'s
/// `a52_the_inherent_rpc_sub_outranks_the_traits_and_still_skips_the_none` is
/// the JS half.
#[test]
fn sub_through_a_source_bound_takes_the_trait_member_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b474.vl"), B474_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b474.vl"),
        Verdict::Identical,
        "`sub` through a `Source` bound must dispatch to the trait's member on both backends"
    );
}

/// B453: a view of a tuple position writes and reads through on both
/// backends (`inference::tuples`' `b453_*` pin is the JS half; JS threw).
#[test]
fn a_view_of_a_tuple_position_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b453.vl"), B453_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b453.vl"),
        Verdict::Identical,
        "a view of a tuple position must write through on both backends"
    );
}

/// B444: a scalar view read where a value is read prints the element on both
/// backends (`inference::borrows`' `b444_*` pin is the JS half; JS printed the
/// `(base, key)` pair).
#[test]
fn a_scalar_view_read_as_a_value_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b444.vl"), B444_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b444.vl"),
        Verdict::Identical,
        "a scalar view read as a value must print the element on both backends"
    );
}

/// B464: a closure's `&mut` parameter called with `&mut <place>` — a field,
/// a local, a subscript — writes through the same on both backends (the bare
/// spelling is refused; JS threw on it).
#[test]
fn a_closure_view_parameter_takes_a_view_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b464.vl"), B464_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b464.vl"),
        Verdict::Identical,
        "a closure's view parameter must write through on both backends"
    );
}

/// B504: a view of a pattern binder — a `match` capture (concrete and
/// generic), a destructured `let`'s, a `for` element, an `is` capture — reads
/// the binder on both backends (`inference::borrows`' `b504_*` pins are the
/// JS half; JS read the value's first character, or `undefined`).
#[test]
fn a_view_of_a_pattern_binder_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b504.vl"), B504_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b504.vl"),
        Verdict::Identical,
        "a view of a pattern binder must read the binder on both backends"
    );
}

/// B506: a view of a generic place — a field typed `T`, a parameter typed
/// `T`, a view binding of one, an inline transient's capture, a `mut x: T`
/// parameter's `&mut x`, `&mut pair.left` written through, a re-borrow — is
/// the same on both backends at a scalar and an aggregate instance, and a
/// view RETURNED keeps its protocol (`*first(..)`, `*left_of(..)`).
#[test]
fn a_view_of_a_generic_place_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b506.vl"), B506_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b506.vl"),
        Verdict::Identical,
        "a view of a generic place must be decided per instance on both backends"
    );
}

/// B505: a scalar receiver at a `&self`/`&mut self` — a local, a literal, an
/// rvalue, a field, an element, a tuple position, a `bool`, a generic — and a
/// view of a scalar with no cell (`&11`, `&(a + 8)`, an immutable or closure
/// parameter) are identical on both backends; JS passed the value bare.
#[test]
fn a_scalar_receiver_and_a_cell_less_view_are_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b505.vl"), B505_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b505.vl"),
        Verdict::Identical,
        "a scalar receiver at a view self must be a view on both backends"
    );
}

/// B496: the spelled copy of a view expression assigned into a value place
/// (`out = *&a`, `out = *inner(&holder)`, `n = *&m`) copies on both backends
/// (the unspelled assignment is refused; JS aliased it).
#[test]
fn the_spelled_copy_of_a_view_expression_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_b496.vl"), B496_PROBE)
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b496.vl"),
        Verdict::Identical,
        "the spelled copy of a view expression must copy on both backends"
    );
}

/// F72: a variant constructor of an enum whose parameter is BOUNDED builds
/// natively — `enum Op<T: Hashable> { Add(T), Drop(T) }` then
/// `let op: Op<i32> = Op::Add(3)`, which was refused as "a value of type `a
/// trait object`". The constructor's site records the enum OPEN, its argument
/// the parameter's constraint id, and that id's type is the parameter's bound:
/// `any` for an unbounded `T` (read as open, so the emitter fell back to the
/// position or the payload) but `Hashable` itself for a bounded one, which the
/// emitter took for a closed argument and minted the enum over. That is why a
/// second, unbounded parameter (`MapOp<K: Hashable, V>`) built: one open
/// argument sent the whole list to the fallback. The probe covers an annotated
/// binding, the payload alone, an argument position, `Option` and list
/// nesting, a generic function at two instances, a generic impl, two bounds
/// on one parameter, and two bounded parameters. It blocked `HashSetCell`,
/// `SetOp` and `HashMapCell::keys()`.
#[test]
fn a_variant_of_an_enum_with_a_bounded_parameter_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_bounded_variant_constructors.vl"),
        include_str!("native/bounded_variant_constructors.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_bounded_variant_constructors.vl"),
        Verdict::Identical,
        "a variant of an enum whose parameter is bounded must build and print the same"
    );
}

/// F76: a bare variant of a generic USER enum — `let n: Maybe<i32> =
/// Maybe::Nothing` — builds natively; it was refused as "an unbound generic
/// type parameter (parameter 1 of enum `Maybe`)" under its own annotation. A
/// bare variant is an `Expr::Local` of the variant's declaration, and its arm
/// minted the enum at NO arguments, never asking the position — where a
/// constructor with a payload reads the site's record, then the position, then
/// the payload (`variant_arguments`), and a bare one has only the first two.
/// It takes that rule now, and a constructor's payload is a position of its
/// own (`Some(Maybe::Nothing)` under `Option<Maybe<i32>>`). `None` built all
/// along because `Option` is Rust's enum, whose path names no instance. The
/// probe covers an annotated binding, an argument, a generic function's
/// return at two instances, `ret` and a tail, a mixed list literal, an
/// assignment, a nested payload, both arms of an `if`, a field written
/// through a generic impl, and a two-parameter enum with a bound.
#[test]
fn a_bare_variant_of_a_generic_enum_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_bare_generic_variants.vl"),
        include_str!("native/bare_generic_variants.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_bare_generic_variants.vl"),
        Verdict::Identical,
        "a bare variant of a generic enum must close from its position and print the same"
    );
}

/// F66: a variant constructor INSIDE a generic body closes its enum's
/// arguments per instance. The analyzer records one type per SITE, and
/// `variant_arguments` read that record first: inside `Maybe<T>::map<U>` the
/// site of `Maybe::Just(f(x))` recorded the receiver's `Maybe<T>`, so the
/// `(str, i32)` instance minted `Maybe<(str, i32)>` for a `Maybe<i32>` value
/// and rustc refused the emission (E0308 four times on 0.43.0). The position
/// and the payload are read under the instance and come first; a record closed
/// in itself (no parameter in it) still wins, being the same in every
/// instance. The probe: a payload of the method's own parameter, a nullary
/// variant at a generic return, a two-parameter enum built swapped (two
/// instances each way), a nested payload, a binding annotated in the
/// instance's parameter, and `Option`'s constructors inside a generic body.
#[test]
fn a_variant_built_inside_a_generic_instance_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_generic_instance_variants.vl"),
        include_str!("native/generic_instance_variants.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_generic_instance_variants.vl"),
        Verdict::Identical,
        "a variant built inside a generic instance must take that instance's arguments"
    );
}

/// A closure's expression body is the closure's RETURN position (native-46's
/// find, beside F66). `closure_body` handed the body the expectation the
/// literal arrived under — the closure TYPE — so a variant constructor whose
/// site recorded an open type (`|k: i32| Maybe::Just(k + 1)`, recorded
/// `Maybe<any>`, a payload with no record of its own) had nothing to close
/// from and was refused as "a generic type instantiated at `any`". The body
/// now takes the position's return when it is closed, else the literal's
/// written one. The probe: a sum, a string literal, an interpolation and a
/// nested constructor as payloads, an `if` choosing between two constructors,
/// a written return (also handed to a generic callee), and a literal at a
/// narrow `u8` return.
#[test]
fn a_closure_body_takes_the_closures_return_as_its_position_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_closure_body_positions.vl"),
        include_str!("native/closure_body_positions.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_closure_body_positions.vl"),
        Verdict::Identical,
        "a closure body must be emitted at the closure's return position"
    );
}

/// F70: a NESTED tuple access natively. The analyzer folds `t.0.1` onto its
/// root and records the JS layout's FLAT offset, and the emitter wrote that
/// offset as a Rust tuple index — `t.0.1` over `((1, 2), 3)` read `t.1` and
/// printed `3` where node prints `2` (a wrong answer with no error whenever the
/// neighbour has the same type; rustc's E0308 otherwise), and a multi-slot
/// element was refused by name. The recorded index chain
/// (`tuple_index_paths`) is the Rust path. The probe: a same-typed
/// neighbour, a write, a compound write, a `&mut` handed on, a multi-slot read,
/// a destructure of a nested element, three levels, a `Shared` view read and
/// write, and a generic function at an instance whose parameter is a tuple.
#[test]
fn a_nested_tuple_access_reads_the_nested_element_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_nested_tuple_slots.vl"),
        include_str!("native/nested_tuple_slots.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_nested_tuple_slots.vl"),
        Verdict::Identical,
        "a nested tuple access must read the element its index chain names"
    );
}

/// F67: a LOCAL closure binding called and then read. The literal's cast
/// left its return to Rust (`as Rc<dyn Fn(i32) -> _>`), which settles it from
/// the closure's first use — too late for `make(1).name` (E0282) and wrongly
/// for `i"{f()}"` over `f = || row.name` (the unsized `str`, E0277). The cast
/// writes the return the body was rendered at, else the literal's recorded
/// one. The probe: a field read and arithmetic on a call, a `str` and an `i32`
/// return interpolated, a method on the result, a closure returning a
/// closure, a list and an `Option`.
#[test]
fn a_local_closures_result_is_read_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_local_closure_returns.vl"),
        include_str!("native/local_closure_returns.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_local_closure_returns.vl"),
        Verdict::Identical,
        "a local closure's result must be readable the same way on both backends"
    );
}

/// F69 + F77: a closure whose parameter is a VIEW, reached other than
/// through the type written for it. The analyzer records a closure type's
/// views beside the WRITTEN annotation, by id; a closure arriving through a
/// match capture, a loop binding or a closure's unannotated parameter carries
/// a type built elsewhere, with no record, so its call read `f(&mut s)` into a
/// copy and `|f| f(&cell.write())` bound `f` as `Fn(T)` against the field's
/// `Fn(&T)` (rustc E0308). The call keeps the `&`/`&mut` the source wrote
/// (B464: a closure's view parameter takes a written view), and an
/// unannotated closure parameter takes the position's written closure type.
/// The probe: `inference::borrows`' B467 pin (a nested closure's parameter, a
/// field, a match capture, a loop) and a generic lender over view closures.
#[test]
fn a_view_closure_reached_by_another_route_keeps_its_views_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_closure_view_parameters.vl"),
        include_str!("native/closure_view_parameters.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_closure_view_parameters.vl"),
        Verdict::Identical,
        "a view closure reached through a capture, a loop or a parameter must keep its views"
    );
}

/// B495: the closure type carries its parameters' MODES, so a literal with a
/// bare parameter takes the view of the position it reaches by every route —
/// an annotation re-typing a `let`, a generic identity, an `Option`/`List` of
/// view closures, a generic struct's field, a match capture, a loop binding,
/// `List::push` — and the call through each passes a view natively too. JS
/// stored the `(base, key)` pair as the value at the first two on v0.43.0,
/// refused the `Option`/`List` literal, and native passed a value to a `&mut`.
#[test]
fn a_closure_literal_takes_its_positions_parameter_modes_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_closure_parameter_modes.vl"),
        include_str!("native/closure_parameter_modes.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_closure_parameter_modes.vl"),
        Verdict::Identical,
        "a closure literal must take its position's parameter modes on both backends"
    );
}

/// B509: `match &mut place` / `&mut place is ..` bind payload captures as
/// writable views and `match &place` as readonly ones — natively through
/// Rust's binding modes, a capture handed on to a `&mut` position by reborrow
/// (`f(p0)` emitted `&mut p0` on a `&mut P` binding, rustc E0596, the first
/// time std's derive wrote its enum step in place).
#[test]
fn a_payload_view_writes_the_enum_in_place_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_payload_views.vl"),
        include_str!("native/payload_views.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_payload_views.vl"),
        Verdict::Identical,
        "a payload view must write the enum in place on both backends"
    );
}

/// B538: a tuple assignment target holding an element, a nested tuple, a
/// tuple-typed binding or a tuple-typed position assigns each place on both
/// backends (JS threw at load; natively `(p).clone()` stood in the pattern,
/// rustc E0070).
#[test]
fn a_tuple_target_of_places_assigns_each_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_tuple_assignment_targets.vl"),
        include_str!("native/tuple_assignment_targets.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_tuple_assignment_targets.vl"),
        Verdict::Identical,
        "a tuple target of places must assign each on both backends"
    );
}

/// F48 (pinned, not reproduced at the Order 46 base): a reassigned
/// closure-typed `mut` binding and a `List` of closures build — F44's counted
/// literal closed what was filed as rustc E0308 in Order 43.
#[test]
fn a_reassigned_closure_binding_and_a_list_of_closures_are_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_reassigned_closures.vl"),
        include_str!("native/reassigned_closures.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_reassigned_closures.vl"),
        Verdict::Identical,
        "a reassigned closure binding and a list of closures must build and run the same"
    );
}

/// F51 (pinned, not reproduced at the Order 46 base): a captured value
/// returned from a closure — an expression body, a `match` leg, a block tail,
/// and `KeyedSource::or`'s own shape over a generic list — copies rather than
/// moving out of the `Fn` closure (F63/F64 closed what was filed as rustc
/// E0507). The base refuses this probe only for F67's `|| row.name`.
#[test]
fn a_capture_returned_from_a_closure_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_captured_returns.vl"),
        include_str!("native/captured_returns.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_captured_returns.vl"),
        Verdict::Identical,
        "a capture handed back from a closure must be copied, not moved"
    );
}

/// F78 (pinned, not reproduced at the Order 46 base): a trait DEFAULT calling
/// an overridable hook reached through a BLANKET — `Flow`'s `on_change`/`sub`
/// as defaults over `start`, with a generic cell reaching `Flow<List<E>>` only
/// through the `Source` blanket — builds; Order 45 saw it refused as "an
/// unbound generic type parameter … of `ListCell`". (The lane also built
/// `delta-law.vl`, `list-cell.vl` and the reactive programs against a std copy
/// with those defaults written and eight pipe impls' copies removed:
/// identical.)
#[test]
fn a_default_calling_a_hook_through_a_blanket_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_default_hook_through_blanket.vl"),
        include_str!("native/default_hook_through_blanket.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_default_hook_through_blanket.vl"),
        Verdict::Identical,
        "a default calling a hook a blanket supplies must build and run the same"
    );
}

/// A152: `zip_some`'s mapped-tuple stage (start, pull and attach over every
/// input flow) and `unzip`'s split of a tuple-valued cell, at arity two and
/// three. F101 lowered the mapped tuple and its comprehension; F118 the walk
/// by position (`for key in current.keys()`, a `TupleKey` per element type),
/// the program's last wall — so the claim is the differential's own now.
#[test]
fn zip_some_and_unzip_are_identical_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_zip_some_unzip.vl"),
        include_str!("native/zip_some_unzip.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_zip_some_unzip.vl"),
        Verdict::Identical,
        "`zip_some` and `unzip` must print what node prints"
    );
}

/// F68 + B503: `print` lays a value out by ONE rule on both backends — node's
/// `console.log`, which the JS backend binds and `vilan_rt::inspect` ports.
/// Natively every container printed on one line, so a 22-element `List<str>`
/// printed one line against node's nine; and a `List<dyn T>` printed each
/// object as its `[ value, {} ]` pair on BOTH backends (B436 converted a lone
/// object only). The JS backend now maps a list of objects at the host
/// boundary, and the native `Js::js_hosted` renders the same split. The probe
/// walks node's rules (grouped columns padded by kind, the 80-column break, a
/// many-field struct, the depth cut, "... n more items", string quoting and
/// splitting, a cell, a map, a set, a tuple, a list of `Option`s) and B503's
/// shapes (a list and a nested list of objects; an object in an `Option` and in
/// a struct field, which stay pairs on both).
#[test]
fn print_lays_values_out_by_nodes_rule_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_print_layout.vl"),
        include_str!("native/print_layout.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_print_layout.vl"),
        Verdict::Identical,
        "print must lay every value out by node's console.log rule on both backends"
    );
}

/// F75: a trait DEFAULT reached through the `Flow` blanket over a generic
/// source whose `Source` argument is written in the source impl's own binder
/// — `impl W<type P> with Source<Option<P>>`, then `w.effect(..)` — builds
/// natively; it was refused as "an unbound generic type parameter (parameter
/// 1 of struct `W`)". The default's substitution binds the blanket's `T` from
/// the receiver's `Source` impl, as `Option<P>` in that PROVIDER's binder, and
/// nothing bound `P`: F58 had added the provider's binders where a MEMBER is
/// dispatched (`on_change`, `start`), not where a default is specialized
/// (`effect`, `effect_on_change`). The probe covers both, a two-parameter
/// source whose argument is in its second parameter, a list argument, and the
/// pipes (`derive(..).memo()`, `sample()`). It blocked observing std's
/// `StoreSome<P>` natively.
#[test]
fn a_default_over_a_source_written_in_its_providers_binder_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_provider_binder_defaults.vl"),
        include_str!("native/provider_binder_defaults.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_provider_binder_defaults.vl"),
        Verdict::Identical,
        "a Flow default over a source written in its provider's binder must build and run the same"
    );
}

/// F73: `set(None)` on a two-parameter struct's `Signal<Option<V>>` impl, and
/// the struct literal that builds it, are identical on both backends.
///
/// The item's own refusal ("an unbound generic type parameter (parameter 2 of
/// struct `Pair`)" at the `impl .. with Signal<Option<V>>` header) reproduces
/// on 0.42.0 and not on this order's base, where an earlier merge had closed
/// it; the probe pins it. Reproducing it found the literal beside it: a struct
/// literal's field expectation was its declared type's HEAD, resolved under the
/// instance and then dropped, so `cell = SignalCell::new(None)` met
/// `SignalCell<Option<V>>` with the struct's own `V` unbound. The instance's
/// bindings stay in force while a field's value is rendered now — in `main`
/// under an annotation, in the struct's own static at two instantiations, and
/// for a generic struct literal nested in another's field.
///
/// Inside the struct's OWN impl a literal of ANOTHER instantiation
/// (`Pair<V, K>` in `impl Pair<type K, type V>`) cannot take that rule — the
/// impl's binders are the declaration's parameters, and installing the
/// literal's bindings would retype the value's own reads. F82: the field's
/// type is MINTED with the literal's arguments written in there, so the
/// swapped literal's `held = Maybe::Nothing` closes from `Maybe<str>` and the
/// probe below is identical (it was refused by name before, and accepted here
/// only as that refusal).
#[test]
fn a_struct_literals_fields_close_their_values_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_struct_literal_field_positions.vl"),
        include_str!("native/struct_literal_field_positions.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_struct_literal_field_positions.vl"),
        Verdict::Identical,
        "a struct literal's field must close its value from the instance on both backends"
    );
    std::fs::write(
        staged.join("native_probe_swapped_literal.vl"),
        SWAPPED_LITERAL_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_swapped_literal.vl"),
        Verdict::Identical,
        "a swapped literal in its own impl must close its fields from its own arguments"
    );
}

/// F82: a struct literal of another instantiation inside the struct's own
/// impl closes EVERY field from the field's type read under the literal's
/// arguments — the emitter mints `Maybe<str>` from `held: Maybe<V>` where
/// the literal's `V` is the method's `K` (`Emitter::substituted`). The probe:
/// a nullary variant, `None`, an empty list, a cell around `None`, a tuple of
/// both parameters, a bare parameter, a field naming no parameter and a
/// closure field, swapped twice (so both instantiations build each way).
#[test]
fn a_swapped_struct_literal_closes_every_field_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_swapped_struct_literals.vl"),
        include_str!("native/swapped_struct_literals.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_swapped_struct_literals.vl"),
        Verdict::Identical,
        "a swapped struct literal must close every field from its own instantiation"
    );
}

const SWAPPED_LITERAL_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "enum Maybe<T> {\n",
    "\tNothing,\n",
    "\tJust(T),\n",
    "}\n",
    "\n",
    "struct Pair<K, V> {\n",
    "\tkey: K,\n",
    "\theld: Maybe<V>,\n",
    "}\n",
    "\n",
    "impl Pair<type K, type V> {\n",
    "\tfun swap(self, value: V): Pair<V, K> {\n",
    "\t\tPair { key = value, held = Maybe::Nothing }\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tlet pair: Pair<str, i32> = Pair { key = \"k\", held = Maybe::Just(1) };\n",
    "\tlet swapped = pair.swap(9);\n",
    "\tprint(swapped.key);\n",
    "\tprint(swapped.held is Maybe::Nothing);\n",
    "}\n",
);

/// F71: a pipe built and SEALED inside a generic body — `source.derive(|v|
/// f(v)).switch(|inner| inner).cell()` in `fun switch_to<T, U, S: Source<T>,
/// I: Source<U>>` — builds natively; it was refused as "an unbound generic
/// type parameter (parameter 3 of `switch_to`)". The sealing call is a trait
/// DEFAULT whose receiver is written in the generic body's binders
/// (`Switch<Derive<S, ..>, ..>`), and a default body ran under the trait's
/// bindings ALONE — the caller's `S` replaced away — where a function instance
/// composes onto its caller's. The probe covers the item's repro, B479's
/// unannotated selector (`inference::traits`' pin is its JS half), `memo()`
/// and `sample()` as the seal, the blanket-method spelling, and an `Option`
/// source.
#[test]
fn a_pipe_sealed_in_a_generic_body_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_generic_pipe_defaults.vl"),
        include_str!("native/generic_pipe_defaults.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_generic_pipe_defaults.vl"),
        Verdict::Identical,
        "a pipe sealed in a generic body must build and run the same on both backends"
    );
}

/// F74: an in-process `duplex_pair` program — A146's inference pin, a server
/// and a client mirroring a cell and a keyed cell, each source wrapped in a
/// generic `Counted<S>` — builds natively and prints node's bytes; it was
/// refused as "an unresolved type". The wrapper was not the cause: the program
/// reaches `std::rpc`'s `keyed_mirror_of`, and two of its bindings were typed
/// only by their written annotations. `Shared::new(|_key| {})` under
/// `Shared<|Hash| void>` — the analyzer leaves a closure parameter nothing
/// constrains untyped, so the literal takes its parameter types from the
/// closure type it is rendered into; and `Shared::new([])` under
/// `Shared<List<KeyLease>>`, whose first use reads `lease.key` off a `Vec<_>`
/// rustc had not settled (E0282) — a cell around an empty literal has its
/// binding's type written, as an empty literal always had. The second program
/// holds both shapes outside std.
#[test]
fn an_in_process_mirror_program_is_identical_on_both_backends() {
    let staged = stage();
    for (name, program) in [
        (
            "native_probe_in_process_mirrors.vl",
            include_str!("native/in_process_mirrors.vl"),
        ),
        (
            "native_probe_position_typed_bindings.vl",
            include_str!("native/position_typed_bindings.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        assert_eq!(
            compare(&staged, name),
            Verdict::Identical,
            "{name}: must build and print the same on both backends"
        );
    }
    // A146's mirror half, natively: one edge per source across the runs.
    let output = vilan(&staged)
        .args([
            "run",
            "--backend",
            "rust",
            "native_probe_in_process_mirrors.vl",
        ])
        .output()
        .expect("run the probe natively");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "list attaches=1\nkeyed cell attaches=1\nmirror attaches=1\nkeyed mirror attaches=1\n5 2 1 7 1\n",
        "one edge per source, mirrors included, natively (A146)"
    );
}

/// B519: a `[service(Client)]` declared in a module the entry IMPORTS. Its
/// generated module-level `let __mirrors_StoreClient_<method>` tables are the
/// module's bindings on both backends — natively the table was an E0425
/// ("not found in this scope") in the emitted Rust, on JS a `ReferenceError`
/// at the first stub call — and the stubs dedup per origin the same way.
#[test]
fn b519_a_service_in_an_imported_module_is_identical_on_both_backends() {
    let staged = stage();
    for (name, program) in [
        ("b519_store.vl", include_str!("native/b519_store.vl")),
        (
            "native_probe_b519_imported_service.vl",
            include_str!("native/b519_imported_service.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
    }
    assert_eq!(
        compare(&staged, "native_probe_b519_imported_service.vl"),
        Verdict::Identical,
        "a service in an imported module must build and print the same on both backends"
    );
    let output = vilan(&staged)
        .args([
            "run",
            "--backend",
            "rust",
            "native_probe_b519_imported_service.vl",
        ])
        .output()
        .expect("run the probe natively");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "same-origin:true\nsame-args:true\nother-args:false\nunleased:calls=0\ndone\n",
        "one mirror per origin, natively"
    );
}

/// F79: a `mut` pattern binder — `Some(mut p)` in a `match`, `mut (c, d) =
/// (3, 4)`, an `is` capture, a generic body's `match` — is emitted `mut`, so a
/// `&mut` of it builds (rustc E0596 before), and the matched place a program
/// reads again keeps its value.
#[test]
fn a_mut_pattern_binder_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_mut_pattern_binders.vl"),
        include_str!("native/mut_pattern_binders.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_mut_pattern_binders.vl"),
        Verdict::Identical,
        "a `mut` pattern binder must be mutable natively and print the same"
    );
}

/// F80: a `for e in &mut xs` element is a `&mut` loan natively (an `iter_mut`
/// item), so handing it on — `f(e)` to a `|&mut T|` closure in a generic body
/// or a concrete one, `bump(&mut counter)`, a field write through it — is a
/// reborrow (`&mut *e`). It was emitted `&mut e`, which rustc refused (E0596).
#[test]
fn a_for_mut_element_handed_on_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_for_mut_element_loans.vl"),
        include_str!("native/for_mut_element_loans.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_for_mut_element_loans.vl"),
        Verdict::Identical,
        "a `for` element over `&mut xs` must be handed on by reborrow and print the same"
    );
}

/// F81: `*if c { &a } else { &b }` — the spelled copy B496's refusal steers to
/// — builds natively over a list and a struct, through a `match`, and nested;
/// it was emitted as a deref of the branches' COPIES (rustc E0599/E0614). A
/// branch tail is a value position here, so each leaf is its copy already and
/// the `*` is dropped. (A SCALAR or `str` chosen this way prints the place pair
/// on JS — reported — so the probe holds aggregates.)
#[test]
fn a_deref_of_a_conditional_view_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_deref_of_a_conditional_view.vl"),
        include_str!("native/deref_of_a_conditional_view.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_deref_of_a_conditional_view.vl"),
        Verdict::Identical,
        "`*` over a conditional view must copy the chosen value on both backends"
    );
}

/// A142 S7 S1 (`proposal/store.md`): a derived struct's store builds and wakes
/// the same on both backends — a nested struct, a whole write that wakes only the
/// changed spine, a handle write committed along the spine, a write of the value
/// held, `notify`, a `[reactive(coarse)]` field, a field a handle member shadows
/// (`get`, reached as `user.field(User.get)` since B711 S2b), an `Option` field
/// through its `Some` (observed, read and patched), a generic
/// struct, and the slot census through subscribe and dispose.
#[test]
fn a142_s7_a_struct_store_builds_and_wakes_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_struct.vl"),
        include_str!("native/store_struct.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_struct.vl"),
        Verdict::Identical,
        "a struct store must build and wake the same on both backends"
    );
}

/// A149 S4: field syntax on store handles reads, writes and subscribes the same
/// on both backends — `app.address.city` is the door's call (B711 S2b:
/// `app.field(App.address).field(Address.city)`), a field named like a handle
/// internal (`root`, `path`) reads the struct's field, a `StoreSome` reads
/// through its door, and a generic struct's field is reached by its name.
#[test]
fn a149_s4_field_syntax_reads_and_writes_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_field_syntax.vl"),
        include_str!("native/store_field_syntax.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_field_syntax.vl"),
        Verdict::Identical,
        "field syntax must read and write the same on both backends"
    );
}

/// B711 S3c: the store handles' partial door, `reach`, on both backends — field
/// syntax past a variant step, a payload slot and a map entry reaches the node the
/// old steps reach (one identity, one slot, the wakes both ways, the liveness), and
/// a remote page read through the new steps puts the old steps' frames on the
/// wire, both ways, byte for byte.
#[test]
fn b711_s3c_the_partial_door_reads_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_partial.vl"),
        include_str!("native/store_partial.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_partial.vl"),
        Verdict::Identical,
        "the partial door must read, write, wake and mirror the same on both backends"
    );
}

/// B711 S4: `AnyKey<S>` on both backends — `parse` reads back every name a
/// literal writes and refuses text that names no place; the keys `typed` and
/// `maybe_typed` answer equal the literals and reach their places (natively the
/// access walks the root's shape); keys on the wire by step index through both
/// codecs, the bytes and the hostile decodes the same; stored data by name; a
/// recursive root, generic code, a `[field_syntax]` door and a store handle;
/// entries under key types the program declares (a hand-written `Hashable`,
/// an enum, an `Option`) and a position past the wire's `i32` lane
/// (`any_keys_entries.vl`); and the corpus program `any-keys.vl`.
#[test]
fn b711_s4_any_keys_read_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_any_keys.vl"),
        include_str!("native/any_keys.vl"),
    )
    .expect("write the probe program");
    std::fs::write(
        staged.join("native_probe_any_keys_entries.vl"),
        include_str!("native/any_keys_entries.vl"),
    )
    .expect("write the entries probe program");
    let programs = vec![
        "native_probe_any_keys.vl",
        "native_probe_any_keys_entries.vl",
        "any-keys.vl",
    ];
    let verdicts = legs_in_parallel("any-keys", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: `AnyKey`, its typed keys and keys on the wire must read the same on \
             both backends"
        );
    }
}

/// B711 S5: `Key::fields<S>()`, a struct's field family, on both backends —
/// each element the literal of its field (natively a literal's projections,
/// R11), field-wise equality and a debug printer written once over a family at
/// arity 0, 1, 2 and more and at generic structs' instances, tuple, closure and
/// recursive fields, the family erased against `AnyKey<S>::all()`, and family
/// keys through `&mut`, a `[field_syntax]` door and a store handle
/// (`field_family.vl`); and the corpus program `field-family.vl`.
#[test]
fn b711_s5_field_families_read_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_field_family.vl"),
        include_str!("native/field_family.vl"),
    )
    .expect("write the probe program");
    let programs = vec!["native_probe_field_family.vl", "field-family.vl"];
    let verdicts = legs_in_parallel("field-family", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: a struct's field family and generic code over it must read the same \
             on both backends"
        );
    }
}

/// B711 S2b: the store handles' `[field_syntax]` door on both backends — a
/// chain, a PATH key (one slot, one identity and the same wakes as the chain of
/// its steps), a `StoreSome` through an enum payload and through an `Option`, a
/// field a handle member shadows reached by the written call, a generic struct,
/// and a remote handle's door over a mirrored store, chained, by a path key and
/// through `assume()` (the wire path one field longer per step).
#[test]
fn b711_s2b_the_store_door_reads_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_door.vl"),
        include_str!("native/store_door.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_door.vl"),
        Verdict::Identical,
        "the store door must read, write and wake the same on both backends"
    );
}

/// A149 (store_opaque's removal): a closure-typed field, a closure payload and
/// a closure beside another payload are LEAVES with no equality on both
/// backends, diffed through `StoreLeaf`'s bare tier — every covering write
/// wakes them.
#[test]
fn a149_a_closure_leaf_wakes_on_every_covering_write_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_closure_leaves.vl"),
        include_str!("native/store_closure_leaves.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_closure_leaves.vl"),
        Verdict::Identical,
        "a closure leaf must wake the same on both backends"
    );
}

/// A158: `List::push_many` appends a list, an iterator chain and a set's
/// members in order on both backends, takes a list pushed onto itself whole,
/// and a `ListCell` records each batch as ONE splice.
#[test]
fn a158_push_many_appends_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_list_push_many.vl"),
        include_str!("native/list_push_many.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_list_push_many.vl"),
        Verdict::Identical,
        "push_many must append the same on both backends"
    );
}

/// A142 S7 S2: a derived enum's store builds and wakes the same on both
/// backends — a same-variant write patching the payload, a switch away and back,
/// a `patch` through a dead and a live variant, a multi-payload variant read and
/// patched as a tuple, `assume()` read past the variant's end, and a generic
/// enum with a scalar payload.
#[test]
fn a142_s7_an_enum_store_builds_and_wakes_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_variant.vl"),
        include_str!("native/store_variant.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_variant.vl"),
        Verdict::Identical,
        "an enum store must build and wake the same on both backends"
    );
}

/// A149 S3: collection fields as keyed and sequence nodes build and wake the
/// same on both backends — a write to one key of a map field waking that key's
/// readers and nobody else's (the wake counts), keyed slots living as long as
/// their subscriptions, a map field's flow told one op per changed key (handle
/// writes, a whole write reconciled by key, a root write), a set field's members
/// and ops, a keyed list read by key, and a list field's flow told splices with
/// an operator that maps only what arrived.
#[test]
fn a149_s3_collection_fields_build_and_wake_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_collections.vl"),
        include_str!("native/store_collections.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_collections.vl"),
        Verdict::Identical,
        "collection fields of a store must build and wake the same on both backends"
    );
}

/// A153 S1: the mirrored store's server half — the reply, the slot forwards, the
/// per-turn patch and the teardown — sends the same frames on both backends.
#[test]
fn a153_s1_a_mirrored_store_sends_the_same_frames_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_server.vl"),
        include_str!("native/store_mirror_server.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_server.vl"),
        Verdict::Identical,
        "a mirrored store's frames must be the same on both backends"
    );
}

/// A153 S2: the mirrored store's client half — mint on the first hold, the
/// replica's seed and patches, a key's slot on and off the wire, a re-mint —
/// behaves the same on both backends.
#[test]
fn a153_s2_a_store_mirror_behaves_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_client.vl"),
        include_str!("native/store_mirror_client.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_client.vl"),
        Verdict::Identical,
        "a store mirror must behave the same on both backends"
    );
}

/// A153 S2: a patch's ops land in ONE client turn on both backends — an observer
/// woken by the first op reads the second op's field already landed — and a key
/// the server does not hold is seeded `null`. (`states()` itself is
/// `b606_a_mirrored_stores_states_tell_the_same_on_both_backends`.)
#[test]
fn a153_s2_a_patch_lands_in_one_client_turn_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_turn.vl"),
        include_str!("native/store_mirror_turn.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_turn.vl"),
        Verdict::Identical,
        "a patch must land in one client turn on both backends"
    );
}

/// A153 S4: a mirrored store's reconnect — one replayed call, one re-subscribe,
/// comparing re-seeds — behaves the same on both backends.
#[test]
fn a153_s4_a_mirrored_store_reconnects_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_reconnect.vl"),
        include_str!("native/store_mirror_reconnect.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_reconnect.vl"),
        Verdict::Identical,
        "a mirrored store must reconnect the same on both backends"
    );
}

/// A168: a mirrored set — its `Wire`, a member's boundary, a parent released
/// while a member inside it is watched — behaves the same on both backends.
#[test]
fn a168_a_mirrored_set_behaves_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_set.vl"),
        include_str!("native/store_mirror_set.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_set.vl"),
        Verdict::Identical,
        "a mirrored set must behave the same on both backends"
    );
}

/// A153 S3: a mirrored list's splices and a map's and a set's key sets cross and
/// land the same on both backends.
#[test]
fn a153_s3_mirrored_collections_cross_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_collections.vl"),
        include_str!("native/store_mirror_collections.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_collections.vl"),
        Verdict::Identical,
        "mirrored collections must cross the same on both backends"
    );
}

/// A169: a released slot's `Gone` acknowledgement, and the client forgetting
/// the reader on it, behave the same on both backends.
#[test]
fn a169_an_acknowledged_unsubscribe_is_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_ack.vl"),
        include_str!("native/store_mirror_ack.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_ack.vl"),
        Verdict::Identical,
        "an acknowledged unsubscribe must be the same on both backends"
    );
}

/// B436 + B437: a trait object prints as its value, alone, and as the pair a
/// list holds; two applications of one trait over one type dispatch through
/// their own tables — identical on both backends (the JS leg printed the pair
/// and answered `Shape<str>`'s `area` from the `i32` table).
#[test]
fn a_trait_objects_print_and_its_tables_are_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_dyn_print_and_tables.vl"),
        include_str!("native/dyn_print_and_tables.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_dyn_print_and_tables.vl"),
        Verdict::Identical,
        "an object prints its value and dispatches through its own application's table"
    );
}

// ---------------------------------------------------------------------------
// debugging.md S0 (E258): `[track_caller]` and panic locations.
// ---------------------------------------------------------------------------

/// What one backend did with one run: stdout, stderr, exit code.
///
/// `stderr` is the PROGRAM's: a native run's own lines before it (N216) are
/// split off by [`split_native_stderr`].
struct Run {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

/// N216: `vilan run --backend rust` says what it is doing on standard error
/// before the program starts — the backend line, the build's progress — and
/// its last line is `Running <binary> (…)`. Everything after that line is the
/// program's. Answers `(the CLI's, the program's)`; a build that never reached
/// a binary has no `Running` line, and then all of it is answered as the
/// program's, so a failure's message stays where the pins read it.
fn split_native_stderr(stderr: &str) -> (&str, &str) {
    let mut offset = 0;
    for line in stderr.split_inclusive('\n') {
        offset += line.len();
        if line.starts_with("Running ") {
            return stderr.split_at(offset);
        }
    }
    ("", stderr)
}

/// The program's own standard error out of a `vilan run --backend rust`
/// ([`split_native_stderr`]).
fn program_stderr(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    split_native_stderr(&stderr).1.to_string()
}

fn run_on(staged: &Path, backend: Option<&str>, program: &str) -> Run {
    run_on_in(staged, backend, program, &shared_target())
}

/// [`run_on`] building into `target` ([`legs_in_parallel`]).
fn run_on_in(staged: &Path, backend: Option<&str>, program: &str, target: &Path) -> Run {
    let mut command = vilan_in(staged, target);
    command.arg("run");
    if let Some(backend) = backend {
        command.args(["--backend", backend]);
    }
    command.stdin(stdin_fixture::stdin_for(&staged.join(program)));
    let output = command.arg(program).output().expect("run vilan");
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: if backend == Some("rust") {
            program_stderr(&output)
        } else {
            String::from_utf8_lossy(&output.stderr).into_owned()
        },
        code: output.status.code(),
    }
}

/// `file:line:column` of `column_needle` on the first line of `source`
/// holding `line_needle` — the site a location names, computed from the
/// fixture rather than written down, so an edit to it moves both sides.
fn site_of(file: &str, source: &str, line_needle: &str, column_needle: &str) -> String {
    let (index, line) = source
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(line_needle))
        .unwrap_or_else(|| panic!("the fixture has no line holding {line_needle:?}"));
    let byte = line
        .find(column_needle)
        .unwrap_or_else(|| panic!("{column_needle:?} is not on the line {line:?}"));
    let column = line[..byte].chars().count() + 1;
    format!("{file}:{}:{column}", index + 1)
}

const PANIC_LOCATIONS: &str = include_str!("native/panic_locations.vl");
const PANIC_LOCATIONS_FILE: &str = "native_probe_panic_locations.vl";

/// E258 / debugging.md S0: each std panic path — `panic`, `assert`, a read, a
/// write and a `&mut` view out of bounds, `Option`'s `unwrap`/`expect`,
/// `Result`'s four, `List::remove`/`insert` — reports `panicked at
/// <file>:<line>:<column>: <message>` naming the vilan site that reached it,
/// identically on both backends (the native leg prints that line alone; node
/// prints it as the uncaught `Error`'s header). A chain of `[track_caller]`
/// functions names the outermost caller, a subscript in a tracking body names
/// its caller, and a closure inside one names its own site.
#[test]
fn s0_every_panic_path_reports_its_vilan_site_on_both_backends() {
    let staged = stage();
    let site =
        |line: &str, column: &str| site_of(PANIC_LOCATIONS_FILE, PANIC_LOCATIONS, line, column);
    let cases: Vec<(&str, String, &str)> = vec![
        ("panic", site("panic(\"boom\")", "panic"), "boom"),
        ("assert", site("\"asserted\"", "assert"), "asserted"),
        (
            "read",
            site("print(values[5])", "values[5]"),
            "index out of bounds: the length is 2 but the index is 5",
        ),
        (
            "write",
            site("values[7] = 3", "values[7]"),
            "index out of bounds: the length is 2 but the index is 7",
        ),
        (
            "view",
            site("&mut values[9]", "values[9]"),
            "index out of bounds: the length is 2 but the index is 9",
        ),
        (
            "unwrap",
            site("print(none.unwrap())", "unwrap"),
            "expected Some but got None",
        ),
        ("expect", site("none.expect(", "expect"), "expected a value"),
        (
            "result_unwrap",
            site("failed.unwrap()", "unwrap"),
            "called `unwrap` on an `Err` value",
        ),
        (
            "unwrap_err",
            site("fine.unwrap_err()", "unwrap_err"),
            "called `unwrap_err` on an `Ok` value",
        ),
        (
            "expect_err",
            site("fine.expect_err(", "expect_err"),
            "expected an error",
        ),
        (
            "remove",
            site("values.remove(4)", "remove"),
            "index out of bounds: the length is 2 but the index is 4",
        ),
        (
            "insert",
            site("values.insert(6, 1)", "insert"),
            "index out of bounds: the length is 2 but the index is 6",
        ),
        (
            "relay",
            site("relay(0)", "relay"),
            "checked wants a positive value",
        ),
        (
            "pick",
            site("pick(values, 8)", "pick"),
            "index out of bounds: the length is 2 but the index is 8",
        ),
        (
            "closure",
            site("panic(\"from the closure\")", "panic"),
            "from the closure",
        ),
    ];
    // One program per path, each under its OWN file name (N158: the legs
    // run at once, and a native binary is named by its program), so a site
    // names that file.
    let legs = legs_in_parallel("panics", cases, |(path, location, message), target| {
        let file = format!("native_probe_panic_locations_{path}.vl");
        let location = location.replacen(PANIC_LOCATIONS_FILE, &file, 1);
        let expected = format!("panicked at {location}: {message}");
        std::fs::write(
            staged.join(&file),
            PANIC_LOCATIONS.replace("\"PATH\"", &format!("{path:?}")),
        )
        .expect("write the probe program");
        let mut wrong = Vec::new();
        let native = run_on_in(&staged, Some("rust"), &file, target);
        if native.code != Some(1) || native.stderr != format!("{expected}\n") {
            wrong.push(format!(
                "{path}: native exited {:?} with stderr {:?}, expected exit 1 and {expected:?}",
                native.code, native.stderr
            ));
        }
        let javascript = run_on_in(&staged, None, &file, target);
        if javascript.code != Some(1) || !javascript.stderr.lines().any(|line| line == expected) {
            wrong.push(format!(
                "{path}: node exited {:?} with stderr {:?}, expected exit 1 and the line {expected:?}",
                javascript.code, javascript.stderr
            ));
        }
        wrong
    });
    let wrong: Vec<String> = legs.into_iter().flatten().collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// debugging.md S0: `std::debug::caller()` outside a tracking function is its
/// own site, inside one the caller's; a `Location` reads back its file, line
/// and column; and a CAUGHT panic still answers its message alone (the JS
/// `error.message`, the native payload's message) — identical on both backends.
#[test]
fn s0_caller_and_a_caught_panic_read_the_same_on_both_backends() {
    // Its OWN program name. The native binary lands at `<target>/debug/<name>`, and the
    // sibling test above built `PANIC_LOCATIONS_FILE` fifteen times with other paths until N158
    // gave each path its own name; two tests building one name at once run each other's binary
    // (the Order 47 seal: this test read the `"panic"` build's exit 1 under load).
    const CALLER_FILE: &str = "native_probe_panic_caller.vl";
    let staged = stage();
    std::fs::write(
        staged.join(CALLER_FILE),
        PANIC_LOCATIONS.replace("\"PATH\"", "\"none\""),
    )
    .expect("write the probe program");
    let javascript = run_on(&staged, None, CALLER_FILE);
    let native = run_on(&staged, Some("rust"), CALLER_FILE);
    assert_eq!(javascript.code, Some(0), "js: {}", javascript.stderr);
    assert_eq!(native.code, Some(0), "rust: {}", native.stderr);
    assert_eq!(
        javascript.stdout, native.stdout,
        "both backends print the same"
    );
    let site = |line: &str, column: &str| site_of(CALLER_FILE, PANIC_LOCATIONS, line, column);
    let own = site("let own = caller()", "caller");
    let (line, column) = {
        let mut parts = own.rsplit(':');
        let column = parts.next().unwrap().to_string();
        let line = parts.next().unwrap().to_string();
        (line, column)
    };
    let expected = format!(
        "{}\n{CALLER_FILE}\n{line}\n{column}\n{own}\nSome(\"expected Some but got None\")\n",
        site("print(here())", "here"),
    );
    assert_eq!(native.stdout, expected);
}

// ---------------------------------------------------------------------------
// E257 S8 (debugging.md §6.2): the reactive trace.
// ---------------------------------------------------------------------------

const REACTIVE_TRACE: &str = include_str!("native/reactive_trace.vl");
const REACTIVE_TRACE_FILE: &str = "native_probe_reactive_trace.vl";

/// E257 S8: `std::reactive::trace(true)` writes one line per wake to stderr —
/// the woken subscriber with where it was made, the cell that woke it with
/// where it was made, and the write's place (a `[track_caller]` location, S0)
/// — the same bytes on both backends, one pin per wake path: a write with no
/// turn (inline), a write queued in an ambient turn (`batch`), a derivation's
/// write joining the DRAINING turn (`set by`), a write after its turn settled
/// (one microtask drains it), a relay's wake (`distinct`), `update`, a cell
/// made by `Signal::new` and written through a bound, a write through a `dyn
/// Signal` with a subscriber made through a `dyn Source` (B646: the `Signal`
/// and `Flow` members are `[track_caller]` on the trait, so every one of these
/// names its place), an `effect`, a tracked `derive` and a `switch` (E345: a
/// derivation names the `.memo()`, `.distinct()`, `derive` or `.switch(..)` that
/// made it), and the trace off. Native has no host task
/// to tag a queued wake with (`console.createTask` is the JS backend's): the
/// lines are the same, only a debugger's async stack differs.
#[test]
fn e257_s8_every_wake_path_traces_the_same_on_both_backends() {
    let staged = stage();
    let made = |file: &str| {
        site_of(
            file,
            REACTIVE_TRACE,
            "let count = SignalCell::new(1)",
            "new",
        )
    };
    let site = |file: &str, line: &str, column: &str| site_of(file, REACTIVE_TRACE, line, column);
    type Expected =
        fn(&str, &dyn Fn(&str) -> String, &dyn Fn(&str, &str, &str) -> String) -> (String, String);
    let cases: Vec<(&str, Expected)> = vec![
        ("inline", |file, made, site| {
            (
                "inline 1\ninline 2\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #1 (made at {}), set at {}\n",
                    site(file, "print(i\"inline {value}\")", "sub"),
                    made(file),
                    site(file, "count.set(2)", "set")
                ),
            )
        }),
        ("turn", |file, made, site| {
            (
                "turn 1\nqueued\nturn 3\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #1 (made at {}), set at {}\n",
                    site(file, "print(i\"turn {value}\")", "sub"),
                    made(file),
                    site(file, "count.set(3)", "set")
                ),
            )
        }),
        // E345: the seal's refresh names its `.memo()`, and so does the cell
        // it writes.
        ("draining", |file, made, site| {
            let memo = site(file, "let doubled = count.derive(", "memo");
            (
                "draining 2\ndraining 8\n".to_string(),
                format!(
                    "[reactive] derivation #0 at {memo} woken by cell #1 (made at {}), set at {}\n\
                     [reactive] effect #1 at {} woken by cell #3 (made at {memo}), set by derivation #0\n",
                    made(file),
                    site(file, "batch(|| count.set(4))", "set"),
                    site(file, "print(i\"draining {value}\")", "sub"),
                ),
            )
        }),
        ("late", |file, made, site| {
            (
                "late 1\nbefore the microtask\nlate 5\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #1 (made at {}), set at {}\n",
                    site(file, "print(i\"late {value}\")", "sub"),
                    made(file),
                    site(file, "later = Some(|| count.set(5))", "set")
                ),
            )
        }),
        // E345: a stage's relay names the constructor that made the stage.
        ("relay", |file, made, site| {
            (
                "relay 1\nrelay 6\n".to_string(),
                format!(
                    "[reactive] derivation #1 at {} woken by cell #1 (made at {}), set at {}\n\
                     [reactive] effect #0 at {} woken by derivation #1\n",
                    site(file, "count.distinct().sub(", "distinct"),
                    made(file),
                    site(file, "count.set(6)", "set"),
                    site(file, "print(i\"relay {value}\")", "sub"),
                ),
            )
        }),
        // E345: a tracked dependency's edge relay names the `derive` that made
        // it; the seal's refresh, woken by it, names the `.memo()`.
        ("tracked", |file, made, site| {
            let memo = site(file, "derive(|| count.track() * 3)", "memo");
            (
                "tracked 3\ntracked 42\n".to_string(),
                format!(
                    "[reactive] derivation #1 at {} woken by cell #1 (made at {}), set at {}\n\
                     [reactive] derivation #0 at {memo} woken by derivation #1\n\
                     [reactive] effect #2 at {} woken by cell #3 (made at {memo}), set by derivation #0\n",
                    site(file, "derive(|| count.track() * 3)", "derive"),
                    made(file),
                    site(file, "count.set(14)", "set"),
                    site(file, "print(i\"tracked {value}\")", "sub"),
                ),
            )
        }),
        // E345: a `switch`'s re-selection names the `.switch(..)`.
        ("switch", |file, _, site| {
            let memo = site(file, "flag.switch(", "memo");
            (
                "switch 1\nswitch 10\n".to_string(),
                format!(
                    "[reactive] derivation #2 at {} woken by cell #3 (made at {}), set at {}\n\
                     [reactive] derivation #0 at {memo} woken by derivation #2\n\
                     [reactive] effect #3 at {} woken by cell #4 (made at {memo}), set by derivation #0\n",
                    site(file, "flag.switch(", "switch"),
                    site(file, "let flag = SignalCell::new(true)", "new"),
                    site(file, "flag.set(false)", "set"),
                    site(file, "print(i\"switch {value}\")", "sub"),
                ),
            )
        }),
        ("update", |file, made, site| {
            (
                "update 1\nupdate 2\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #1 (made at {}), set at {}\n",
                    site(file, "print(i\"update {value}\")", "sub"),
                    made(file),
                    site(file, "count.update(", "update")
                ),
            )
        }),
        ("trait", |file, _, site| {
            (
                "trait 10\ntrait 11\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #2 (made at {}), set at {}\n",
                    site(file, "print(i\"trait {value}\")", "sub"),
                    site(file, "Signal::new(10)", "new"),
                    site(file, "\tcell.set(value);", "set"),
                ),
            )
        }),
        ("object", |file, made, site| {
            (
                "object 12\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #1 (made at {}), set at {}\n",
                    site(file, "print(i\"object {value}\")", "on_change"),
                    made(file),
                    site(file, "erased.set(12)", "set"),
                ),
            )
        }),
        ("effect", |file, made, site| {
            (
                "effect 1\neffect 13\n".to_string(),
                format!(
                    "[reactive] effect #0 at {} woken by cell #1 (made at {}), set at {}\n",
                    site(file, "print(i\"effect {value}\")", "effect"),
                    made(file),
                    site(file, "count.set(13)", "set"),
                ),
            )
        }),
        ("off", |_, _, _| {
            ("off 1\noff 7\n".to_string(), String::new())
        }),
    ];
    // One program per path, each under its OWN file name (N158), so a place
    // names that file.
    let legs = legs_in_parallel("trace", cases, |(path, expected), target| {
        let file = REACTIVE_TRACE_FILE.replace(".vl", &format!("_{path}.vl"));
        std::fs::write(
            staged.join(&file),
            REACTIVE_TRACE.replace("\"PATH\"", &format!("{path:?}")),
        )
        .expect("write the probe program");
        let (stdout, stderr) = expected(&file, &made, &site);
        let mut wrong = Vec::new();
        for (backend, run) in [
            ("native", run_on_in(&staged, Some("rust"), &file, target)),
            ("node", run_on_in(&staged, None, &file, target)),
        ] {
            if run.code != Some(0) || run.stdout != stdout || run.stderr != stderr {
                wrong.push(format!(
                    "{path} on {backend}: exited {:?}\nstdout {:?}\nexpected {stdout:?}\nstderr {:?}\nexpected {stderr:?}",
                    run.code, run.stdout, run.stderr
                ));
            }
        }
        wrong
    });
    let wrong: Vec<String> = legs.into_iter().flatten().collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// B646: `[track_caller]` declared on a trait member names every call site
/// the same way on both backends — a static call, a call through a bound
/// after monomorphization, a call through a `dyn` table's slot (the native
/// object trait's method takes the `Location` parameter), a default reached
/// through the type and through the table, a `T::member()` static, a path
/// call, and a tracking caller forwarding its own location.
#[test]
fn b646_a_tracking_trait_member_names_its_call_site_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_b646_trait_track_caller.vl",
        include_str!("native/b646_trait_track_caller.vl"),
        include_str!("native/b646_trait_track_caller.stdout"),
        "",
    );
}

/// B647: a module-level `mut` binding lent where no write reaches it, a local
/// lent to a writer, the copy the refusal names, and the by-value twin — a
/// module binding handed by value to a callee that writes it is a copy, which
/// JS now takes too (it printed the callee's own push through the parameter)
/// — the same bytes on both backends (`native/b647_module_binding_copies.*`).
#[test]
fn b647_module_binding_loans_and_copies_answer_the_same_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_b647_module_binding_copies.vl",
        include_str!("native/b647_module_binding_copies.vl"),
        include_str!("native/b647_module_binding_copies.stdout"),
        "",
    );
}

/// B659, B667, B670: a literal waiting for a closure's result (method and
/// free path), a literal tail taking a `ret`'s width, a self-call in a
/// `match` leg of an unannotated function, a method on an operator's result
/// over a closure parameter — typed, and answering the same on both backends
/// (`native/solver55_inference.*`).
#[test]
fn solver55_inference_shapes_answer_the_same_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_solver55_inference.vl",
        include_str!("native/solver55_inference.vl"),
        include_str!("native/solver55_inference.stdout"),
        "",
    );
}

// ---------------------------------------------------------------------------
// debugging.md S1: `dbg(..)`.
// ---------------------------------------------------------------------------

const DBG_PRINTER: &str = include_str!("native/dbg_printer.vl");
const DBG_PRINTER_FILE: &str = "native_probe_dbg_printer.vl";

/// debugging.md S1: every `dbg` line is the same bytes on both backends, and
/// those bytes are the committed ones (`native/dbg_printer.stderr`): each
/// shape in vilan's literal syntax, the call forms (several arguments, none,
/// one wrapping an expression, a generic `T` per instantiation, a statement
/// reading a resource in place and an expression moving it), the 80-column
/// break with trailing commas, the 100-entry cut and a closure by its type —
/// on stderr, with the program's own output on stdout untouched.
#[test]
fn s1_dbg_writes_the_same_bytes_on_both_backends() {
    let staged = stage();
    std::fs::write(staged.join(DBG_PRINTER_FILE), DBG_PRINTER).expect("write the probe program");
    let expected_stderr = include_str!("native/dbg_printer.stderr");
    let expected_stdout = include_str!("native/dbg_printer.stdout");
    let javascript = run_on(&staged, None, DBG_PRINTER_FILE);
    let native = run_on(&staged, Some("rust"), DBG_PRINTER_FILE);
    assert_eq!(javascript.code, Some(0), "js: {}", javascript.stderr);
    assert_eq!(native.code, Some(0), "rust: {}", native.stderr);
    assert_eq!(javascript.stderr, expected_stderr, "the JS leg's dbg lines");
    assert_eq!(native.stderr, expected_stderr, "the native leg's dbg lines");
    assert_eq!(javascript.stdout, expected_stdout);
    assert_eq!(native.stdout, expected_stdout);
}

/// B569 S3: `dbg` prints a labelled tuple as its literal — nested, in a
/// list, on one line or broken at 80 columns — and a tuple reached through a
/// generic's substitution erased (label sets share one instance); by-name
/// patterns in a `let`, a `match` and a `for` bind the same slots. The same
/// bytes on both backends, and the committed ones (`native/dbg_labels.*`).
#[test]
fn b569_labels_print_and_destructure_the_same_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b569_dbg_labels.vl";
    std::fs::write(staged.join(file), include_str!("native/dbg_labels.vl"))
        .expect("write the probe program");
    let expected_stderr = include_str!("native/dbg_labels.stderr");
    let expected_stdout = include_str!("native/dbg_labels.stdout");
    let javascript = run_on(&staged, None, file);
    let native = run_on(&staged, Some("rust"), file);
    assert_eq!(javascript.code, Some(0), "js: {}", javascript.stderr);
    assert_eq!(native.code, Some(0), "rust: {}", native.stderr);
    assert_eq!(javascript.stderr, expected_stderr, "the JS leg's dbg lines");
    assert_eq!(native.stderr, expected_stderr, "the native leg's dbg lines");
    assert_eq!(javascript.stdout, expected_stdout);
    assert_eq!(native.stdout, expected_stdout);
}

/// debugging.md S1b: std's handles print as themselves, the same bytes on
/// both backends (`native/dbg_handles.stderr`): a `HashMap` and a `HashSet`
/// by their members in insertion order, a `Shared` and a `SignalCell` by their
/// value (the cell read without tracking), a pipe by its type alone (sampling
/// it would run it), and a `Shared` cycle cut at `<cycle>`.
#[test]
fn s1b_std_handles_print_as_themselves_on_both_backends() {
    let staged = stage();
    let file = "native_probe_dbg_handles.vl";
    std::fs::write(staged.join(file), include_str!("native/dbg_handles.vl"))
        .expect("write the probe program");
    let expected = include_str!("native/dbg_handles.stderr");
    let javascript = run_on(&staged, None, file);
    let native = run_on(&staged, Some("rust"), file);
    assert_eq!(javascript.code, Some(0), "js: {}", javascript.stderr);
    assert_eq!(native.code, Some(0), "rust: {}", native.stderr);
    assert_eq!(javascript.stderr, expected, "the JS leg's dbg lines");
    assert_eq!(native.stderr, expected, "the native leg's dbg lines");
}

/// debugging.md S4 (E260): `Debug` over a list, an option and a result, a
/// derived struct holding them, and a float's `.0` render the same on both
/// backends.
#[test]
fn s4_debug_over_containers_is_identical_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_debug_containers.vl"),
        concat!(
            "import std::debug::Debug;\n",
            "\n",
            "[derive(Debug)]\n",
            "struct Bag { items: List<i32>, maybe: Option<f64> }\n",
            "\n",
            "fun show<T: Debug>(value: T): str {\n",
            "\tvalue.debug()\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tprint(Bag { items = [1, 2], maybe = Some(3.0) }.debug());\n",
            "\tprint(show([Some([2.5])]));\n",
            "\tlet failed: Result<i32, str> = Err(\"no\");\n",
            "\tprint(show(failed));\n",
            "\tprint(3.0.debug());\n",
            "\tprint((0.0 * -1.0).debug());\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_debug_containers.vl"),
        Verdict::Identical,
        "Debug over containers must render the same on both backends"
    );
}

/// Runs `source` as `file` (its OWN program name: the shared target keys a
/// native binary by it) on both backends and holds each leg's streams to the
/// expected bytes — `dbg`'s lines on stderr, the program's own on stdout.
#[track_caller]
fn assert_dbg_lines_on_both_backends(file: &str, source: &str, stdout: &str, stderr: &str) {
    let staged = stage();
    std::fs::write(staged.join(file), source).expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stderr, stderr, "{backend:?}: the dbg lines");
        assert_eq!(run.stdout, stdout, "{backend:?}: the program's output");
    }
}

/// E275: a written `Debug` impl decides how `dbg` prints its type (at the top,
/// in a list, in an option, as a field, through a generic `T`; a generic impl
/// whose bound misses leaves the structure), the derive spells variants
/// qualified and agrees with `dbg`, and `dbg` still lays a derived value out —
/// the same bytes on both backends (`native/dbg_debug_impls.*`).
#[test]
fn e275_written_and_derived_debug_print_the_same_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_dbg_debug_impls.vl",
        include_str!("native/dbg_debug_impls.vl"),
        include_str!("native/dbg_debug_impls.stdout"),
        include_str!("native/dbg_debug_impls.stderr"),
    );
}

/// E346: `.debug()` and `dbg` escape every control character - the rest of C0
/// and DEL as `\u{..}` - the same bytes on both backends (`vilan_rt::show`
/// natively, `__dbg_str` and std's `str::debug` on node).
#[test]
fn e346_debug_escapes_every_control_character_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_dbg_controls.vl",
        "import std::debug::Debug;\n\
         import std::io::print;\n\n\
         fun main() {\n\
         \tlet text = \"a\\u{1b}[1mb\\u{7}c\\u{7f}d\\u{1f}\\n\\0\\\"\\\\\";\n\
         \tprint(text.debug());\n\
         \tdbg(text);\n\
         }\n",
        "\"a\\u{1b}[1mb\\u{7}c\\u{7f}d\\u{1f}\\n\\0\\\"\\\\\"\n",
        "[native_probe_dbg_controls.vl:7:2] text = \"a\\u{1b}[1mb\\u{7}c\\u{7f}d\\u{1f}\\n\\0\\\"\\\\\"\n",
    );
}

/// E277: a broken list or set of scalars (numbers, strings, a field-less
/// enum) fills its lines to 80 columns, nested ones two spaces deeper, while a
/// list of structs or options keeps one entry per line — the same bytes on
/// both backends (`native/dbg_fill.stderr`).
#[test]
fn e277_scalar_lists_fill_their_lines_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_dbg_fill.vl",
        include_str!("native/dbg_fill.vl"),
        "",
        include_str!("native/dbg_fill.stderr"),
    );
}

/// S1b: a `dyn` value prints the value it erased through its table's `show`
/// slot — alone, in a list, nested in a struct, in an option, with trait
/// arguments, through a written `Debug` — and a trait whose members are
/// named `show` and `dbg_show` keeps them (`native/dbg_dyn.*`).
#[test]
fn s1b_a_dyn_value_prints_what_it_holds_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_dbg_dyn.vl",
        include_str!("native/dbg_dyn.vl"),
        "4\nrect\nalso rect\n",
        include_str!("native/dbg_dyn.stderr"),
    );
}

/// debugging.md S2: `dbg_stack()` prints every binding in scope — innermost
/// scope first, a shadowed one under the binding hiding it, a closure's
/// captures marked, a moved resource (at a concrete site and in a generic
/// body's resource instance) and an invalidated view without reading them, a
/// cell without subscribing (the effect does not re-run on the captured cell's
/// `set`), a pipe and a `lazy` parameter without running them — the same bytes
/// on both backends (`native/dbg_stack.*`). Each listed binding is a use at
/// the call, so `let copied = numbers` copies where it used to move, and
/// `dbg(first)` of a scalar view prints the value (not the JS pair).
#[test]
fn s2_dbg_stack_prints_the_scope_the_same_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_dbg_stack.vl",
        include_str!("native/dbg_stack.vl"),
        include_str!("native/dbg_stack.stdout"),
        include_str!("native/dbg_stack.stderr"),
    );
}

/// E283: `[derive(Debug)]` and `T: Debug` take std's handles (`HashMap`,
/// `HashSet`, `Shared` with its cycle cut, `SignalCell` read untracked), a
/// closure field by its type and a literal-length array field (nested, empty,
/// in a variant) element by element, and `.debug()` spells what `dbg` prints —
/// the same bytes on both backends (`native/debug_handles.*`).
#[test]
fn e283_debug_takes_every_type_dbg_prints_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_debug_handles.vl",
        include_str!("native/debug_handles.vl"),
        include_str!("native/debug_handles.stdout"),
        include_str!("native/debug_handles.stderr"),
    );
}

/// debugging.md S3 (P2 and the 2026-10-09 ruling's five points): `print`
/// writes an aggregate through the `dbg` printer on ONE line — a struct, an
/// enum, a tuple, a list (nested, empty), an option, a map, a `dyn`, a long
/// list that `dbg` would break — a float inside it keeping its `.0`, a backed
/// enum by its name, a generic `T` per instance; a top-level number, string
/// and bool print as before (`3.0` prints `3`). The same stdout on both
/// backends (`native/print_aggregates.*`).
#[test]
fn s3_print_writes_aggregates_through_the_printer_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_print_aggregates.vl",
        include_str!("native/print_aggregates.vl"),
        include_str!("native/print_aggregates.stdout"),
        "",
    );
}

/// E293: `print` of a bare closure writes its written type (`<closure |i32|
/// i32>`) where node printed `[Function: add]` and the native backend refused
/// it (F25) - a closure with captures, a literal, a nullary one, a named
/// function, a generic `T` per instance, a closure inside a struct and an
/// option; the same bytes on both backends (`native/print_closures.*`).
#[test]
fn e293_print_of_a_bare_closure_writes_its_type_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_print_closures.vl",
        include_str!("native/print_closures.vl"),
        include_str!("native/print_closures.stdout"),
        "",
    );
}

/// E283's array half: `T: Debug` and `[derive(Debug)]` take a fixed array of
/// every length (std's `impl [type T: Debug; _] with Debug`) - nested, empty,
/// of structs and options, as a struct field, an enum payload, an option's
/// payload, a tuple slot, a list element, a map value and through a generic
/// `T: Debug` and a `const N` function - printing as a `List` does; the same
/// bytes on both backends (`native/debug_arrays.*`).
#[test]
fn e283_debug_takes_a_fixed_array_of_every_length_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_debug_arrays.vl",
        include_str!("native/debug_arrays.vl"),
        include_str!("native/debug_arrays.stdout"),
        "",
    );
}

/// E276: `dbg` shows negative zero as `-0.0` — a literal, a computed one, an
/// `f32`, one inside a list — and `.debug()` agrees, while `print` keeps
/// N136's `0`; the same bytes on both backends.
#[test]
fn e276_dbg_shows_negative_zero_on_both_backends() {
    assert_dbg_lines_on_both_backends(
        "native_probe_e276_negative_zero.vl",
        concat!(
            "import std::debug::Debug;\n",
            "fun main() {\n",
            "\tlet zero = 0.0;\n",
            "\tdbg(-0.0, zero * -1.0, -0.0f, [0.0, -0.0]);\n",
            "\tprint(zero * -1.0);\n",
            "\tprint((zero * -1.0).debug());\n",
            "}\n",
        ),
        "0\n-0.0\n",
        concat!(
            "[native_probe_e276_negative_zero.vl:4:2] -0.0 = -0.0\n",
            "[native_probe_e276_negative_zero.vl:4:2] zero * -1.0 = -0.0\n",
            "[native_probe_e276_negative_zero.vl:4:2] -0.0f = -0.0\n",
            "[native_probe_e276_negative_zero.vl:4:2] [0.0, -0.0] = [0.0, -0.0]\n",
        ),
    );
}
/// B566: a trait DEFAULT with a generic parameter of its OWN, bounded, calling
/// the bound's member — bound per call (two bindings, two instances) on both
/// backends. JS reached `Show`'s body-less requirement (an internal error).
#[test]
fn a_trait_default_with_its_own_generic_binds_it_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b566.vl"),
        r#"import std::io::print;

trait Show {
    fun show(self): str;
}

impl i32 with Show {
    fun show(self): str {
        "i32"
    }
}

impl str with Show {
    fun show(self): str {
        "str"
    }
}

trait Bag<T> {
    fun size(self): usize;

    fun shown<S: Show>(self, item: S): str {
        item.show()
    }
}

struct Box {
    held: List<i32>,
}

impl Box with Bag<i32> {
    fun size(self): usize {
        self.held.len()
    }
}

fun through<B: Bag<i32>>(bag: B): str {
    bag.shown("x")
}

fun main() {
    let bag = Box { held = [1, 2] };
    print(bag.shown(3));
    print(bag.shown("y"));
    print(through(bag));
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b566.vl"),
        Verdict::Identical,
        "a trait default's own generic must bind per call on both backends"
    );
}
/// B567: a `for item in self` inside a blanket whose subject is a bare
/// parameterized trait (`impl Iterator<type T> with Pour<T>`) drives the
/// receiver's own `next` on both backends. JS reached `Iterator`'s body-less
/// requirement (an internal error).
#[test]
fn a_loop_over_self_in_a_bare_trait_impl_runs_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b567.vl"),
        r#"import std::io::print;
import std::iterator::Iterator;

trait Pour<T> {
    fun pour_into(own self, target: &mut List<T>);
}

impl Iterator<type T> with Pour<T> {
    fun pour_into(own self, target: &mut List<T>) {
        for item in self {
            target.push(item);
        }
    }
}

fun main() {
    mut xs = [1, 2];
    [5, 6].iter().map(|x| x * 10).pour_into(&mut xs);
    print(xs.len());
    print(xs[3]);
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b567.vl"),
        Verdict::Identical,
        "a loop over self in a bare-trait impl must run on both backends"
    );
}
/// B562: a method called on a SCALAR view (`n.abs()` with `n: &i32`, `s.len()`
/// with `s: &str`, a trait member through `&T`) auto-derefs on both backends.
#[test]
fn a_method_on_a_scalar_view_auto_derefs_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b562.vl"),
        r#"import std::io::print;

trait Show {
    fun show(self): str;
}

impl i32 with Show {
    fun show(self): str {
        "i" + self
    }
}

fun through<T: Show>(t: &T): str {
    t.show()
}

fun magnitude(n: &mut i32): i32 {
    n.abs()
}

fun width(s: &str): usize {
    s.len()
}

fun main() {
    mut x = -4;
    print(magnitude(&mut x));
    print(width(&"abc"));
    print(through(&3));
    let words = ["a", "bb"];
    for w in &words {
        print(w.len());
    }
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b562.vl"),
        Verdict::Identical,
        "a method on a scalar view must auto-deref on both backends"
    );
}
/// B558: a static path that WRITES its instantiation (`Cell<str>::new(..)`)
/// inside the impl that declares the static runs on both backends.
#[test]
fn a_written_instantiation_inside_the_declaring_impl_runs_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b558.vl"),
        r#"import std::io::print;

struct Cell<T> {
    value: T,
}

impl Cell<type T> {
    fun new(value: T): Cell<T> {
        Cell { value = value }
    }

    fun get(self): T {
        self.value
    }

    fun relabel(self, label: str): Cell<str> {
        Cell<str>::new(label)
    }
}

fun main() {
    let cell = Cell::new(1);
    print(cell.relabel("x").get());
    print(cell.get());
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b558.vl"),
        Verdict::Identical,
        "a written instantiation inside the declaring impl must run on both backends"
    );
}
/// B564: a blanket whose bound a closure meets through another blanket (two
/// tiers) answers the closure on both backends.
#[test]
fn a_two_tier_blanket_reaches_a_closure_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b564.vl"),
        r#"import std::io::print;

trait Leaf {
    fun leaf(&self): str;
}

trait Shape {
    fun shape(&self): str;
}

impl type T with Leaf {
    fun leaf(&self): str {
        "leaf"
    }
}

impl type T: Leaf with Shape {
    fun shape(&self): str {
        i"shape over {self.leaf()}"
    }
}

fun main() {
    let g = |k: str| k == "x";
    print(g.leaf());
    print(3.shape());
    print(g.shape());
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b564.vl"),
        Verdict::Identical,
        "a two-tier blanket must reach a closure on both backends"
    );
}
/// B545: a one-slot tuple leaf under `match &mut place` is a writable view
/// into its slot of the payload's tuple on both backends (scalar, nested,
/// aggregate, and the `is` form).
#[test]
fn a_one_slot_tuple_leaf_under_a_view_subject_writes_in_place_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b545.vl"),
        r#"import std::io::print;
import std::option::Option::{ self, Some, None };

struct P {
    x: i32,
}

fun main() {
    mut held = Some((1, 2));
    match &mut held {
        Some((let a, let b)) => {
            a += 10;
            b = 20;
        },
        None => {},
    }
    match &held {
        Some((let a, let b)) => print(*a + *b),
        None => {},
    }
    mut nested = Some(((1, 2), 3));
    match &mut nested {
        Some(((let a, _), let c)) => {
            a += 100;
            c += 1;
        },
        None => {},
    }
    match nested {
        Some(((let a, let b), let c)) => print(a + b + c),
        None => {},
    }
    mut agg = Some((P { x = 1 }, "s"));
    match &mut agg {
        Some((let p, let s)) => {
            p.x = 5;
            s = "t";
        },
        None => {},
    }
    match agg {
        Some((let p, let s)) => {
            print(p.x);
            print(s);
        },
        None => {},
    }
    if &mut held is Some((let a, _)) {
        a += 1;
    }
    match held {
        Some((let a, let b)) => print(a + b),
        None => {},
    }
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b545.vl"),
        Verdict::Identical,
        "a one-slot tuple leaf under a view subject must write in place on both backends"
    );
}

/// F113: a pattern over a `borrows` call's VIEW — `is`, `match`, a read
/// view, an `Option` behind a view, a destructuring `let` — binds copies, as
/// a pattern over a place does (rule 1). The base bound references under
/// Rust's default binding modes and rustc refused the arithmetic (E0277).
#[test]
fn f113_a_pattern_over_a_borrows_calls_view_binds_copies_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f113_view_call_subjects.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/view_call_subjects.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a destructured view from a `borrows` call must bind copies natively"
    );
}

/// F114: a reading intrinsic over a spine of a `Shared` VIEW reads through
/// a view of the cell, as F49's boxed binding does — `cell.read().items.len()`
/// had copied the whole list out of the borrow to count it. The emission
/// pin: no copy is left — the three std calls (`contains`, `get`,
/// `contains_key`) had kept theirs until F123.
#[test]
fn f114_a_reading_intrinsic_over_a_shared_views_field_reads_in_place_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f114_shared_view_reading_intrinsics.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/shared_view_reading_intrinsics.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a reading intrinsic over a `Shared` view's field must answer the same natively"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches("read_with(").count(),
        0,
        "no read copies its field out of the cell (F123 took the three std \
         lookups):\n{main}"
    );
}

/// F116: F97's remainder — a GENERIC resource with a `Drop` impl calls the
/// `drop` instance its instantiation binds (two instantiations of one
/// declaration, a two-parameter impl, a generic resource holding two
/// others, a move into a function and into `drop`), and an ENUM with one
/// tears down through a Rust `Drop` impl: through a view it drops at its
/// last use, and a by-value `match` CONSUMES it (R6: its teardown is
/// suppressed, the captures own the payloads — rustc's E0509 before).
#[test]
fn f116_a_generic_resource_and_an_enum_with_drop_tear_down_alike_on_both_backends() {
    let staged = stage();
    for (file, source) in [
        (
            "native_probe_f116_generic_resource_teardown.vl",
            include_str!("native/generic_resource_teardown.vl"),
        ),
        (
            "native_probe_f116_enum_resource_teardown.vl",
            include_str!("native/enum_resource_teardown.vl"),
        ),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        assert_eq!(
            compare(&staged, file),
            Verdict::Identical,
            "{file}: the teardowns must run in the same order on both backends"
        );
    }
}

/// A tuple, a fixed array or one enum variant holding TWO values that owe a
/// teardown printed the teardowns in the opposite order to the JS backend,
/// silently: vilan drops an aggregate's members in reverse (destruction.md
/// §5), Rust drops a tuple's, an array's and a variant's in declaration
/// order, and only a struct's fields can be declared reversed (F97). Each
/// is refused by name now where Rust's glue would drop it WHOLE; ONE such
/// member, a struct holding two, and a variant CONSUMED by a `match` (its
/// captures drop on their own, resource_take.vl's `Couple::Two`) still build
/// and agree.
#[test]
fn an_aggregate_with_two_teardowns_is_refused_by_name_rather_than_reordered() {
    let staged = stage();
    let handle = concat!(
        "import std::drop::Drop;\n",
        "import std::io::print;\n",
        "\n",
        "[resource]\n",
        "struct Handle {\n",
        "\tname: str,\n",
        "}\n",
        "\n",
        "impl Handle with Drop {\n",
        "\tfun drop(&mut self) {\n",
        "\t\tprint(i\"closing {self.name}\");\n",
        "\t}\n",
        "}\n",
        "\n",
    );
    let cases = [
        (
            "native_probe_unordered_variant.vl",
            "[resource]\nenum Slot {\n\tEmpty,\n\tHeld(Handle, Handle),\n}\n\nfun main() {\n\
             \tlet held = Slot::Held(Handle { name = \"a\" }, Handle { name = \"b\" });\n\
             \tprint(\"end\");\n}\n",
            "the variant `Slot::Held` holding two or more values that owe a teardown",
        ),
        (
            "native_probe_unordered_tuple.vl",
            "fun main() {\n\tlet pair = (Handle { name = \"a\" }, Handle { name = \"b\" });\n\
             \tprint(\"end\");\n}\n",
            "a tuple holding two or more values that owe a teardown",
        ),
        (
            "native_probe_unordered_array.vl",
            "fun main() {\n\
             \tlet fixed: [Handle; 2] = [Handle { name = \"a\" }, Handle { name = \"b\" }];\n\
             \tprint(\"end\");\n}\n",
            "a fixed array holding two or more values that owe a teardown",
        ),
    ];
    for (file, main, reason) in cases {
        std::fs::write(staged.join(file), format!("{handle}{main}"))
            .expect("write the probe program");
        match compare(&staged, file) {
            Verdict::Refused(refused) => assert!(
                refused.contains(reason),
                "{file}: refused for another reason: {refused}"
            ),
            other => panic!("{file}: expected a refusal by name, got {other:?}"),
        }
    }
    let ordered = "native_probe_ordered_teardowns.vl";
    std::fs::write(
        staged.join(ordered),
        format!(
            "{handle}[resource]\nstruct Both {{\n\tfirst: Handle,\n\tsecond: Handle,\n}}\n\n\
             [resource]\nenum One {{\n\tNone,\n\tHeld(Handle, i32),\n}}\n\n\
             [resource]\nenum Couple {{\n\tTwo(Handle, Handle),\n\tNeither,\n}}\n\n\
             fun main() {{\n\
             \tlet consumed = Couple::Two(Handle {{ name = \"e\" }}, Handle {{ name = \"f\" }});\n\
             \tmatch consumed {{\n\
             \t\tCouple::Two(let left, let right) => print(left.name + right.name),\n\
             \t\tCouple::Neither => print(\"neither\"),\n\
             \t}}\n\
             \tlet both = Both {{ first = Handle {{ name = \"a\" }}, second = Handle {{ name = \"b\" }} }};\n\
             \tlet one = One::Held(Handle {{ name = \"c\" }}, 1);\n\
             \tlet pair = (Handle {{ name = \"d\" }}, 2);\n\
             \tprint(\"end\");\n}}\n"
        ),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, ordered),
        Verdict::Identical,
        "one teardown per aggregate, or a struct's fields, keep building and agreeing"
    );
}

/// F117: a `Self` written in a member of a bare-trait impl is the receiver
/// the instance is minted for — the analyzer types it as the trait (B567
/// made the CALL read the receiver), and natively a trait is no value, so
/// the member was refused as "a trait object". The rewrite is a trait
/// default's (`current_self_type`), scoped to the impl's subject trait.
#[test]
fn f117_a_self_in_a_bare_trait_impl_member_is_the_receiver_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f117_bare_trait_self.vl";
    std::fs::write(staged.join(file), include_str!("native/bare_trait_self.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a bare-trait impl member's `Self` must be its receiver natively"
    );
}

/// A generic operator (`a != b` with `a: T`, `T: PartialEq`; `<` over
/// `PartialOrd`; `+` over `Add`) whose concrete type has a WRITTEN impl
/// calls that impl natively, as the JS emitter re-dispatches it. The base
/// emitted Rust's own operator, whose `==` over an emitted struct is the
/// derived structural one: `Loose`'s one-field `eq` answered `true` through
/// a generic `!=`, a `List`'s `==` and an `Option`'s, where JS answered with
/// the program's impl.
#[test]
fn a_generic_operator_calls_the_written_impl_on_both_backends() {
    let staged = stage();
    let file = "native_probe_generic_operator_impls.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/generic_operator_impls.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a generic operator must call the concrete type's written impl natively"
    );
}

/// F118: std's tuple-family blankets (B443: `compare`'s `eq`, `hash`'s key,
/// `debug`'s rendering) build natively — `TupleKeys`, `TupleEntries`,
/// `TupleLen` and `TupleGet` against the instance's tuple, and a `for` over
/// a tuple unrolled one body per position (its jumps labelled).
#[test]
fn f118_the_tuple_blankets_are_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f118_tuple_blankets.vl";
    std::fs::write(staged.join(file), include_str!("native/tuple_blankets.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "tuple `==`, a tuple key and a tuple's `debug` must agree natively"
    );
}

/// F119: a blanket method on an unannotated FUNCTION ITEM (`let f =
/// nothing; f.leaf()`, B565) mints its instance at the item's own type,
/// which the native backend refused to render ("a value of type `a function
/// value`"). The type is the counted closure the item's value is, keyed per
/// item; a binding of it calls the item through its parameters' receiving
/// forms (`b(&mut count)` was rustc's E0308).
#[test]
fn f119_a_blanket_method_on_a_function_item_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f119_function_item_receivers.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/function_item_receivers.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a blanket method on a function item must answer the same natively"
    );
}

/// F120: an `async` block whose body is itself a handle (`async { async {
/// "s" } }`, nested three deep, or a call answering a `Task`) is one
/// `Task<payload>`, as the analyzer types it and JS's promise adoption
/// answers: natively each layer is one more `.await` inside the block, where
/// the base handed the inner handle back as the value and rustc refused it.
#[test]
fn f120_a_nested_async_block_is_assimilated_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f120_nested_async_blocks.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/nested_async_blocks.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a nested `async` block must answer its payload natively"
    );
}

/// F121: a struct with a fixed-array field emits a `Js` impl that reads it,
/// and vilan-rt had none for `[T; N]`, so the struct did not build natively
/// whether or not it was printed (rustc E0277). The probe prints arrays
/// whole, in a struct, in an `Option`, through a generic, by element and by
/// loop. F109's repro is its head: a list literal under `[i32; 3]`, which
/// F100 had already lowered to a Rust array.
#[test]
fn f121_a_fixed_array_prints_and_a_struct_holding_one_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f121_fixed_array_values.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/fixed_array_values.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a fixed array and a struct holding one must print the same natively"
    );
}

/// array-lengths.md S2: one impl head over every array length — `[type T; _]`
/// at lengths 1, 3 and 5, `[type T: Display; _]` walking its element, a
/// literal `[i32; 3]` outranking the binder, and `Option<[type T; const N]>`
/// reading `N` as a `usize` and repeating it. Each length is its own instance
/// on both backends, and the length folds per instance.
#[test]
fn array_lengths_s2_an_any_length_impl_head_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_array_length_heads.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_length_heads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an any-length impl head must answer the same natively"
    );
}

/// array-lengths.md S3: `<const N>` on functions, a struct and an enum — the
/// length bound from an argument, a directed literal, the expected type and
/// an explicit `zeros<2>()`; `N` read as a value; a length parameter passed on
/// as a generic argument (`Slots<N>`). Each length is its own instance on both
/// backends.
#[test]
fn array_lengths_s3_const_length_parameters_answer_on_both_backends() {
    let staged = stage();
    let file = "native_probe_array_length_generics.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_length_generics.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a length-generic function, struct and enum must answer the same natively"
    );
}

/// array-lengths.md S5: std's first wave over every array length — `==` and
/// `!=` (A166) including a derived struct with an array field, an array as a
/// `HashMap` key and a `HashSet` member, `T: Debug` (E283's array half),
/// `push_many` (A161), `to_list` and `iter`.
#[test]
fn array_lengths_s5_std_array_impls_answer_on_both_backends() {
    let staged = stage();
    let file = "native_probe_array_std_surface.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_std_surface.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "std's array impls must answer the same natively"
    );
}

/// B623: array-lengths' second std wave — `Default`, `Json` and `FromJson`
/// over every array length (`0` its own decode impl), the derives over an
/// array field, an enum's array payload and a length-generic struct, and the
/// decoder's length check, the same on both backends.
#[test]
fn b623_std_array_default_and_json_answer_on_both_backends() {
    let staged = stage();
    let file = "native_probe_array_std_second_wave.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_std_second_wave.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "std's second array wave must answer the same natively"
    );
}

/// B622: `[derive(Hashable)]` over a generic struct's generic fields —
/// refused at the declaration before, read under the derived impl's binders
/// now — hashes the same on both backends.
#[test]
fn b622_derives_over_generic_fields_answer_on_both_backends() {
    let staged = stage();
    let file = "native_probe_derive_over_generic_fields.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/derive_over_generic_fields.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a derive over generic fields must answer the same natively"
    );
}

/// A171: a fixed-array type as a `::` path head — `[i32; 3]::default()`,
/// `[str; 2]::from_json(..)`, a nested array, a generic element, a `const N`,
/// and the `Default`/`Json` derives spelling an array field through it —
/// answers the same on both backends.
#[test]
fn a171_an_array_path_head_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_array_path_head.vl";
    std::fs::write(staged.join(file), include_str!("native/array_path_head.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an array path head must answer the same natively"
    );
}

/// A172: `List::to_array` — a length check and a slice on JS,
/// `<[_; N]>::try_from` natively — answers the same at the expected type's
/// length, a written one, a `const N` instance's and length 0.
#[test]
fn a172_list_to_array_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_list_to_array.vl";
    std::fs::write(staged.join(file), include_str!("native/list_to_array.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "`to_array` must answer the same natively"
    );
}

/// B633: `[derive(Wire)]` over a generic struct's and enum's generic fields —
/// refused at the declaration before (C7's guard), read under the derived
/// impl's `T: Wire` binders now, a phantom parameter still bare — round-trips
/// the same on both backends.
#[test]
fn b633_wire_derives_over_generic_fields_answer_on_both_backends() {
    let staged = stage();
    let file = "native_probe_derive_wire_over_generic_fields.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/derive_wire_over_generic_fields.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a Wire derive over generic fields must round-trip the same natively"
    );
}

/// array-lengths.md S4: a named length — a top-level `const let`, a `let`
/// chained through it, a local `let` — in a type and in a repeat literal,
/// resolved to its number before the fixpoint, the same on both backends.
#[test]
fn array_lengths_s4_named_lengths_answer_on_both_backends() {
    let staged = stage();
    let file = "native_probe_array_named_lengths.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_named_lengths.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a named length must answer the same natively"
    );
}

/// N158: the four longest legs run under [`legs_in_parallel`], whose two
/// claims are the serial loop's: answers come back in the ITEMS' order
/// whatever order the workers finish in, and a leg's panic fails the test
/// with the leg's own payload once every worker has stopped.
#[test]
fn parallel_legs_answer_in_order_and_resume_a_legs_panic() {
    let items: Vec<usize> = (0..23).collect();
    let answers = legs_in_parallel("order-check", items.clone(), |item, _| {
        // Later items finish first, so completion order is not item order.
        std::thread::sleep(std::time::Duration::from_millis((23 - item as u64) % 5));
        item * 10
    });
    assert_eq!(
        answers,
        items.iter().map(|item| item * 10).collect::<Vec<_>>()
    );
    let caught = std::panic::catch_unwind(|| {
        legs_in_parallel("panic-check", (0..9).collect(), |item: usize, _| {
            assert_ne!(item, 6, "leg six fails");
            item
        })
    });
    let payload = caught.expect_err("a leg's panic fails the call");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("leg six fails"),
        "the leg's own message: {message:?}"
    );
}

/// B588: a parameter whose TUPLE bound sits inside a tuple blanket's subject
/// bound (`T: (2..: PartialEq)`, std's `impl type T: (2..: PartialEq) with
/// PartialEq`) is `PartialEq` abstractly, and each instance dispatches on its
/// own: a user's `impl (i32, i32) with PartialEq` answers at its instance, the
/// blanket at the others, and `(2..: Hashable)` keys a map — on both backends.
#[test]
fn a_tuple_bound_inside_a_tuple_blanket_dispatches_per_instance_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b588.vl"),
        r#"import std::io::print;
import std::compare::PartialEq;
import std::hash::Hashable;
import std::hash_map::HashMap;
import std::option::Option;

impl (i32, i32) with PartialEq {
    fun eq(self, other: (i32, i32)): bool {
        true
    }
}

fun same<U: PartialEq>(a: U, b: U): bool {
    a == b
}

fun all_eq<T: (2..: PartialEq)>(values: T, other: T): bool {
    same(values, other) && !(values != other) && values.eq(other)
}

fun count<K: (2..: Hashable)>(key: K): i32 {
    mut counts: HashMap<K, i32> = HashMap::new();
    counts.insert(key, 7);
    counts.get(key).unwrap_or(0)
}

fun main() {
    print(all_eq((1, "a"), (1, "a")));
    print(all_eq((1, 2, 3), (1, 2, 4)));
    print(all_eq((1, 2), (1, 3)));
    print(count((1, "a")));
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b588.vl"),
        Verdict::Identical,
        "a tuple-bounded parameter dispatches its blanket's trait per instance on both backends"
    );
}

/// B587: a TOP-LEVEL tuple pattern under `match &mut <tuple place>` binds a
/// view per one-slot leaf (payload-views.md's door A, one level up) on both
/// backends: the writes land in the tuple, through `is` too, and a struct leaf
/// writes its field in place. The copy it was compiled on JS without the
/// write landing, and natively rustc refused the emitted match.
#[test]
fn a_top_level_tuple_pattern_under_a_view_subject_writes_in_place_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_b587.vl"),
        r#"import std::io::print;

struct Point {
    x: i32,
}

fun main() {
    mut pair = (1, 2);
    match &mut pair {
        (let a, let b) => {
            a += 10;
            b = *b * 3;
        },
    }
    print(pair.0);
    print(pair.1);
    mut nested = (1, Point { x = 5 }, "s");
    match &mut nested {
        (let n, let p, _) => {
            n += 1;
            p.x = 50;
        },
    }
    print(nested.0);
    print(nested.1.x);
    let shown = (7, 8);
    match &shown {
        (let a, _) => print(*a),
    }
    if &mut pair is (let first, _) {
        first = 100;
    }
    print(pair.0);
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_b587.vl"),
        Verdict::Identical,
        "a top-level tuple leaf under a view subject is a view on both backends"
    );
}

/// F108's solver half: an EMPTY list literal at a parameter whose element is
/// fixed only through its bound (`names.push_many([])`, `push_many<S:
/// Items<T>>`) is grounded `List<str>` from the bound, so the native build has
/// an element type to emit (it was refused "does not emit a value of type `an
/// unresolved type`").
#[test]
fn an_empty_literal_at_a_bounded_generic_is_grounded_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_f108.vl"),
        r#"import std::io::print;

fun main() {
    mut names: List<str> = ["a"];
    names.push_many([]);
    names.push_many(["b"]);
    print(names.len());
}
"#,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_f108.vl"),
        Verdict::Identical,
        "an empty literal grounded through its parameter's bound builds on both backends"
    );
}

/// F126: `print(caller())` handed rustc a `vilan_rt::print` of a
/// `vilan_rt::Location`, which had no `Js` impl (E0277, a backend defect by
/// the CLI's own sentence). The location prints its text at the top level,
/// as `console.log` prints the JS string it is, and inside a list or an
/// `Option` the printer names it `<Location>` on both backends.
#[test]
fn f126_print_of_a_location_writes_its_text_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f126_location_print.vl";
    std::fs::write(staged.join(file), include_str!("native/location_print.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "`print` of a `Location` must write the same bytes natively"
    );
}

/// F128: `*length` in `.filter(|length| *length > 1)` over a `List<usize>`
/// emitted `(*length)` over the by-value closure parameter `filter`'s
/// `|T| bool` hands over (rustc E0614) — the premise's "the predicate takes
/// `&T`" was wrong: it takes the element by value, and the JS backend's `*`
/// on a value is the value. A by-value function parameter and a local
/// holding a value read the same way; a `*` over a view still copies
/// through it.
#[test]
fn f128_a_dereference_of_a_value_binding_reads_the_value_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f128_value_dereference.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/value_dereference.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a `*` over a value binding must read the value natively"
    );
}

/// F127: a spread of a tuple LITERAL (`draw(..(3, 4))`, labelled or not)
/// was refused natively "a spread element whose tuple type did not
/// resolve": the literal has no settled type of its own to read an arity
/// off. Its parts are now the pack's slots, each written at the slot's
/// type and evaluated once in order — beside other arguments, nested
/// inside another literal spread, and in a tuple literal of spreads.
#[test]
fn f127_a_spread_of_a_tuple_literal_is_its_parts_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f127_spread_tuple_literals.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/spread_tuple_literals.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a spread of a tuple literal must build and answer the same natively"
    );
}

/// F125: a `BigInt` as TEXT — `i"{big}"`, `"" + big`, `big.to_string()`
/// (std's `Display` impl is that interpolation), a generic `T: Display`, a
/// `join` — was refused natively "does not emit an interpolation of a value
/// with its own `render`", while JS wrote `12` (`String(12n)`, no `n`).
/// The concatenation now renders a `BigInt` operand as its digits; `print`
/// of the value itself keeps node's `12n`.
#[test]
fn f125_a_bigint_as_text_writes_its_digits_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f125_bigint_text.vl";
    std::fs::write(staged.join(file), include_str!("native/bigint_text.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a `BigInt` as text must write the same digits natively"
    );
}

/// F123: std's keyed LOOKUPS over a field of a `Shared` view —
/// `cell.read().seen.contains("x")`, `counts.get("k")`,
/// `counts.contains_key("z")` — copied the whole collection out of the
/// cell per call (F114 read the intrinsics only). They run `key.hash()`
/// and the table's lookup, nothing else, so over a key whose `hash` is
/// std's (a `str`, an integer, a tuple of those) the receiver is now read
/// through a view of the cell. A key argument that writes the cell takes
/// the copy where the read stands instead (F135, R-a door (1): `read()`
/// copies where it is evaluated, on both backends — the JS backend copies
/// that receiver too, and both print `false`). A user key type's written
/// `hash` keeps the copy. The emission pin: two `read_with(` left in `main`,
/// the writing key's and the user key's.
#[test]
fn f123_a_std_lookup_over_a_shared_views_field_reads_in_place_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f123_shared_view_std_lookups.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/shared_view_std_lookups.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a std lookup over a `Shared` view's field must answer the same natively"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches("read_with(").count(),
        2,
        "only the writing key's and the user key's lookups copy their set out of the cell:\n{main}"
    );
}

/// papers-54's F?3: a `for x in subject` over a type whose INHERENT
/// `next(self): Option<T>` awaits — the shape `fs::Watcher` and `BodyReader`
/// pull by hand with a bare loop — was emitted `while let Some(x) =
/// next(&mut iterator)` with no `.await`, which cargo refused (E0308,
/// "expected future, found `Option`"); the JS lowering awaited it. The step
/// is awaited natively now, and both print the same.
#[test]
fn an_awaiting_inherent_next_drives_a_for_loop_on_both_backends() {
    let staged = stage();
    let file = "native_probe_async_inherent_for_in.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/async_inherent_for_in.vl"),
    )
    .expect("write the probe program");
    let expected = "tick 2\ntick 1\ntick 0\ndone\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// F153: a `for x in subject` over a `[resource]` PLACE whose inherent `next`
/// drives the loop BORROWS the subject natively (the analyzer loans it to the
/// loop and drops it after), so cargo accepts the drop after the loop where
/// it refused a use after the move (E0382) — and the teardown prints land
/// where JS lands them: after a `jump break`, after a full walk, and at the
/// end of a temporary subject's loop. A plain (non-resource) subject is the
/// control. The emission pin: the place is borrowed, the temporary moves.
#[test]
fn f153_a_for_over_a_resource_place_loans_it_on_both_backends() {
    let staged = stage();
    let file = "native_probe_resource_for_in.vl";
    std::fs::write(staged.join(file), include_str!("native/resource_for_in.vl"))
        .expect("write the probe program");
    let expected = "raw on\ntick 4\ntick 3\nraw off\nafter break\n\
                    raw on\ntick 1\ntick 0\nraw off\nafter full\n\
                    raw on\ntick 0\nraw off\nafter temporary\n\
                    plain 1\nplain 0\nplain left 0\ndone\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let emitted = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_resource_for_in")
            .join("src")
            .join("main.rs"),
    )
    .expect("read the emitted Rust");
    assert_eq!(
        emitted.matches("let iterator = &mut ticks_").count(),
        2,
        "both place subjects are borrowed:\n{emitted}"
    );
    assert_eq!(
        emitted.matches("let mut iterator = ticks_").count(),
        1,
        "the temporary subject still moves:\n{emitted}"
    );
    assert!(
        emitted.contains("let mut iterator = (plain_"),
        "the plain subject is unchanged (rule 1's copy):\n{emitted}"
    );
}

/// F153 / A173 S2's terminal.md Q6: `for key in keys` over `process::keys()`
/// — a `[resource]` whose awaiting inherent `next` drives the loop — builds
/// natively and decodes the same piped bytes to the same keys as on JS.
#[test]
fn f153_a_for_over_the_key_stream_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_keys_for_in.vl";
    std::fs::write(staged.join(file), include_str!("native/keys_for_in.vl"))
        .expect("write the probe program");
    std::fs::write(
        staged.join("native_probe_keys_for_in.stdin"),
        include_bytes!("native/keys_for_in.stdin"),
    )
    .expect("write the probe's stdin");
    let expected = "Key::Char(\"a\")\nKey::Char(\"b\")\nKey::Enter\nKey::Up\nkeys before q: 4\n";
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{backend:?}");
    }
}

/// B718: `!` on the result of a host-bound (`external`) method — `parse_f64()!`,
/// a generic `List::get(..)!`, a `Result`'s `ok_or(..)!` — builds natively; it was
/// refused as "an unresolved receiver" because a call to an extern callee had
/// no type in the emitter. A user method's `!` is the control.
#[test]
fn b718_a_bang_on_a_host_bound_result_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b718_bang_on_host_result.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b718_bang_on_host_result.vl"),
    )
    .expect("write the probe program");
    let expected = "true\nfalse\nfalse\n7\ntrue\n2\ntrue\n42\ntrue\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// B719: a let-else whose scrutinee ends in `}` natively (an awaited call, an
/// `if` value) is parenthesized, and `for f() is Some(let found) { .. }` — and a
/// `&&` chain after a capture — is a `while let` that keeps its binder.
#[test]
fn b719_a_let_else_over_a_block_and_a_capturing_loop_are_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b719_let_else_and_while_let.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b719_let_else_and_while_let.vl"),
    )
    .expect("write the probe program");
    let expected = "true\n40\ntrue\n2\ncb\n0\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let emitted = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_b719_let_else_and_while_let")
            .join("src")
            .join("main.rs"),
    )
    .expect("read the emitted Rust");
    assert!(
        emitted.contains("while let Some(found_"),
        "the emission names `while let Some(found_`:\n{emitted}"
    );
    assert!(
        emitted.contains(" = ({ let awaited = "),
        "the let-else's awaited scrutinee is parenthesized:\n{emitted}"
    );
}

/// B722: `*` on a binding a tuple pattern declares (a closure's `|(name, _)|`,
/// a destructuring `let`) reads the value natively: the destructure copies its
/// subject, and `(*name)` was rustc's E0614 / E0277.
#[test]
fn b722_a_deref_of_a_destructured_binding_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b722_tuple_binder_deref.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b722_tuple_binder_deref.vl"),
    )
    .expect("write the probe program");
    let expected = "2\n1\n4\ntrue\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// B723: `a + b` over `str`s two host-bound methods answer is a concatenation
/// natively; untyped, it was emitted `Rc<str> + Rc<str>` (E0369).
#[test]
fn b723_a_concatenation_of_host_str_results_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b723_str_add_of_host_results.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b723_str_add_of_host_results.vl"),
    )
    .expect("write the probe program");
    let expected = "Hello\n\nmixed caseMIXED CASEMixed Case\n10Mixed\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// B725: a function made async that calls itself, and two that call each other,
/// build natively: the awaited calls around the cycle are boxed (rustc E0733
/// otherwise — the future would contain itself).
#[test]
fn b725_a_recursive_async_function_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b725_async_recursion.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b725_async_recursion.vl"),
    )
    .expect("write the probe program");
    let expected = "4\n0\n6\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let emitted = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_b725_async_recursion")
            .join("src")
            .join("main.rs"),
    )
    .expect("read the emitted Rust");
    assert!(
        emitted.contains("Box::pin(depth_"),
        "the emission names `Box::pin(depth_`:\n{emitted}"
    );
    assert!(
        emitted.contains("Box::pin(pong_"),
        "the emission names `Box::pin(pong_`:\n{emitted}"
    );
    assert!(
        emitted.contains("Box::pin(ping_"),
        "the emission names `Box::pin(ping_`:\n{emitted}"
    );
}

/// B726: a `let` initialized with `List<T>::new()` is annotated natively, as one
/// initialized with `[]` is, so a read before the first push types (rustc E0282
/// on a bare `Vec::new()`).
#[test]
fn b726_a_list_read_before_its_first_push_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b726_list_new_before_push.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b726_list_new_before_push.vl"),
    )
    .expect("write the probe program");
    let expected = "2\n0\ntrue\n1\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let emitted = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_b726_list_new_before_push")
            .join("src")
            .join("main.rs"),
    )
    .expect("read the emitted Rust");
    assert!(
        emitted.contains(": Vec<(usize, usize)> = Vec::new()"),
        "the `let` names its element:\n{emitted}"
    );
    assert!(
        emitted.contains(": Vec<vilan_rt::Str> = Vec::new()"),
        "an annotated `let` names its element too:\n{emitted}"
    );
}

/// B705: a mutating call whose other arguments read its receiver —
/// `next.insert(next.position(..).unwrap_or(next.len()), x)`, a map keyed off
/// its own length, a field's list, `grow(&mut xs, xs.len())` — evaluates the
/// reads before the `&mut` is taken (rustc E0502 otherwise).
#[test]
fn b705_an_argument_reading_the_mutated_receiver_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b705_argument_reads_mutated_receiver.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/b705_argument_reads_mutated_receiver.vl"),
    )
    .expect("write the probe program");
    let expected = "5\n2\n9\n1\n4\n4\n4\n1\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// F154: a `str`-backed enum's `.value()` read at RUN time builds natively
/// and answers what JS answers. The synthesized `value()` (and a hand-written
/// `match self`) matches a LOANED receiver — `&Rc<str>` natively — where
/// `&*` stopped short of the `&str` the variants' literals need (rustc E0308).
/// Read through a method, off a call, a struct field and a list element;
/// printed, matched after and parsed back; an int-backed `match self` is the
/// control. The emission pin: the loaned receiver's match reaches the `str`
/// through `AsRef`, and an owned subject keeps its `&*`.
#[test]
fn f154_a_str_backed_value_at_run_time_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_str_backed_value.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/str_backed_value.vl"),
    )
    .expect("write the probe program");
    let expected =
        "rem\n%\nUnit::Rem\ntrue\nfalse\n1.5%\npx;rem;%;\nmatched rem\ntrue\ntrue\nfalse\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let emitted = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_str_backed_value")
            .join("src")
            .join("main.rs"),
    )
    .expect("read the emitted Rust");
    assert!(
        emitted.contains("match AsRef::<str>::as_ref(&(this)) {"),
        "the loaned receiver reaches its `str`:\n{emitted}"
    );
    assert!(
        emitted.contains("match &*(unit_"),
        "an owned subject keeps its `&*`:\n{emitted}"
    );
}

/// native-54's F?1: `Option::take` / `Option::replace` over a receiver that
/// lives in a CELL natively — a module-level binding (`module_maybe.take()`),
/// a field of one, a captured binding, a `Shared` view's field
/// (`cell.write().maybe.take()`) — rendered the receiver through the reading
/// arm, a copy out of the cell, so the take answered the value and left the
/// binding holding it (`Some(1)` where JS prints `None`). The receiver is a
/// place now, as a `List`'s `pop` receiver is; a plain local, its field and a
/// `&mut self` field are the controls (they were places already).
#[test]
fn an_option_take_through_a_cell_writes_the_cell_on_both_backends() {
    let staged = stage();
    let file = "native_probe_option_take_through_a_cell.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/option_take_through_a_cell.vl"),
    )
    .expect("write the probe program");
    let expected = "Some(1)\nNone\nSome(1)\nNone\nSome(2)\nNone\nNone\nSome(4)\nSome(4)\nNone\n\
                    Some(1)\nNone\nSome(1)\nSome(6)\nSome(1)\nNone\nSome(1)\nNone\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// native-54's N?3: a by-value read of a module-level binding at a consuming
/// position — `has(module_items, 9)` beside a later read, a field and a tuple
/// slot of one — is `cell.get()` natively, a whole-value copy already, and
/// rule 1's consumed-place copy cloned it again (`(MODULE.with(|cell|
/// cell.get())).clone()`). The emission pin: no module read is cloned twice.
#[test]
fn a_module_binding_read_by_value_is_copied_once_natively() {
    let staged = stage();
    let file = "native_probe_module_read_copied_once.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/module_read_copied_once.vl"),
    )
    .expect("write the probe program");
    let expected = "false\ntrue\ntrue\ntrue\nfalse\n4\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let main = emitted_main(&staged, file);
    assert!(
        !main.contains("cell.get())).clone()") && !main.contains("cell.get()).items).clone()"),
        "a module binding's read is copied once:\n{main}"
    );
}

/// std-54's B?1: a void `main` whose TAIL is a void-typed expression — a
/// `match` of void arms, a std call written without its `;`, a user call the
/// same — beside a spawned task still pending. The JS lowering decided the
/// tail's disposition by its syntax and forwarded it to `process.exit`,
/// which dropped the task's output (`the spawned task finished` printed
/// natively only); the `;`-less call's native `main` did not build (the
/// tail ran into the appended `run_pending()`). The disposition is the
/// tail's TYPE now, and both backends print both lines.
#[test]
fn a_void_main_tail_waits_for_pending_work_on_both_backends() {
    let staged = stage();
    for (file, source, tail) in [
        (
            "native_probe_main_match_tail.vl",
            include_str!("native/main_match_tail.vl"),
            "the tail is a match",
        ),
        (
            "native_probe_main_call_tail.vl",
            include_str!("native/main_call_tail.vl"),
            "the tail is a call with no semicolon",
        ),
        (
            "native_probe_main_user_tail.vl",
            include_str!("native/main_user_tail.vl"),
            "the tail is a user call",
        ),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        let expected = format!("{tail}\nthe spawned task finished\n");
        assert_eq!(
            both_stdouts(&staged, file),
            (expected.clone(), expected),
            "{file}"
        );
    }
}

/// The stdout of `file` on the JS and on the native backend.
fn both_stdouts(staged: &Path, file: &str) -> (String, String) {
    let run = |arguments: &[&str]| {
        let output = vilan(staged)
            .args(arguments)
            .output()
            .expect("run the probe");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    (
        run(&["run", file]),
        run(&["run", "--backend", "rust", file]),
    )
}

/// F129, as F135 (R-a, door (1)) ruled it: an argument read out of a
/// `Shared` cell — `has(cell.read().items, grow(cell))`, a user-hashed
/// `cell.read().probes.contains(mark(cell))`, a subscript `cell.read().
/// rows[0]`, a written `&cell.read().items` beside a computed `&grown(cell)`
/// — is a copy taken where it stands (spec §6.7), so a LATER argument that
/// writes the cell in place is not seen by the callee on either backend: the
/// JS backend, whose argument had been the cell's own storage, copies it, and
/// the native copy is no longer taken last (F129's R-h order, reverted for a
/// read). A captured `mut` binding's receiver (`words.measured(more())`) is
/// spec §6.9's view, taken after the later arguments on both, and sees the
/// write. A scalar, a `str` and an `own` argument are read where they stand
/// on both. The emission pin: the binding's receiver is the one deferred
/// copy left.
#[test]
fn f129_a_copy_out_of_a_cell_is_taken_after_the_later_arguments_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f129_shared_view_argument_order.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/shared_view_argument_order.vl"),
    )
    .expect("write the probe program");
    let expected = "false\nfalse\nfalse\nfalse\nfalse\n9\nold\nfirst\nsecond\n0\n2\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string()),
        "a read out of a cell is copied where it stands, on both backends"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches("let __copied").count(),
        1,
        "only the captured binding's receiver waits for the later arguments:\n{main}"
    );
}

/// F135 (F129's residue, R-a door (1)): a later argument that REPLACES the
/// read's place whole (`cell.write().items = [..]`) is not seen by the
/// callee on either backend — the JS argument is the object the place held
/// when it was evaluated, and the native copy is taken where it stands (it
/// had been taken last, and saw the replacement).
#[test]
fn f129_a_later_argument_that_replaces_the_copied_place_answers_the_same_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f129_shared_view_argument_replaced.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/shared_view_argument_replaced.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        both_stdouts(&staged, file),
        ("0\n".to_string(), "0\n".to_string())
    );
}

/// F135 (R-a, door (1)): B457's copy of a `read()` argument, extended from
/// "the callee writes the cell" to "a LATER ARGUMENT writes it" — a bare
/// read handed whole, a scalar `&` view of a read's field (a fresh holder on
/// JS, not a pair over the cell's storage), a closure value's call, a later
/// block that writes the cell itself, and a later argument that replaces the
/// field. Each printed the later write on JS (`true`, `10`) and not natively;
/// both now print the copy's answer. A read beside a write of ANOTHER cell
/// takes no copy (the JS pin: four `__clone`s of a read, no fifth).
#[test]
fn f135_a_read_argument_is_copied_before_a_later_argument_writes_its_cell_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f135_shared_read_argument_copies.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/shared_read_argument_copies.vl"),
    )
    .expect("write the probe program");
    let expected = "false\n9\nfalse\nfalse\nfalse\nfalse\n1\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
    let output = vilan(&staged)
        .args(["build", "--stdout", file])
        .output()
        .expect("build the probe");
    let emitted = String::from_utf8_lossy(&output.stdout);
    assert!(
        emitted.contains("has(f.v[0], grow(g))"),
        "a read beside a write of another cell is not copied:\n{emitted}"
    );
}

/// F138 (F135's binding half; R-a door (1): JS follows spec §6.9): a later
/// argument that RE-BINDS a captured `mut` binding whose `&self` view the call
/// takes (`words.measured(swap())`, `swap` assigning `words` whole). The view
/// is taken after the other arguments on both backends, so the callee sees
/// the new binding (3); the JS receiver had been the object the binding held
/// when it was evaluated (1). The in-place write (`more()` pushing) was
/// already the same on both (F129's pin).
#[test]
fn f138_a_later_argument_that_rebinds_a_viewed_captured_binding_answers_the_same_on_both_backends()
{
    let staged = stage();
    let file = "native_probe_f138_captured_binding_argument_replaced.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/captured_binding_argument_replaced.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        both_stdouts(&staged, file),
        ("3\n".to_string(), "3\n".to_string())
    );
}

/// F138 across the positions spec §6.9 orders: a by-value place JS hands on
/// by reference (`has(log.items, rep())`, the by-value twin; `size(words,
/// swap())`, and a later BLOCK that rebinds), a `&` view, a `&self` receiver
/// through a generic callee and through a `dyn` object, an intrinsic's
/// receiver (`contains`, `get`, a `str`'s `contains`), and a `&mut`
/// receiver (`push`, a user `&mut self`) beside a later argument that
/// rebinds the binding: each is read after the later arguments on both
/// backends, and the earlier arguments still run first (`first`, `second`).
/// The controls read where they stand on both: a scalar by value (`9`) and
/// an `&Option` beside a closure that writes it (`None` — a copy taken in
/// order), while the same `&Option` beside a block that writes it is a view
/// taken last (`Some(2)`).
///
/// F143: the same order for a MODULE-LEVEL `mut` binding, which any call a
/// later argument makes can reach — by value (an in-place write and a
/// re-bind), a `&`, a `&self` receiver direct and through a generic callee,
/// a `push` and a user `&mut self` receiver beside a re-bind, a field spine,
/// a reading intrinsic's receiver, a scalar `&` and an `&Option` (a module
/// binding's `&` waits whatever its type). The base answered differently on
/// the two backends at six of the fourteen and read the binding where it
/// stood on both at seven more; the scalar by value (`9`) is the control.
/// A `&mut` argument over a module binding beside a `&` one that runs code
/// (`both(&mut module_items, &refill())`, `refill` re-binding it) settles the
/// `&` one first natively, where it had been evaluated under the cell's
/// borrow and stopped with the reentrancy sentence (JS: `2`).
#[test]
fn f138_an_argument_rooted_at_a_captured_binding_is_read_after_the_later_arguments_on_both_backends()
 {
    let staged = stage();
    let file = "native_probe_f138_captured_binding_argument_rebound.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/captured_binding_argument_rebound.vl"),
    )
    .expect("write the probe program");
    let expected = "3\n3\n2\n3\n3\ntrue\ntrue\ntrue\ntrue\ntrue\nSome(9)\nfirst\nsecond\n1\n1\n9\n9\nNone\nSome(2)\n\
                    true\ntrue\ntrue\ntrue\n2\n3\n3\ntrue\ntrue\ntrue\n9\n5\nSome(3)\n9\n2\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string()),
        "an argument rooted at a captured binding waits for the later arguments on both backends"
    );
}

/// native-53's find (F129's order through a closure VALUE): `check(items,
/// push())`, `check` a closure binding and `push` pushing into the captured
/// `items`, printed `true` on JS (the argument is the binding's object) and
/// `false` natively (the copy was taken in argument order) — and a `&`
/// parameter (`measure(&words, more())`, `count_of(&total, add())`) the same.
/// The copy now waits for the later arguments through a closure binding, a
/// field holding one and a function item's binding, so an in-place write and
/// a re-binding are both seen on both backends; a subject that runs code and
/// a literal applied where it is written keep their order on both.
#[test]
fn a_closure_value_call_reads_a_captured_binding_after_the_later_arguments_on_both_backends() {
    let staged = stage();
    let file = "native_probe_captured_binding_closure_value_call.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/captured_binding_closure_value_call.vl"),
    )
    .expect("write the probe program");
    let expected = "true\ntrue\ntrue\ntrue\nfalse\nfalse\n2\n3\n3\n5\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string()),
        "a closure value's argument rooted at a captured binding waits on both backends"
    );
}

/// A `&` of a captured `mut` binding's SCALAR place (`count_of(&log.count,
/// bump())`, a `bool`, a `str`, the binding itself) beside a later argument
/// that writes the binding read the value where it stood natively (`0`),
/// where the JS `(base, key)` pair reads it when the callee does (`1`) —
/// spec §6.9's view, taken after the other arguments. The native copy of a
/// scalar the JS backend views as a pair now waits as F129's aggregate copy
/// does; an `Option`, a tuple and an enum (JS hands the value it held) are
/// the controls and stay where they stand.
#[test]
fn a_scalar_view_of_a_captured_binding_is_taken_after_the_later_arguments_on_both_backends() {
    let staged = stage();
    let file = "native_probe_captured_binding_scalar_view.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/captured_binding_scalar_view.vl"),
    )
    .expect("write the probe program");
    let expected = "1\ntrue\nnew\nNone\n(1, \"b\")\ntrue\n5\n2\n";
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string())
    );
}

/// F132: an array literal whose position is a fixed array `[T; n]` one level
/// inside another literal — a tuple slot of a struct field
/// (`Holder { pair = ([5, 6, 7], true) }`), of an annotated `let` handed to a
/// call, of a call's own argument, of a tuple matched by name — or inside a
/// `print` argument (a variant payload in a list, a variant alone, a list of
/// arrays) was emitted `vec![..]`, which rustc refused ("expected `[i32; 3]`,
/// found `Vec<i32>`"). A tuple literal now hands each element its SLOT's
/// type, and a `print` argument is positioned at the type the analysis
/// settled for it.
#[test]
fn f132_an_array_literal_inside_a_tuple_or_a_printed_value_builds_the_array_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f132_array_literal_nested_positions.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_literal_nested_positions.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a nested array literal must build the fixed array its position declares"
    );
}

/// F131: an array literal handed to a callee generic over its own binders —
/// the operands of `grid == [[1, 2], [3, 4]]` (std's `impl [type T:
/// PartialEq; const N]`, whose `b: [T; N]` is the argument's position), and
/// the argument of a member reached through a bound (`m.matches([[1, 2], [3,
/// 4]])` in a generic `check`) — met the callee's binders unbound, so its
/// inner (or whole) literal rendered `vec![..]` and rustc refused it. The
/// operator's and the dispatched call's arguments are now positioned under
/// the instance's binding, as a direct call's are.
#[test]
fn f131_an_array_literal_against_a_generic_callees_binders_builds_the_array_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f131_array_literal_generic_callee.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/array_literal_generic_callee.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an array literal against a generic callee's `[T; N]` must build the array"
    );
}

/// F133: a fixed array of closures held in an aggregate — `struct Callbacks {
/// fns: [|i32| i32; 2] }` under `[derive(Debug)]`, an enum payload, an
/// `Option` and a `List` of such arrays, one past the inline threshold — was
/// refused natively ("which has no reference equality — `Option` and `List`
/// of one do"): the emitted aggregate's equality had no impl for `[Rc<dyn
/// Fn>; N]`. `vilan_rt::ReferenceEq` now covers a fixed array (inline and
/// heap) element by element, and an enum's equality leg compares a payload
/// slot through the reference it binds — an `Option` of a closure in a
/// payload had been a rustc refusal (`&Option<..>: ReferenceEq`). A shape
/// with no impl (a tuple of three holding a closure, since F136 admitted a
/// map) is still refused by name.
#[test]
fn f133_an_array_of_closures_in_an_aggregate_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f133_closure_arrays.vl";
    std::fs::write(staged.join(file), include_str!("native/closure_arrays.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an array of closures held in an aggregate must build natively"
    );
    let file = "native_probe_f133_closure_triple.vl";
    std::fs::write(
        staged.join(file),
        "import std::io::print;\n\nstruct Row {\n\tentry: (str, i32, |i32| i32),\n}\n\nfun main() {\n\tlet row = Row { entry = (\"inc\", 1, |x: i32| x + 1) };\n\tlet (name, _, run) = row.entry;\n\tprint(name);\n\tprint(run(1));\n}\n",
    )
    .expect("write the probe program");
    match compare(&staged, file) {
        Verdict::Refused(message) => assert!(
            message.contains("which has no reference equality")
                && message.contains("a map and a key-closure pair of one do"),
            "refused, but not by this name: {message}"
        ),
        other => {
            panic!("a tuple of three holding a closure must be refused by name, was {other:?}")
        }
    }
}

/// F136: an aggregate holding a MAP of closures — a handler table, `struct
/// Table { handlers: HashMap<str, |i32| i32> }`, an enum payload, an
/// `Option` and a `List` of such maps, a map of `Option`s of closures — and a
/// `(str, closure)` pair were refused natively by name ("which has no
/// reference equality"): `vilan_rt::ReferenceEq` had no impl for
/// `vilan_rt::Map` or its `(key, value)` entry. The map compares as std's
/// `HashMap` equality does (the same keys, order-insensitive), each value by
/// reference, and the entry's key by value.
#[test]
fn f136_a_map_of_closures_in_an_aggregate_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f136_map_of_closures.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/map_of_closures_in_an_aggregate.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a map of closures held in an aggregate must build natively"
    );
}

/// F137: a GENERIC enum's derived `PartialEq` (`[derive(PartialEq)] enum
/// Slots<T> { Full(List<T>), Empty }`, then `s == t`) was refused natively
/// "a generic type instantiated at `any`": the generator's body matches the
/// tuple literal `(self, other)`, which records no type, so each variant
/// pattern read the enum's arguments off the declaration's own parameters,
/// which the impl's substitution does not bind. The analyzer's record was
/// absent, not open (the item's bisect): the native emitter now types a
/// tuple literal subject by its elements' settled types. Two parameters, a
/// nested generic payload, and a generic function's own `match` over a tuple
/// literal of generic enums.
#[test]
fn f137_a_generic_enums_derived_equality_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f137_generic_enum_derived_equality.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/generic_enum_derived_equality.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a generic enum's derived equality must build natively at the site's argument"
    );
}

/// B605: a generic function returning an object built over its own
/// parameter — `pipe_of<P>(value: dyn Source<Option<P>>): dyn Pipe<Option<P>>
/// { value.derive(|v| v) }` — was refused natively "a value of an unbound
/// generic type parameter (parameter 1 of `pipe_of`)". The call's object
/// result (`pipe_of(a).effect(..)`) was read at its record, which names the
/// callee's `P` (an object type counted as closed whatever its arguments),
/// and the argument erased into `dyn Source<Option<P>>` built its table at
/// the parameter's own `P`. Both now read the call's binding: two instances
/// (`P = str`, `P = i32`) and a generic `derive` to a concrete pipe.
#[test]
fn b605_a_generic_function_over_a_dyn_pipe_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b605_generic_dyn_pipe.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/generic_dyn_pipe.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a generic `dyn Pipe` must build and answer the same natively"
    );
}

/// B606: a mirrored store's handle as a `dyn Source` — `let motd: dyn
/// Source<Option<str>> = g.motd()` — was refused natively "`attach_observer`
/// through a `dyn` object on `RemoteStoreSome_…` (the implementation takes 3
/// parameters where the declaration takes 5)". The object table forwarded the
/// declaration's parameters positionally; it now forwards each hidden context
/// parameter by the context it threads — dropping the two `attach_observer`'s
/// declaration threads and `RemoteStoreSome`'s impl reads none of, and handing
/// `None` (the JS table's `undefined`) for the two safe contexts the `Source`
/// blanket's `start` reads where `Flow::start` threads none.
#[test]
fn b606_a_mirrored_stores_handle_as_a_dyn_source_builds_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b606_remote_store_as_dyn_source.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/remote_store_as_dyn_source.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a mirrored store's handle as a `dyn Source` must answer the same natively"
    );
}

/// B617: a call through a `dyn` object whose slot runs a blanket impl over a
/// bounded generic. The table's slot is typed by the trait's body-less
/// DECLARATION, which threaded none of the contexts the blanket reads, so the
/// native table handed the blanket `None` (B606's stand-in) where JS passed
/// the value the call threaded: `blanket, no scope` natively, `blanket under s`
/// on JS. The declaration now carries its whole union's hidden parameters; a
/// STRICT reader in the union makes the slot's value bare, and a safe
/// implementation beside it is handed `Some(..)`.
#[test]
fn b617_a_dyn_slot_hands_a_blanket_impl_the_contexts_it_reads() {
    let staged = stage();
    let file = "native_probe_b617_dyn_slot_blanket_context.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/dyn_slot_blanket_context.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a blanket impl run through a `dyn` slot must read the threaded context natively"
    );
}

/// B605 + B606: A153 S2's `states()` — the remote handle telling Pending,
/// Ready, Absent and Failed through `TransientSource::states()`, whose pipes
/// are a generic `combine(..).derive(..)` over the handle as a `dyn Source` —
/// had been held to the JS pin (`reactive_channels`' MIRROR_STATES); it now
/// prints the same bytes natively.
#[test]
fn b606_a_mirrored_stores_states_tell_the_same_on_both_backends() {
    let staged = stage();
    let file = "native_probe_b606_store_mirror_states.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/store_mirror_states.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a mirrored store's `states()` must tell the same natively"
    );
}

/// F91: an `is` capture in a `&&` chain of an `if` CONDITION, read in the
/// BODY — `if held is Some(let name) && name.len() > 0 { print(name) }` — was
/// rustc E0425 natively: the chain emitted the `match` a value position
/// takes, which scopes the capture to its arm. An `if` condition is now a
/// let-chain (`if let Some(name) = .. && (..)`): two captures, a capture right
/// of a plain conjunct, a `||` inside a conjunct, a chain that fails late, an
/// `else if` chain and a capture of a field. The emission pin: no `match`
/// stands in for a condition.
#[test]
fn f91_an_is_capture_in_an_if_conditions_conjunction_reaches_the_body_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f91_is_capture_conjunction_body.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/is_capture_conjunction_body.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a capture left of `&&` in an `if` condition must reach the body natively"
    );
    let main = emitted_main(&staged, file);
    assert!(
        main.contains("if let Some(") && !main.contains("_ => false"),
        "the conditions are let-chains:\n{main}"
    );
}

/// F134: a LITERAL leg (`Some("first") =>`) of a `match` whose subject is a
/// call handing back `Option<&str>` — a payload view, carried through the
/// subject as a reference natively (F21) — emitted `&*__literal0 == "first"`
/// over a `&Rc<str>` binder, which rustc refused (E0277). The literal guard
/// now reaches the `str` through either binder. The native run is held to the
/// answer itself: the JS backend gives it from B577 (fix-51, Order 51), and
/// this pin becomes a `compare` once both are on one tree.
#[test]
fn f134_a_literal_leg_over_a_view_subject_matches_natively() {
    let staged = stage();
    let file = "native_probe_f134_literal_leg_over_a_view_subject.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/literal_leg_over_a_view_subject.vl"),
    )
    .expect("write the probe program");
    let run = run_on(&staged, Some("rust"), file);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "lit\nsecond\nnone\nonly literal\n");
}

/// F122 (array-lengths.md Q12, R-e): a fixed array past 1 KiB keeps its
/// `[T; N]` type and lives on the heap natively (`vilan_rt::HeapArray`) —
/// `mut big = [0; 4000000]` aborted "thread 'main' has overflowed its
/// stack" where JS printed the element. Both sides of the threshold are
/// pinned (`[i32; 256]` and `[str; 64]` inline, `[i32; 257]`, `[u8; 1025]`
/// and `[str; 300]` on the heap), each built, written, copied by value, passed, returned, iterated,
/// held in a struct and printed; the emission pin reads the rendering on
/// each side.
#[test]
fn f122_a_fixed_array_past_one_kib_lives_on_the_heap_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f122_heap_arrays.vl";
    std::fs::write(staged.join(file), include_str!("native/heap_arrays.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a large fixed array must not overflow the native stack"
    );
    let main = emitted_main(&staged, file);
    assert!(
        main.contains("vilan_rt::heap_repeat::<_, 4000000>(")
            && main.contains("vilan_rt::heap_repeat::<_, 257>(")
            && main.contains("vilan_rt::heap_repeat::<_, 300>(")
            && main.contains("std::array::from_fn::<_, 256, _>(")
            && main.contains("std::array::from_fn::<_, 64, _>("),
        "1024 bytes stays inline and 1028 goes to the heap:\n{main}"
    );
}

/// F124 §2.1 (F99's aliasing half; `F99-aliasing-loans.md`): a view binding
/// initialized from another view (`let c: &mut i32 = b;`) was refused by
/// name (F21). In a loan group whose members' live intervals NEST — no
/// ancestor touched while a member lives — the alias is a Rust reborrow
/// (`let c = &mut *b;`), free at run time: an alias of an alias, an alias
/// declared inside a loop, an alias of a struct view, and an alias of a
/// shared view (a copy of the `&`).
#[test]
fn f124_a_nested_loan_group_reborrows_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f124_loans_nested.vl";
    std::fs::write(staged.join(file), include_str!("native/loans_nested.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a nested loan group must build and answer the same natively"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches("= &mut *").count(),
        4,
        "each `&mut` alias is a reborrow of its source, and nothing is boxed:\n{main}"
    );
    assert!(!main.contains("Captured::new"), "{main}");
}

/// F124 §2.2: a loan group whose members INTERLEAVE — the views and their
/// root take turns, which no assignment of Rust lifetimes accepts —
/// promotes its root into the counted cell a captured `mut` binding uses,
/// and each view is a HANDLE on it (`let b = a.clone();`, the same cell):
/// reads and writes through either view and the root, a compound write, a
/// `&mut` callee over a view and over the root, a compound write through a
/// `borrows` call of a view (its value settled before the place borrows),
/// and field writes through handles of a struct root.
/// transparent-references.vl, the corpus program this was for, flips with
/// it (the whole-set sweep).
#[test]
fn f124_an_interleaved_loan_group_shares_one_cell_on_both_backends() {
    let staged = stage();
    let file = "native_probe_f124_loans_interleaved.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/loans_interleaved.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an interleaved loan group must build and answer the same natively"
    );
    let main = emitted_main(&staged, file);
    assert_eq!(
        main.matches("Captured::new(").count(),
        2,
        "the two roots live in cells and the four views are handles on them:\n{main}"
    );
    assert_eq!(
        compare(&staged, "transparent-references.vl"),
        Verdict::Identical
    );
}

/// F124 §2.2's hazard and §2.3's remainder, refused by name: a call handed
/// two loans of one promoted root, one `&mut` (the `&mut` holds the cell
/// for the call, and the other loan would abort the run where JS answers),
/// and an interleaved group whose view projects a field (a handle into part
/// of a cell, a lens this backend has not got).
#[test]
fn f124_two_loans_in_one_call_and_a_projected_interleaved_view_are_refused_by_name() {
    let staged = stage();
    for (file, source, reason) in [
        (
            "native_probe_f124_two_loans.vl",
            "import std::io::print;\n\nfun both(x: &mut i32, y: &mut i32) {\n\tx += 1;\n\ty += 1;\n}\n\nfun main() {\n\tmut a: i32 = 1;\n\tlet b: &mut i32 = &mut a;\n\tlet c: &mut i32 = b;\n\tb = 2;\n\tprint(a);\n\tboth(b, c);\n\tprint(*c);\n}\n",
            "a call handed two loans of one place",
        ),
        (
            "native_probe_f124_projected.vl",
            "import std::io::print;\n\nstruct Point {\n\tx: i32,\n\ty: i32,\n}\n\nfun main() {\n\tmut p = Point { x = 1, y = 2 };\n\tlet b: &mut i32 = &mut p.x;\n\tlet c: &mut i32 = b;\n\tb = 5;\n\tprint(p.y);\n\tc = 6;\n\tprint(*b);\n}\n",
            "an interleaved loan group whose view projects a field",
        ),
    ] {
        std::fs::write(staged.join(file), source).expect("write the probe program");
        match compare(&staged, file) {
            Verdict::Refused(message) => assert!(
                message.contains(reason),
                "{file}: refused, but not by this name: {message}"
            ),
            other => panic!("{file}: must be refused by name, was {other:?}"),
        }
    }
}

/// B628: a generic struct literal with a `None` field beside the field that
/// fixes `T` — refused at its use as `Page<T>` before — answers the same on
/// both backends through `Debug`, `Json` and a swapped field order.
#[test]
fn b628_a_literal_none_field_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_literal_none_field.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/literal_none_field.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a literal's `None` field must type the same natively"
    );
}

/// B627 / std-53's A?1: an expected type reaching a receiver call through a
/// method — a static's impl binder (an internal error on JS before), a derived
/// decode, a free call's own generic, an external member's own length —
/// answers the same on both backends.
#[test]
fn b627_an_expected_type_through_a_receiver_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_expected_type_through_a_receiver.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/expected_type_through_a_receiver.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an expectation through a receiver must bind the same natively"
    );
}

/// B637: an argument at a non-generic parameter — a function's, a method's, a
/// closure's, through a view — directs its receiver call's generic, the same
/// on both backends.
#[test]
fn b637_an_argument_expectation_through_a_receiver_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_argument_expectation_through_a_receiver.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/argument_expectation_through_a_receiver.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "an argument's expectation through a receiver must bind the same natively"
    );
}

/// B639's boundary: a later argument writing a disjoint place of the lent
/// place's root, another binding, or a captured root compiles and answers the
/// same on both backends (the overlapping writes are refused by the checker).
#[test]
fn b639_a_disjoint_write_beside_a_lent_place_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_lent_place_disjoint_write.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/lent_place_disjoint_write.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a disjoint write beside a lent place must answer the same natively"
    );
}

/// papers-54's B?2: a `for` loop whose `next` reads a context — the ambient
/// nursery in a sync `Iterator` (outside a nursery and inside one), a sleep in
/// an awaiting inherent `next` — is handed the threaded context argument at
/// every step on both backends (JS threw a `TypeError`, cargo refused E0061).
#[test]
fn a_for_loops_next_reading_a_context_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_for_in_context_next.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/for_in_context_next.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a for loop's context-reading `next` must answer the same natively"
    );
}

/// M165: an `[rpc]` body that throws answers its call with a `Remote` error
/// naming the method and the message on both backends — the client's awaited
/// call is rejected, never parked — and the service answers the next call.
#[test]
fn m165_an_rpc_body_that_throws_answers_its_call_on_both_backends() {
    let staged = stage();
    let file = "native_probe_rpc_body_throws.vl";
    std::fs::write(staged.join(file), include_str!("native/rpc_body_throws.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a thrown rpc body must answer its call the same natively"
    );
}

/// B626: a module scalar read only through a view — a `const let`, a `let`, a
/// `mut` written through `&mut`, a read inside a closure — answers the same on
/// both backends (JS shook the binding out and threw `ReferenceError`).
#[test]
fn b626_a_module_scalar_read_only_through_a_view_answers_on_both_backends() {
    let staged = stage();
    let file = "native_probe_module_scalar_view.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/module_scalar_view.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, file),
        Verdict::Identical,
        "a module scalar read through a view must be declared on JS"
    );
}

/// M166: a derived `FromJson` reads an `Option` field its object leaves out as
/// `None` — the same answer as `null` — so a struct that gains an `Option`
/// field still decodes JSON stored before it. A missing non-`Option` field is
/// still refused by name, a nested `Option<Option<..>>` reads absent and `null`
/// alike as the outer `None`, and `to_json` still writes `null`.
#[test]
fn m166_a_derived_decoder_reads_an_absent_option_field_as_none_on_both_backends() {
    let staged = stage();
    let file = "native_probe_json_absent_option.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/json_absent_option.vl"),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout,
            concat!(
                "ok 1 <none>\n",
                "ok 2 hi\n",
                "ok 3 <none>\n",
                "err missing field id\n",
                "err expected a string\n",
                "{\"id\":1,\"note\":null}\n",
                "{\"id\":1,\"note\":\"x\"}\n",
                "ok none false {\"depth\":null,\"pair\":null}\n",
                "ok none false {\"depth\":null,\"pair\":null}\n",
                "ok some(some) true {\"depth\":7,\"pair\":[1,2]}\n",
                "true {\"inner\":null}\n",
            ),
            "{backend:?}"
        );
    }
}

/// M165: a `List<any>` bind list holds an `Option`'s payload or NULL and a
/// `bool` as 0 or 1 on both backends — the native backend's `Any::from` and
/// binder already did; JS handed `node:sqlite` the variant's array ("Unknown
/// named parameter '0'") and a JS boolean ("cannot be bound"). Every way a
/// bind list is filled converts: a literal element, a value built in place,
/// an `if` element, a nested `Option`, `push` onto a `List<any>`. `print` and
/// `canonical_hash` still take the `Option` as it is, and a vilan function's
/// `any` parameter receives the payload, as natively.
#[test]
fn m165_a_bind_list_converts_options_and_bools_on_both_backends() {
    let staged = stage();
    let file = "native_probe_db_bind_conversions.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/db_bind_conversions.vl"),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout,
            concat!(
                "literal 1 1\n",
                "none NULL 0\n",
                "deep NULL 1\n",
                "built 4 0\n",
                "branch 1 1\n",
                "pushed 1 1\n",
                "first literal\n",
                "2\n",
                "Some(1)\n",
                "1\n",
                "null\n",
                "false\n",
            ),
            "{backend:?}"
        );
    }
}

/// B721: a typed value at an `any`-typed slot converts at the boundary,
/// element-wise for a list and payload-wise for an option — a `List<str>`
/// variable at std::db's `List<any>` (read again after the call), a
/// `List<Option<i32>>`, a nested `List<List<str>>`, an `Option<str>` at
/// `Option<any>`, a mixed literal, and std's own `Database::migrate`, whose
/// bind list literal goes straight to a host binding. Natively every one was
/// rustc's E0308 (`expected Vec<Any>, found Vec<Rc<str>>`), so no program that
/// migrated built.
#[test]
fn b721_a_typed_value_converts_at_an_any_slot_on_both_backends() {
    let staged = stage();
    let file = "native_probe_typed_values_at_any.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/typed_values_at_any.vl"),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout, "2\n0\n1\n2\n2\n3\n2\n3\ntrue\nfalse\n4\n2\n",
            "{backend:?}"
        );
    }
}

/// M175 + M195 + F149: a `std::db` bind list is a `List<dyn SqlValue>`, and
/// every `SqlValue` type round-trips on both backends — each number width,
/// `str`, `bool`, `Bytes` as a BLOB (a NUL and a high byte inside; natively it
/// was rustc's E0277, and a BLOB column read back as lossy TEXT), an `Option`
/// at depth 1 and 2 — filled by a literal (literal leaves and an operator's
/// result included), `push`, a generic helper (B679's shape: an `Option`
/// through `T` binds its payload on both) and a program's own `SqlValue`
/// newtype; and the `optional_*` readers answer `None` for NULL.
#[test]
fn m175_every_sql_value_round_trips_on_both_backends() {
    let staged = stage();
    let file = "native_probe_db_sql_value.vl";
    std::fs::write(staged.join(file), include_str!("native/db_sql_value.vl"))
        .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout,
            concat!(
                "i8: integer -8\n",
                "u8: integer 200\n",
                "i16: integer -1600\n",
                "u16: integer 60000\n",
                "i32: integer 7\n",
                "u32: integer 4000000000\n",
                "i53: integer 1720656000000\n",
                "u53: integer 9007199254740991\n",
                "usize: integer 3\n",
                "f32: real 0.5\n",
                "f64: real 2.25\n",
                "str: text text\n",
                "true: integer 1\n",
                "false: integer 0\n",
                "bytes: blob 00ff8000\n",
                "some: integer 11\n",
                "none: null NULL\n",
                "deep: text deep\n",
                "deep none: null NULL\n",
                "literal: integer -13\n",
                "branch: integer 11\n",
                "pushed: real 1.5\n",
                "generic: integer 11\n",
                "user: text u-1\n",
                "4\n",
                "true\n",
                "74657874\n",
                "None\n",
                "None\n",
                "None\n",
                "None\n",
                "true\n",
                "true\n",
                "Some(11)\n",
                "Some(11)\n",
                "Some(11.0)\n",
                "Some(\"text\")\n",
                "2\n",
            ),
            "{backend:?}"
        );
    }
}

/// M195: a `Bytes` binds as a BLOB and reads back through `Row::bytes` as
/// the bytes bound on both backends — a NUL and a high byte inside, an empty
/// buffer, `typeof` blob, a BLOB as a `WHERE` parameter — and a TEXT column
/// read through `bytes` is its UTF-8 (SQLite's `CAST(value AS BLOB)`).
/// Natively the bind was rustc's E0277 (`vilan_rt::Any` had no BLOB arm) and
/// a BLOB column read back as lossy TEXT.
#[test]
fn m195_a_blob_round_trips_on_both_backends() {
    let staged = stage();
    let file = "native_probe_db_blob.vl";
    std::fs::write(staged.join(file), include_str!("native/db_blob.vl"))
        .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout, "blob blob 5 00ff800007\nempty blob 0 \ntext text 6 68c3a96c6c6f\nblob\n",
            "{backend:?}"
        );
    }
}

/// F149 (ruling S5): a typed column reader refuses a NULL on both backends —
/// a panic naming the column, the reader and its `optional_` door, at the
/// reader's CALL (the readers are `[track_caller]`). JS answered the host's
/// `null` behind an `i32`/`str`, and natively `0`/`""`. One program per
/// reader family: the number readers, the text reader and the BLOB reader
/// are three different native arms.
#[test]
fn f149_a_typed_reader_refuses_a_null_naming_the_column_on_both_backends() {
    let staged = stage();
    for reader in ["integer", "real", "text", "bytes"] {
        let file = format!("native_probe_db_null_{reader}.vl");
        let source = format!(
            "import std::db::Database;\n\
             \n\
             fun main() {{\n\
             \tlet db = Database::open(\":memory:\");\n\
             \tdb.exec(\"CREATE TABLE t (a TEXT, gap)\");\n\
             \tlet none: Option<i32> = None;\n\
             \tdb.prepare(\"INSERT INTO t VALUES (?, ?)\").run([\"x\", none]);\n\
             \tlet row = db.prepare(\"SELECT a, gap FROM t\").first([]).unwrap();\n\
             \tprint(row.text(\"a\"));\n\
             \tlet _ = row.{reader}(\"gap\");\n\
             \tprint(\"unreachable\");\n\
             }}\n"
        );
        std::fs::write(staged.join(&file), &source).expect("write the probe program");
        let site = site_of(&file, &source, "let _ = row.", &format!("{reader}(\"gap"));
        let expected = format!(
            "panicked at {site}: std::db: column 'gap' is NULL (or not in the row) and \
             `Row::{reader}` reads a value; read a nullable column with \
             `Row::optional_{reader}`"
        );
        for backend in [None, Some("rust")] {
            let run = run_on(&staged, backend, &file);
            assert_eq!(run.code, Some(1), "{reader} {backend:?}: {}", run.stderr);
            assert_eq!(run.stdout, "x\n", "{reader} {backend:?}");
            assert!(
                run.stderr.contains(&expected),
                "{reader} {backend:?}: expected {expected:?} in:\n{}",
                run.stderr
            );
        }
    }
}

/// F149: the `optional_*` readers are a nullable column's door on both
/// backends — `None` for NULL and for a column the row does not have, `Some`
/// for a value, at every reader (`optional_bytes` included).
#[test]
fn f149_the_optional_readers_answer_none_for_null_on_both_backends() {
    let staged = stage();
    let file = "native_probe_db_optional_readers.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/db_optional_readers.vl"),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout,
            concat!(
                "nulls\nNone\nNone\nNone\nNone\nnone\ntrue\nNone\n",
                "values\nSome(4)\nSome(1720656000000)\nSome(2.5)\nSome(\"x\")\n00ff\nfalse\nNone\n",
            ),
            "{backend:?}"
        );
    }
}

/// M175: a scalar leaf — a literal, an operator's result — erases into a
/// trait object where it lands, as a local already did, on both backends:
/// in a list literal, at an annotated `let`, through `push`. JS stored the
/// bare value (`Cannot read properties of undefined`), and natively rustc
/// refused it (E0308, E0599). `[id, 1.5, "label"]` at a `List<dyn SqlValue>`
/// is the shape every bind list has.
#[test]
fn m175_a_scalar_leaf_erases_into_a_trait_object_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_dyn_scalar_leaves.vl"),
        include_str!("native/dyn_scalar_leaves.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_dyn_scalar_leaves.vl"),
        Verdict::Identical,
        "a scalar leaf at a trait-object position must erase on both backends"
    );
}

/// B724: a closure that captures a VIEW parameter builds natively and leaves
/// the caller's place as the JS backend does — a `&mut` parameter written
/// through a closure handed to `map`, through a closure kept in a local and
/// called between direct writes, through a `&mut self` method's closure, past
/// an early return, and handed on to another `&mut` callee; and a `&`
/// parameter read inside a closure. Natively the first was rustc's E0525 (the
/// closure `FnMut` where every closure is an `Rc<dyn Fn>`) and every one a
/// borrow that must outlive `'static`.
#[test]
fn b724_a_closure_captures_a_view_parameter_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_view_parameter_captures.vl"),
        include_str!("native/view_parameter_captures.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_view_parameter_captures.vl"),
        Verdict::Identical,
        "a closure capturing a view parameter must build and write back on both backends"
    );
}

/// B720: a closure whose body builds a variant that fixes only SOME of its
/// enum's parameters (`|found| Ok(found)`, which says nothing of `E`) is typed
/// at the call's position natively — `Result` through `map_or` with an `Err`
/// fallback, a body with both arms, a user enum of two parameters, and a
/// closure binding with its type written. The analyzer records such a
/// variant's enum with its arguments ERASED, which the emitter read as closed
/// and wrote as `Result<>` (rustc E0107).
#[test]
fn b720_a_closure_building_a_partial_variant_is_typed_at_its_position_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_partial_variant_closures.vl"),
        include_str!("native/partial_variant_closures.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_partial_variant_closures.vl"),
        Verdict::Identical,
        "a closure building a partial variant must take its position's type on both backends"
    );
}

/// M185: `std::image` prints the same pixels on both backends — the point of
/// running ONE codec core (`vilan-image`) natively through `vilan-rt-image` and
/// on node as its wasm32 build. Decode and sniff, the pixel limit's sentence,
/// every `Fit` (an upscale, a downscale, `Contain`'s rounding, `Cover`'s centred
/// window, a zero side), crop clamping, `rgba()` as a copy, an encode -> decode
/// round trip per format with its byte count (JPEG too: the encoder is integer
/// arithmetic, so even the lossy bytes agree), and the refusals. And the
/// manifest of the program names the image crate — the reach recorded.
#[test]
fn m185_image_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_image.vl";
    std::fs::write(staged.join(file), include_str!("native/image.vl"))
        .expect("write the probe program");
    let mut outputs = Vec::new();
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        outputs.push(run.stdout);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "node and native print different pixels"
    );
    assert_eq!(
        outputs[0],
        concat!(
            "png\n",
            "none\n",
            "decoded 2x2 ff0000ff00ff00ff0000ffffffffff80\n",
            "2 x 2 exceeds the 3-pixel limit\n",
            "not a PNG, JPEG, WebP or GIF\n",
            "fill 1x1 1x1 6d6d6ddf\n",
            "fill 5x3 5x3 ff0000fcff1800ff878700ff0af700ff00ff00ff8c008cff7d117df96d6d6ddf5ae25ac549ff49b30000ffff000afff34e4effb8ffd2ff7dffffff53\n",
            "contain 4x3 0f13c3ff4913b0ff89139affc31387ff0f64c3ff4964b0ff89649affc36487ff0fb5c3ff49b5b0ff89b59affc3b587ff\n",
            "cover 3x3 2d13b9ff6913a5ffa51391ff2d64b9ff6964a5ffa56491ff2db5b9ff69b5a5ffa5b591ff\n",
            "zero side 1x2 692aa5ff699ea5ff\n",
            "crop 2x2 b4a08cffd2a082ffb4c88cffd2c882ff\n",
            "crop outside 0x2 \n",
            "7 255\n",
            "png png 86 bytes\n",
            "png 2x2 ff0000ff00ff00ff0000ffffffffff80\n",
            "webp webp 202 bytes\n",
            "webp 2x2 ff0000ff00ff00ff0000ffffffffff80\n",
            "jpeg jpeg 657 bytes\n",
            "jpeg 8x6 0200c5ff1e00c0ff3c00b4ff5b00a7ff7800a0ff970096ffb70088ffd10082ff0327c6ff1d28c0ff3e27b3ff5b26a8ff7928a1ff972795ffb72588ffd12883ff0051c4ff1a53beff3b52b0ff5951a6ff77529fff945194ffb45086ffce5381ff0378c8ff1c7ac2ff3d79b7ff5a78aaff787aa3ff967998ffb6778affd17985ff009dc6ff1ba0c1ff3a9eb5ff599da8ff77a0a2ff959f97ffb49e89ffcfa084ff06c8caff20c9c4ff40c9b9ff5fc7acff7cc9a5ff9ac89affb9c78cffd4c987ff\n",
            // M190: transparency flattened onto black — the half-transparent white
            // pixel comes back grey.
            "jpeg alpha jpeg 706 bytes\n",
            "jpeg alpha 2x2 f00400ff04ff00ff0609ffff787f91ff\n",
            "gif refused: GIF cannot be encoded\n",
            "15 bytes are not 2 x 2 RGBA pixels (16 bytes)\n",
        )
    );
    let manifest = std::fs::read_to_string(
        staged
            .join("dist")
            .join("native")
            .join("native_probe_image")
            .join("Cargo.toml"),
    )
    .expect("read the generated manifest");
    assert!(
        manifest.contains("vilan-rt-image")
            && !manifest.contains("vilan-rt-sqlite")
            && !manifest.contains("vilan-rt-crypto"),
        "a program reaching `std::image` names the image crate, and only it:\n{manifest}"
    );
    for package in vilan_rust::IMAGE_OPTIMIZED_PACKAGES {
        assert!(
            manifest.contains(&format!("[profile.dev.package.{package}]\nopt-level = 3")),
            "the codec's `{package}` is optimized in the dev profile:\n{manifest}"
        );
    }
}

/// M190: a `resized` result over the 50,000,000-pixel limit is an `Err`
/// naming both sizes — the owner's ruling, as `decode`'s limit is — on both
/// backends, while a `Contain` into a box far past the limit whose result is
/// small (4 x 3 into 100,000 x 1 is 1 x 1) is fine.
#[test]
fn m190_a_resize_past_the_pixel_limit_is_an_err_on_both_backends() {
    let staged = stage();
    let file = "native_probe_image_resize_cap.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/image_resize_cap.vl"),
    )
    .expect("write the probe program");
    let expected = "1 x 1\na 100000 x 100000 result exceeds the 50,000,000-pixel limit\n";
    let native = run_on(&staged, Some("rust"), file);
    assert_eq!(native.stdout, expected, "{}", native.stderr);
    assert_eq!(native.code, Some(0), "{}", native.stderr);
    let javascript = run_on(&staged, None, file);
    assert_eq!(javascript.stdout, expected, "{}", javascript.stderr);
    assert_eq!(javascript.code, Some(0), "{}", javascript.stderr);
}

/// M185: every package the generated manifest optimizes for an image program
/// is in the graph `vilan-image` resolves to — read off this workspace's
/// lockfile, which pins the same `image` the generated project resolves. A name
/// outside the graph would make cargo warn "profile package spec … did not
/// match any packages" in every image build.
#[test]
fn m185_the_optimized_image_packages_are_the_codecs_own_graph() {
    let lock =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock"))
            .expect("read Cargo.lock");
    // name -> the names it depends on (a `dependencies` entry may carry a
    // version after a space when two versions of one crate are locked).
    let mut graph: std::collections::HashMap<String, Vec<String>> = Default::default();
    for package in lock.split("[[package]]").skip(1) {
        let name = package
            .lines()
            .find_map(|line| line.strip_prefix("name = \""))
            .and_then(|rest| rest.strip_suffix('"'))
            .expect("a locked package has a name")
            .to_string();
        let dependencies: Vec<String> = package
            .split_once("dependencies = [")
            .map(|(_, rest)| rest.split(']').next().unwrap_or(""))
            .unwrap_or("")
            .lines()
            .filter_map(|line| line.trim().strip_prefix('"'))
            .map(|entry| {
                entry
                    .trim_end_matches(['"', ','])
                    .split(' ')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        graph.entry(name).or_default().extend(dependencies);
    }
    let mut reached = std::collections::BTreeSet::new();
    let mut pending = vec!["vilan-image".to_string()];
    while let Some(name) = pending.pop() {
        if reached.insert(name.clone()) {
            pending.extend(graph.get(&name).cloned().unwrap_or_default());
        }
    }
    for package in vilan_rust::IMAGE_OPTIMIZED_PACKAGES {
        assert!(
            reached.contains(*package),
            "`{package}` is optimized for image programs but is not in vilan-image's graph: \
             {reached:?}"
        );
    }
}

/// M181: `std::url`'s percent-encoding pair answers the same bytes on both
/// backends — `encodeURIComponent` and the total decoder (the host's
/// `decodeURIComponent` per run of escapes) on node, `vilan_rt::url`'s
/// hand-written twins natively. The table (`native/url.vl`) is the design's
/// (`proposal/percent-encoding.md` §3): ASCII, spaces, the unreserved and the
/// reserved sets, multi-byte UTF-8, a lone `%`, a truncated `%2`, `%G1`, `%FF`
/// alone, runs that are not UTF-8 as a whole (truncated, overlong, a
/// surrogate, past U+10FFFF), lower-case hex, and the empty string — and every
/// input round-trips.
#[test]
fn m181_percent_encoding_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_url.vl";
    std::fs::write(staged.join(file), include_str!("native/url.vl"))
        .expect("write the probe program");
    let mut outputs = Vec::new();
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        outputs.push(run.stdout);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "node and native encode or decode differently"
    );
    assert_eq!(
        outputs[0],
        concat!(
            "[] encode=[] decode=[]\n",
            "[plain-ASCII_text.0123] encode=[plain-ASCII_text.0123] decode=[plain-ASCII_text.0123]\n",
            "[two words] encode=[two%20words] decode=[two words]\n",
            "[unreserved !~*'()] encode=[unreserved%20!~*'()] decode=[unreserved !~*'()]\n",
            "[reserved ;/?:@&=+$,#[]%\"<>\\^`{|}] encode=[reserved%20%3B%2F%3F%3A%40%26%3D%2B%24%2C%23%5B%5D%25%22%3C%3E%5C%5E%60%7B%7C%7D] decode=[reserved ;/?:@&=+$,#[]%\"<>\\^`{|}]\n",
            "[café] encode=[caf%C3%A9] decode=[café]\n",
            "[日本語] encode=[%E6%97%A5%E6%9C%AC%E8%AA%9E] decode=[日本語]\n",
            "[emoji 😀] encode=[emoji%20%F0%9F%98%80] decode=[emoji 😀]\n",
            "[hello%20world] encode=[hello%2520world] decode=[hello world]\n",
            "[caf%C3%A9] encode=[caf%25C3%25A9] decode=[café]\n",
            "[caf%c3%a9] encode=[caf%25c3%25a9] decode=[café]\n",
            "[%F0%9F%98%80] encode=[%25F0%259F%2598%2580] decode=[😀]\n",
            "[100%] encode=[100%25] decode=[100%]\n",
            "[%] encode=[%25] decode=[%]\n",
            "[%2] encode=[%252] decode=[%2]\n",
            "[%G1] encode=[%25G1] decode=[%G1]\n",
            "[%zz%20] encode=[%25zz%2520] decode=[%zz ]\n",
            "[%FF] encode=[%25FF] decode=[%FF]\n",
            "[%41%FF] encode=[%2541%25FF] decode=[%41%FF]\n",
            "[%41%FF then %41] encode=[%2541%25FF%20then%20%2541] decode=[%41%FF then A]\n",
            "[%C3] encode=[%25C3] decode=[%C3]\n",
            "[%C3x%A9] encode=[%25C3x%25A9] decode=[%C3x%A9]\n",
            "[%C0%80] encode=[%25C0%2580] decode=[%C0%80]\n",
            "[%ED%A0%80] encode=[%25ED%25A0%2580] decode=[%ED%A0%80]\n",
            "[%F4%90%80%80] encode=[%25F4%2590%2580%2580] decode=[%F4%90%80%80]\n",
            "[a%2Fb%3Fc%3Dd] encode=[a%252Fb%253Fc%253Dd] decode=[a/b?c=d]\n",
            "round trips 26 of 26\n",
        )
    );
}

/// Runs one `native/` probe on both backends and answers node's stdout after
/// asserting the native leg printed the same bytes and both exited 0.
fn identical_probe(file: &str, source: &str) -> String {
    let staged = stage();
    std::fs::write(staged.join(file), source).expect("write the probe program");
    let mut outputs = Vec::new();
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        outputs.push(run.stdout);
    }
    assert_eq!(outputs[0], outputs[1], "node and native print differently");
    outputs.swap_remove(0)
}

/// F156: `str::index_of`/`last_index_of` count UTF-16 code units on both
/// backends — through `é`, `ö` and a surrogate-pair emoji, absence, an empty
/// needle at either end, and the index fed back into `substring` — and
/// `Instant::to_iso` is `toISOString()` byte for byte, from the epoch out to
/// the expanded years at both ends of the `Date` range (`native/index_and_iso.vl`).
#[test]
fn f156_index_of_and_to_iso_are_identical_on_both_backends() {
    let printed = identical_probe(
        "native_probe_index_and_iso.vl",
        include_str!("native/index_and_iso.vl"),
    );
    assert_eq!(
        printed,
        concat!(
            "[wörld] first=6 last=15\n",
            "[😀] first=12 last=12\n",
            "[h] first=0 last=0\n",
            "[d] first=10 last=19\n",
            "[zz] first=none last=none\n",
            "[] first=0 last=20\n",
            "😀 wörld\n",
            "empty: 0 0 none\n",
            "0 1970-01-01T00:00:00.000Z\n",
            "1700000000000 2023-11-14T22:13:20.000Z\n",
            "-1 1969-12-31T23:59:59.999Z\n",
            "-1000000000000 1938-04-24T22:13:20.000Z\n",
            "951782400000 2000-02-29T00:00:00.000Z\n",
            "1709251199999 2024-02-29T23:59:59.999Z\n",
            "-62167219200000 0000-01-01T00:00:00.000Z\n",
            "-62167219200001 -000001-12-31T23:59:59.999Z\n",
            "253402300799999 9999-12-31T23:59:59.999Z\n",
            "253402300800000 +010000-01-01T00:00:00.000Z\n",
            "8640000000000000 +275760-09-13T00:00:00.000Z\n",
            "-8640000000000000 -271821-04-20T00:00:00.000Z\n",
        )
    );
}

/// F156: `std::fs`'s options-object calls — `create_dir_all` (twice),
/// `scan_dir`, `read_dir_all`, `copy_dir`'s merge into an existing tree and
/// into a fresh deep path, and `remove_dir_all` over a file, a missing path and
/// a tree — leave the same tree and print the same lines on both backends
/// (`native/fs_options.vl`). The failures and the symlink cases are
/// `vilan_rt::fs`'s unit tests: a vilan program cannot catch the throw.
#[test]
fn f156_fs_options_calls_are_identical_on_both_backends() {
    let printed = identical_probe(
        "native_probe_fs_options.vl",
        include_str!("native/fs_options.vl"),
    );
    assert_eq!(
        printed,
        concat!(
            "made: true\n",
            "scan src:\n",
            "  a.txt dir=false file=true link=false\n",
            "  sub dir=true file=false link=false\n",
            "all: a.txt sub sub/b.txt sub/deeper\n",
            "copied a: A\n",
            "copied b: B\n",
            "extra: kept\n",
            "fresh: one one/two one/two/a.txt one/two/sub one/two/sub/b.txt one/two/sub/deeper\n",
            "scan src after:\n",
            "  sub dir=true file=false link=false\n",
            "gone: true\n",
        )
    );
}

/// B788: arms (and list elements) that are all unsuffixed literals, one with a
/// fraction, are `f64` together — as an argument, as an unannotated `let`, in
/// a `match` and a list — and natively the integer literal is emitted as a
/// float: `/ 4` over the chosen `1` divides to `0.25`, not to an integer `0`.
/// An `f32` parameter still makes them `f32`.
#[test]
fn b788_mixed_literal_arms_are_floats_on_both_backends() {
    let printed = identical_probe(
        "native_probe_b788_literal_arms.vl",
        concat!(
            "import std::io::print;\n",
            "fun take(x: f64) { print(i\"{x / 4}\"); }\n",
            "fun take32(x: f32) { print(i\"{x / 4}\"); }\n",
            "fun main() {\n",
            "\tlet c = true;\n",
            "\tlet d = false;\n",
            "\ttake(d then 0.5 else 1);\n",
            "\ttake(c then 1 else 0.5);\n",
            "\tlet x = d then 0.5 else 1;\n",
            "\tprint(i\"{x / 4}\");\n",
            "\tlet y = match c {\n",
            "\t\ttrue => 3,\n",
            "\t\tfalse => 0.5,\n",
            "\t};\n",
            "\tprint(i\"{y / 4}\");\n",
            "\tlet xs = [1, 0.5];\n",
            "\tprint(i\"{xs[0] / 4}\");\n",
            "\ttake32(c then 1 else 0.5);\n",
            "}\n",
        ),
    );
    assert_eq!(printed, "0.25\n0.25\n0.25\n0.75\n0.25\n0.25\n");
}

/// F156: `std::binary`'s `f64`s go through a `DataView` over a scratch
/// buffer, natively `vilan_rt::bytes::DataView` — the same little-endian bytes
/// and the same values back on both backends (`native/binary_f64.vl`).
#[test]
fn f156_binary_doubles_are_identical_on_both_backends() {
    let printed = identical_probe(
        "native_probe_binary_f64.vl",
        include_str!("native/binary_f64.vl"),
    );
    assert!(
        printed.starts_with("070000000000000000000000000000000000f83f"),
        "{printed}"
    );
    assert!(printed.ends_with("same=true\n"), "{printed}");
}

/// F158: `std::base64::encode`/`decode` (standard, padded, strict) and
/// `JsonValue::keys` print the same lines on both backends
/// (`native/base64_and_keys.vl`): every length mod 3 and all 256 byte values
/// round-trip to node's own encodings, fourteen malformed texts are `None`,
/// and the keys of an object come in insertion order while an array, a
/// string, a number, `null` and a missing field have none.
#[test]
fn f158_base64_and_json_keys_are_identical_on_both_backends() {
    let printed = identical_probe(
        "native_probe_base64_and_keys.vl",
        include_str!("native/base64_and_keys.vl"),
    );
    for line in [
        "foobar -> Zm9vYmFy -> [666f6f626172]\n",
        "héllo 😀 -> aMOpbGxvIPCfmIA= -> [68c3a96c6c6f20f09f9880]\n",
        "every byte back: true\n",
        "Zh== -> none\n",
        "Zm9= -> none\n",
        "keys: b,a,c,é\n",
        "nested: z,y\n",
        "array: 0\n",
        "missing: 0\n",
    ] {
        assert!(printed.contains(line), "{line:?} missing from:\n{printed}");
    }
    assert_eq!(printed.matches(" -> none\n").count(), 14, "{printed}");
}

/// A179: `std::rpc::dial_within` answers the same on both backends over
/// hand-written dials (`native/dial_within.vl`) — a dial that wins with `Ok`
/// and one that wins with its own `Err`, a deadline that beats a minute-long
/// dial (the nursery cancels it, and joins it, so a dial left running would
/// hold the line back by that minute), a deadline already past — and the two
/// new `RpcError` arms `Debug`-render, compare and encode as the others. The
/// WebSocket dial's own cancel orderings are `dial_cancel.rs`'s, on node and
/// natively (F1 S1b).
#[test]
fn a179_dial_within_answers_the_same_on_both_backends() {
    let staged = stage();
    let file = "native_probe_dial_within.vl";
    std::fs::write(staged.join(file), include_str!("native/dial_within.vl"))
        .expect("write the probe program");
    let mut outputs = Vec::new();
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        outputs.push(run.stdout);
    }
    assert_eq!(outputs[0], outputs[1], "node and native answer differently");
    assert_eq!(
        outputs[0],
        concat!(
            "wins ok 7\n",
            "refused err RpcError::Unavailable\n",
            "hung err RpcError::Timeout\n",
            "past err RpcError::Timeout\n",
            "RpcError::Timeout true \"Timeout\"\n",
            "RpcError::Cancelled false \"Cancelled\"\n",
            "RpcError::Unavailable false \"Unavailable\"\n",
        )
    );
}

/// M169: `List::position` and `Iterator::position` answer the index of the
/// first element a predicate holds for — over a struct's field, which
/// `index_of` (equality on the whole element) cannot ask — or `None`, and stop
/// calling the predicate at the hit; the iterator form counts from where the
/// iterator stands (`skip(1)` first).
#[test]
fn m169_position_finds_the_first_match_on_both_backends() {
    let staged = stage();
    let file = "native_probe_list_position.vl";
    std::fs::write(staged.join(file), include_str!("native/list_position.vl"))
        .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout, "1\n0\ntrue\ntrue\n1 after 2\n2\n1\ntrue\n",
            "{backend:?}"
        );
    }
}

/// M168: `ServerBuilder::host(addr)` binds that one address on both backends —
/// node's `listen(port, host, cb)`, natively the same bind — where a server
/// with no `host` listens on every interface. The witness is a loopback
/// address that is NOT `127.0.0.1` (Linux routes all of `127.0.0.0/8` to the
/// loopback device, so `127.0.0.2` binds): bound there, the server answers on
/// `127.0.0.2` and REFUSES a connection on `127.0.0.1`, which a bind to every
/// interface would have accepted. `url()` names the bound address.
#[cfg(target_os = "linux")]
#[test]
fn m168_a_server_bound_to_one_address_answers_there_only_on_both_backends() {
    let staged = stage();
    let program = "native_probe_bound_host.vl";
    std::fs::write(
        staged.join(program),
        concat!(
            "import std::http::{ Response, Server };\n",
            "import std::io::print;\n",
            "\n",
            "fun main() {\n",
            "\tServer::builder()\n",
            "\t\t.port(0)\n",
            "\t\t.host(\"127.0.0.2\")\n",
            "\t\t.on_request(|request| Response::builder().body(\"bound\").build())\n",
            "\t\t.on_start(|server| print(i\"vilan-test-port={server.port()} url={server.url()}\"))\n",
            "\t\t.build()\n",
            "\t\t.start();\n",
            "}\n",
        ),
    )
    .expect("write the probe program");
    let (mut native, mut node) = both_servers(&staged, program);
    for (leg, command) in [("native", &mut native), ("node", &mut node)] {
        let server = ServerUnderTest::spawn(command);
        let port = server.port();
        assert!(
            server
                .announcement
                .ends_with(&format!("url=http://127.0.0.2:{port}/")),
            "{leg}: `url()` names the bound address: {}",
            server.announcement
        );
        let mut stream = std::net::TcpStream::connect(("127.0.0.2", port))
            .unwrap_or_else(|error| panic!("{leg}: the bound address answers: {error}"));
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.2\r\nConnection: close\r\n\r\n")
            .expect("send the request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read the response");
        assert!(
            response.starts_with("HTTP/1.1 200") && response.ends_with("bound"),
            "{leg}: the handler answers on the bound address: {response:?}"
        );
        let elsewhere = std::net::TcpStream::connect(("127.0.0.1", port));
        assert!(
            elsewhere.is_err(),
            "{leg}: a server bound to 127.0.0.2 must not accept on 127.0.0.1"
        );
    }
}

/// F163: `Request::peer_address` answers the connection's remote end as node's
/// `request.socket.remoteAddress` spells it, on both backends, for each bind
/// the native server shares with node: `127.0.0.1` (an IPv4 listener sees
/// `127.0.0.1`), `::1` (an IPv6 one sees `::1`), and `::`, the dual-stack
/// listener, where an IPv4 client reads back mapped as `::ffff:127.0.0.1`.
///
/// F164: and a server with NO `host`, which node binds `::` dual-stack (when
/// the machine has IPv6) and the native server now binds the same way — so an
/// IPv4 client reads `::ffff:127.0.0.1` on both and an IPv6 one `::1`, where
/// before the fix the native server took `0.0.0.0`, read the IPv4 client as
/// `127.0.0.1` and refused the IPv6 one.
#[cfg(target_os = "linux")]
#[test]
fn f163_a_requests_peer_address_is_spelled_alike_on_both_backends() {
    let staged = stage();
    let source = include_str!("native/http_peer_address.vl");
    for (host, dial, expected) in [
        (Some("127.0.0.1"), "127.0.0.1", "peer=127.0.0.1"),
        (Some("::1"), "::1", "peer=::1"),
        (Some("::"), "127.0.0.1", "peer=::ffff:127.0.0.1"),
        (Some("::"), "::1", "peer=::1"),
        (None, "127.0.0.1", "peer=::ffff:127.0.0.1"),
        (None, "::1", "peer=::1"),
    ] {
        let program = "native_probe_http_peer_address.vl";
        let host_line = "\t\t.host(\"127.0.0.1\")\n";
        assert!(source.contains(host_line), "the probe's host line moved");
        let rewritten = match host {
            Some(host) => source.replace(host_line, &format!("\t\t.host(\"{host}\")\n")),
            None => source.replace(host_line, ""),
        };
        let host = host.unwrap_or("no host");
        std::fs::write(staged.join(program), rewritten).expect("write the probe program");
        let (mut native, mut node) = both_servers(&staged, program);
        for (leg, command) in [("native", &mut native), ("node", &mut node)] {
            let server = ServerUnderTest::spawn(command);
            let port = server.port();
            let mut stream = std::net::TcpStream::connect((dial, port))
                .unwrap_or_else(|error| panic!("{leg} on {host}: connect: {error}"));
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
                .expect("send the request");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .expect("read the response");
            let body = response
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or_default();
            assert!(
                response.starts_with("HTTP/1.1 200"),
                "{leg} on {host}: {response:?}"
            );
            assert_eq!(body, expected, "{leg} on {host}: the peer address");
        }
    }
}

/// Reads ONE response off a connection that may stay open (F152): the head,
/// then the body by the head's own framing — a `Content-Length`, chunks to the
/// zero-size one, or (with neither, on an answer that closes) the rest of the
/// stream; a head with neither on a kept connection has no body (`HEAD`,
/// `204`). Node's `Date` line is dropped — the one field the two servers cannot
/// agree on — and everything else is answered byte for byte. `pending` carries
/// what one read took past this response.
fn read_kept_response(stream: &mut std::net::TcpStream, pending: &mut Vec<u8>) -> String {
    let mut chunk = [0u8; 4096];
    let mut fill = |pending: &mut Vec<u8>, stream: &mut std::net::TcpStream| -> bool {
        let count = stream.read(&mut chunk).expect("read the response");
        pending.extend_from_slice(&chunk[..count]);
        count > 0
    };
    let head_end = loop {
        if let Some(at) = pending.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        if !fill(pending, stream) {
            return String::from_utf8_lossy(&std::mem::take(pending)).into_owned();
        }
    };
    let head = String::from_utf8_lossy(&pending[..head_end]).into_owned();
    let lower = head.to_ascii_lowercase();
    let body_end = if let Some(line) = lower
        .lines()
        .find(|line| line.starts_with("content-length:"))
    {
        let length: usize = line["content-length:".len()..]
            .trim()
            .parse()
            .expect("a numeric length");
        while pending.len() < head_end + length {
            assert!(fill(pending, stream), "the body ended short: {head}");
        }
        head_end + length
    } else if lower.contains("\r\ntransfer-encoding: chunked\r\n") {
        loop {
            if let Some(at) = pending[head_end..]
                .windows(5)
                .position(|window| window == b"0\r\n\r\n")
            {
                break head_end + at + 5;
            }
            assert!(
                fill(pending, stream),
                "the chunked body ended short: {head}"
            );
        }
    } else if lower.contains("\r\nconnection: close\r\n") {
        while fill(pending, stream) {}
        pending.len()
    } else {
        head_end
    };
    let response: Vec<u8> = pending.drain(..body_end).collect();
    String::from_utf8_lossy(&response)
        .split_inclusive("\r\n")
        .filter(|line| !line.starts_with("Date: "))
        .collect()
}

/// F151 + F152 (Order 58's S3/S4): the two servers answer the SAME BYTES, less
/// node's `Date`, for what a persistent connection carries — node's reason
/// phrases (`418 I'm a Teapot`, `413 Payload Too Large`, `422 Unprocessable
/// Entity`, node's `unknown` for a code it does not list), `Connection:
/// keep-alive` with `Keep-Alive: timeout=5`, a `204`, a `HEAD` with no body and
/// no length, a stream sent `Transfer-Encoding: chunked`, and a program's own
/// `Connection: close` — all NINE over one connection, which is itself the
/// claim that the connection is kept — then HTTP/1.0 (ended by the close, no
/// length) and a client's `Connection: close` on connections of their own, and
/// node's `408` bytes for a head that misses the program's 400 ms
/// `headers_timeout`.
///
/// The header comparison is whole and ordered: node writes the program's
/// fields, then `Connection`/`Keep-Alive`, then the framing, and the native
/// server writes them in that order. The 408's TIMING is not compared — node
/// sweeps for expired requests on an interval (`std::http` sets it to half the
/// deadline) where the native server checks every turn — only that it lands
/// after the deadline and well before a liveness bound.
#[test]
fn f152_a_kept_connection_answers_the_same_bytes_on_both_backends() {
    let staged = stage();
    let program = "native_probe_http_keep_alive.vl";
    std::fs::write(
        staged.join(program),
        include_str!("native/http_keep_alive.vl"),
    )
    .expect("write the probe program");
    let (mut native, mut node) = both_servers(&staged, program);
    let mut transcripts = Vec::new();
    for (leg, command) in [("native", &mut native), ("node", &mut node)] {
        let server = ServerUnderTest::spawn(command);
        let port = server.port();
        let mut transcript = Vec::new();
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))
            .unwrap_or_else(|error| panic!("{leg}: connect: {error}"));
        let mut pending = Vec::new();
        for request in [
            "GET /ok HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /teapot HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /too-large HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /unprocessable HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /unlisted HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /empty HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /stream HTTP/1.1\r\nHost: a\r\n\r\n",
            "HEAD /ok HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET /close HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            stream.write_all(request.as_bytes()).expect("send");
            transcript.push(read_kept_response(&mut stream, &mut pending));
        }
        for request in [
            "GET /ok HTTP/1.0\r\n\r\n",
            "GET /ok HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n",
        ] {
            let mut own = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
            own.write_all(request.as_bytes()).expect("send");
            transcript.push(read_kept_response(&mut own, &mut Vec::new()));
        }
        let mut slow = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let started = std::time::Instant::now();
        slow.write_all(b"GET / HTTP/1.1\r\nHost:")
            .expect("send half a head");
        slow.set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .expect("bound the read");
        let mut timed_out = String::new();
        slow.read_to_string(&mut timed_out)
            .unwrap_or_else(|error| panic!("{leg}: read the 408: {error}"));
        let waited = started.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(350),
            "{leg}: the 408 came before the deadline: {waited:?}"
        );
        transcript.push(timed_out);
        transcripts.push(transcript);
    }
    assert_eq!(
        transcripts[0], transcripts[1],
        "node and native answer different bytes"
    );
    let keep = "Connection: keep-alive\r\nKeep-Alive: timeout=5\r\n";
    let plain = "Content-Type: text/plain\r\n";
    assert_eq!(
        transcripts[0],
        vec![
            format!("HTTP/1.1 200 OK\r\n{plain}{keep}Content-Length: 7\r\n\r\nGET /ok"),
            format!(
                "HTTP/1.1 418 I'm a Teapot\r\n{plain}{keep}Content-Length: 11\r\n\r\nGET /teapot"
            ),
            format!(
                "HTTP/1.1 413 Payload Too Large\r\n{plain}{keep}Content-Length: 14\r\n\r\nGET /too-large"
            ),
            format!(
                "HTTP/1.1 422 Unprocessable Entity\r\n{plain}{keep}Content-Length: 18\r\n\r\n\
                 GET /unprocessable"
            ),
            format!("HTTP/1.1 299 unknown\r\n{plain}{keep}Content-Length: 13\r\n\r\nGET /unlisted"),
            format!("HTTP/1.1 204 No Content\r\n{plain}{keep}\r\n"),
            format!(
                "HTTP/1.1 200 OK\r\n{plain}{keep}Transfer-Encoding: chunked\r\n\r\n\
                 4\r\none \r\n4\r\ntwo \r\n5\r\nthree\r\n0\r\n\r\n"
            ),
            format!("HTTP/1.1 200 OK\r\n{plain}{keep}\r\n"),
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 7\r\n\r\nclosing".to_string(),
            format!("HTTP/1.1 200 OK\r\n{plain}Connection: close\r\n\r\nGET /ok"),
            format!(
                "HTTP/1.1 200 OK\r\n{plain}Connection: close\r\nContent-Length: 7\r\n\r\nGET /ok"
            ),
            "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n".to_string(),
        ]
    );
}

/// A178 S1 + S2: `Length` is data — a number and a `Unit`, or a text — and its
/// operators (`+ - * /` through std's traits), conversions (`as_rem`, `as_px`,
/// `as_dp`) and comparisons (`PartialOrd` across px/rem/dp, structural `==`)
/// answer the same bytes on both backends, a token's `:root` lines included;
/// a `dp` renders in the role it is asked for (S2).
#[test]
fn a178_length_arithmetic_is_identical_on_both_backends() {
    let staged = stage();
    let file = "native_probe_length_arithmetic.vl";
    std::fs::write(
        staged.join(file),
        include_str!("native/length_arithmetic.vl"),
    )
    .expect("write the probe program");
    for backend in [None, Some("rust")] {
        let run = run_on(&staged, backend, file);
        assert_eq!(run.code, Some(0), "{backend:?}: {}", run.stderr);
        assert_eq!(
            run.stdout,
            concat!(
                "px: 8px []\n",
                "rem: 0.375rem []\n",
                "pct: 50% []\n",
                "zero: 0 []\n",
                "same unit: 1.5rem []\n",
                "dp + rem: 0.5625rem []\n",
                "px + dp: 9px []\n",
                "px + rem: calc(8px + 0.5rem) []\n",
                "token * 2: calc(var(--space-4) * 2) [:root{--space-4:1rem}]\n",
                "token + px: calc(var(--space-4) + 1px) [:root{--space-4:1rem}]\n",
                "calc * 2: calc((var(--space-4) + 1px) * 2) [:root{--space-4:1rem}]\n",
                "two tokens: calc(var(--space-4) - (var(--space-2) + var(--space-4))) [:root{--space-4:1rem} | :root{--space-2:0.5rem}]\n",
                "scaled: 12px []\n",
                "halved: 4px []\n",
                "em + pct: calc(1em + 50%) []\n",
                "zero - token: calc(var(--space-1) * -1) [:root{--space-1:0.25rem}]\n",
                "as_rem: 0.5rem []\n",
                "as_px: 16px []\n",
                "as_dp: 8 true\n",
                "true true true\n",
                "true false true\n",
                "dp: 0.375rem []\n",
                "dp + dp: 0.75rem []\n",
                "rem + dp: 0.5625rem []\n",
                "dp roles: 1px 0.0625rem 1px\n",
            ),
            "{backend:?}"
        );
    }
}

/// M186 (store-path-sharing.md §4.6): a store handle's path is a shared chain
/// of steps on both backends — handles five steps down, made fresh and from
/// copied handles, subscribe, write, notify and prune alike, and a path's
/// identity is its steps'.
#[test]
fn m186_a_shared_store_path_subscribes_writes_and_prunes_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_path_sharing.vl"),
        include_str!("native/store_path_sharing.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_path_sharing.vl"),
        Verdict::Identical,
        "a shared store path must subscribe, write and prune alike on both backends"
    );
}

/// F1 M2: a program that reaches `std::window` gives the MAIN thread to the
/// desktop shell — `main` is one call, `vilan_rt_webview::run`, handing it the
/// program's own body — and that body installs the readiness wait first, so
/// the window's source never ticks. A program that reaches no window keeps
/// its `main` as it was. Emitted with `--stdout`: no cargo build, so this runs
/// wherever the suite does (the build and the window are `desktop_shell.rs`'s).
#[test]
fn f1_m2_a_window_program_hands_main_to_the_desktop_shell() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_window.vl"), WINDOW_PROBE)
        .expect("write the probe program");
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_window.vl",
        ])
        .output()
        .expect("emit the probe");
    assert!(
        emitted.status.success(),
        "the window probe was refused:\n{}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let source = String::from_utf8_lossy(&emitted.stdout);
    assert!(
        source.contains(
            "fn main() {\n    vilan_rt_webview::run(vilan_program_main);\n}\n\nfn vilan_program_main() {\n    vilan_rt_poll::install();\n"
        ),
        "`main` is not the shell's, with the readiness wait installed first:\n{source}"
    );
    assert!(source.contains("vilan_rt_webview::open("), "{source}");
    assert!(source.contains("vilan_rt_webview::close("), "{source}");

    let plain = vilan(&staged)
        .args(["build", "--backend", "rust", "--stdout", "bool.vl"])
        .output()
        .expect("emit a program with no window");
    assert!(plain.status.success());
    let plain = String::from_utf8_lossy(&plain.stdout);
    assert!(
        !plain.contains("vilan_rt_webview") && !plain.contains("vilan_program_main"),
        "a program with no window kept the shell's `main`:\n{plain}"
    );
}

/// F1 M2: the generated manifest names `vilan-rt-webview` beside the runtime
/// only for a program that reaches a window — the crate is not in the
/// compiler's workspace, and a program without a window must not pay for
/// WebKitGTK's development packages to build.
#[test]
fn f1_m2_only_a_window_program_names_the_webview_crate() {
    let runtime = "/cache/vilan-rt";
    let windowed = vilan_rust::cargo_manifest(
        "app",
        runtime,
        vilan_rust::OptionalCrates {
            window: true,
            poll: true,
            ..Default::default()
        },
    );
    // The sibling path is joined with the host's separator (`\\` on Windows),
    // so the pin names the dependency line, not the spelled path.
    assert!(
        windowed.contains("vilan-rt-webview = { path = \"/cache"),
        "{windowed}"
    );
    assert!(windowed.contains("vilan-rt-poll"), "{windowed}");
    let plain = vilan_rust::cargo_manifest(
        "app",
        runtime,
        vilan_rust::OptionalCrates {
            poll: true,
            ..Default::default()
        },
    );
    assert!(!plain.contains("vilan-rt-webview"), "{plain}");
}

const WINDOW_PROBE: &str = concat!(
    "import std::io::print;\n",
    "import std::window::Window;\n",
    "\n",
    "fun main() {\n",
    "\tmatch Window::builder(\"about:blank\").title(\"t\").size(200, 100).open() {\n",
    "\t\tOk(let window) => window.close(),\n",
    "\t\tErr(let reason) => print(reason),\n",
    "\t}\n",
    "}\n",
);

/// native-ui.md P1 (R8): a program that reaches `std::gfx` hands its loop to
/// the GPU crate's host — `install` first, then the host's `block_on` in place
/// of the executor's (opening a window is async, so this `main` is) — and links
/// the termination signals and the readiness wait, which a GPU window stops on
/// and waits through. A `main` that stays synchronous (it only shapes text)
/// gets the host's `run_pending` instead. A program that reaches no GPU window
/// keeps its `main` as it was. Emitted with `--stdout`: no cargo build, so this
/// runs wherever the suite does (the build and the window are `gfx_window.rs`'s).
#[test]
fn gfx_p1_a_gfx_program_hands_its_loop_to_the_host() {
    let staged = stage();
    let emit = |program: &str, source: &str| {
        std::fs::write(staged.join(program), source).expect("write the probe program");
        let emitted = vilan(&staged)
            .args(["build", "--backend", "rust", "--stdout", program])
            .output()
            .expect("emit the probe");
        assert!(
            emitted.status.success(),
            "{program} was refused:\n{}",
            String::from_utf8_lossy(&emitted.stderr)
        );
        String::from_utf8_lossy(&emitted.stdout).into_owned()
    };
    let source = emit("native_probe_gfx.vl", GFX_PROBE);
    assert!(
        source.contains(
            "fn main() {\n    vilan_rt_gfx::host::install();\n    vilan_rt_poll::install();\n    vilan_rt_signal::install();\n    vilan_rt::main_guard(|| vilan_rt_gfx::host::block_on(vilan_async_main()));\n}"
        ),
        "`main` does not hand an async program to the host:\n{source}"
    );
    assert!(
        !source.contains("vilan_rt::executor::block_on("),
        "{source}"
    );
    for call in [
        "vilan_rt_gfx::host::open(",
        "vilan_rt_gfx::host::on_frame(",
        "vilan_rt_gfx::host::rectangle(",
        "vilan_rt_gfx::host::text_layout(",
    ] {
        assert!(source.contains(call), "no {call}:\n{source}");
    }

    let synchronous = emit("native_probe_gfx_sync.vl", GFX_SYNC_PROBE);
    assert!(
        synchronous.contains("fn main() {\n    vilan_rt_gfx::host::install();\n")
            && synchronous.contains("    vilan_rt_gfx::host::run_pending();\n")
            && !synchronous.contains("vilan_rt::executor::run_pending();"),
        "a synchronous `main` does not end in the host's loop:\n{synchronous}"
    );

    let plain = emit("native_probe_no_gfx.vl", "fun main() {\n\tprint(1);\n}\n");
    assert!(
        !plain.contains("vilan_rt_gfx"),
        "a program with no GPU window reached the host:\n{plain}"
    );
}

/// native-ui.md P1 (R11): the generated manifest names `vilan-rt-gfx` beside
/// the runtime only for a program that reaches `std::gfx` — the crate is not
/// in the compiler's workspace, and a program without a GPU window must not
/// compile a GPU stack.
#[test]
fn gfx_p1_only_a_gfx_program_names_the_gfx_crate() {
    let runtime = "/cache/vilan-rt";
    let drawn = vilan_rust::cargo_manifest(
        "app",
        runtime,
        vilan_rust::OptionalCrates {
            gfx: true,
            poll: true,
            signal: true,
            ..Default::default()
        },
    );
    assert!(
        // Separator-neutral: the manifest joins the cache path with the
        // platform's separator.
        drawn.contains("vilan-rt-gfx = { path = \"/cache"),
        "{drawn}"
    );
    let plain = vilan_rust::cargo_manifest(
        "app",
        runtime,
        vilan_rust::OptionalCrates {
            poll: true,
            window: true,
            ..Default::default()
        },
    );
    assert!(!plain.contains("vilan-rt-gfx"), "{plain}");
}

/// native-ui.md P1: a program that reaches BOTH `std::window` and `std::gfx`
/// is refused by name — each wants the main thread for its own window
/// system's loop — and so is a `main` answering an exit code, under which no
/// window loop would ever run.
#[test]
fn gfx_p1_two_kinds_of_window_and_an_exiting_main_are_refused_by_name() {
    let staged = stage();
    let refusal = |program: &str, source: &str| {
        std::fs::write(staged.join(program), source).expect("write the probe program");
        let emitted = vilan(&staged)
            .args(["build", "--backend", "rust", "--stdout", program])
            .output()
            .expect("emit the probe");
        assert!(!emitted.status.success(), "{program} was not refused");
        String::from_utf8_lossy(&emitted.stderr).into_owned()
    };
    let both = refusal("native_probe_both_windows.vl", BOTH_WINDOWS_PROBE);
    assert!(
        both.contains("this program reaches both `std::window` and `std::gfx`"),
        "{both}"
    );
    let exiting = refusal("native_probe_gfx_exit.vl", GFX_EXIT_CODE_PROBE);
    assert!(
        exiting.contains("this program reaches `std::gfx`, and its `main` answers an exit code"),
        "{exiting}"
    );
}

/// A `match` on a `str` whose last leg BINDS the subject (`let other =>`)
/// built the `&str` the subject is matched as into a value that must be a
/// `str` — rustc refused the emitted Rust (met by `std::gfx`'s key names).
/// Both backends print the bound text.
#[test]
fn a_str_match_that_binds_its_subject_reads_a_str_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_str_binding.vl"),
        STR_BINDING_PROBE,
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_str_binding.vl"),
        Verdict::Identical,
        "a binding leg of a str match must read the same text on both backends"
    );
}

const GFX_PROBE: &str = concat!(
    "import std::gfx::{ Color, Frame, Point, Rect, Rectangle, TextLayout, TextStyle, Window, dp };\n",
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tlet label = TextLayout::new(\"hi\", TextStyle::new());\n",
    "\tmatch Window::builder().title(\"t\").size(dp(200), dp(100)).open() {\n",
    "\t\tOk(let window) => window.on_frame(|frame: Frame| {\n",
    "\t\t\tframe.rectangle(Rectangle::new(Rect::new(dp(0), dp(0), dp(10), dp(10)), Color::white()));\n",
    "\t\t\tframe.text(label, Point::new(dp(0), dp(0)), Color::black());\n",
    "\t\t}),\n",
    "\t\tErr(let reason) => print(reason),\n",
    "\t}\n",
    "}\n",
);

/// native-ui.md P2: a program that only lays a `std::ui` tree out — no
/// window — reaches the GPU crate's host as a `std::gfx` program does: the
/// `__ui_*` helpers are calls into `vilan_rt_gfx::host::ui`, an element is the
/// host's `Node` (taken by reference where a helper only reads it), and the
/// synchronous `main` ends in the host's loop. Emitted with `--stdout`, so it
/// runs wherever the suite does (the build, the boxes and the pictures are
/// `ui_screen.rs`'s).
#[test]
fn ui_p2_a_ui_program_lowers_onto_the_gfx_hosts_element_tree() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_ui.vl"), UI_PROBE).expect("write the probe program");
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_ui.vl",
        ])
        .output()
        .expect("emit the probe");
    assert!(
        emitted.status.success(),
        "the std::ui probe was refused:\n{}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let source = String::from_utf8_lossy(&emitted.stdout);
    assert!(
        source.contains("fn main() {\n    vilan_rt_gfx::host::install();\n")
            && source.contains("    vilan_rt_gfx::host::run_pending();\n"),
        "a std::ui program does not end in the GPU host's loop:\n{source}"
    );
    for call in [
        "vilan_rt_gfx::host::ui::node(",
        "vilan_rt_gfx::host::ui::set(&",
        "vilan_rt_gfx::host::ui::append_text(&",
        "vilan_rt_gfx::host::ui::add_child(&",
        "vilan_rt_gfx::host::ui::layout(&",
        "vilan_rt_gfx::host::ui::node_number(&",
        "vilan_rt_gfx::host::ui::Node",
    ] {
        assert!(source.contains(call), "no {call}:\n{source}");
    }
}

const UI_PROBE: &str = concat!(
    "import std::gfx::{ Size, dp };\n",
    "import std::io::print;\n",
    "import std::ui::{ column, layout, text };\n",
    "\n",
    "fun main() {\n",
    "\tlet root = column().gap(dp(4)).child(text().child(\"hi\")).child(\"there\");\n",
    "\tlayout(root, Size::new(dp(100), dp(50)), 1.0);\n",
    "\tprint(root.element().bounds().width.value());\n",
    "}\n",
);

/// native-ui.md P3: an interactive `std::ui` program — a style condition, an
/// event attribute, a signal-bound text, a scroll, a mounted window — lowers
/// onto the host's style layers, its handler table (a `|| void` callback per
/// event, crossing as an `Rc<dyn Fn()>`), its text runs, its scroll and its
/// mount. Emitted with `--stdout`, as P2's probe is (the run is
/// `ui_interaction.rs`'s).
#[test]
fn ui_p3_an_interactive_ui_program_lowers_onto_the_hosts_layers_handlers_and_mount() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_ui_p3.vl"), UI_P3_PROBE)
        .expect("write the probe program");
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_ui_p3.vl",
        ])
        .output()
        .expect("emit the probe");
    assert!(
        emitted.status.success(),
        "the std::ui P3 probe was refused:\n{}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let source = String::from_utf8_lossy(&emitted.stdout);
    for call in [
        "vilan_rt_gfx::host::ui::style_group(&",
        "vilan_rt_gfx::host::ui::style_layer(&",
        "vilan_rt_gfx::host::ui::style_color(&",
        "vilan_rt_gfx::host::ui::style_end(&",
        "vilan_rt_gfx::host::ui::on(&",
        "vilan_rt_gfx::host::ui::append_text(&",
        "vilan_rt_gfx::host::ui::set_run(&",
        "vilan_rt_gfx::host::ui::set_offset(&",
        "vilan_rt_gfx::host::ui::on_offset(&",
        "vilan_rt_gfx::host::ui::set_focusable(&",
        "vilan_rt_gfx::host::ui::mount(",
        "vilan_rt_gfx::host::event_current(",
    ] {
        assert!(source.contains(call), "no {call}:\n{source}");
    }
}

const UI_P3_PROBE: &str = concat!(
    "import std::gfx::{ Color, Point, Scroll, Window, dp };\n",
    "import std::io::print;\n",
    "import std::reactive::{ Signal, SignalCell };\n",
    "import std::ui::{ Style, column, hovered, mount, row, scroll, style, text };\n",
    "\n",
    "fun main() {\n",
    "\tmatch Window::builder().title(\"probe\").open() {\n",
    "\t\tOk(let window) => {\n",
    "\t\t\tlet count: SignalCell<i32> = Signal::new(0);\n",
    "\t\t\tlet offset: SignalCell<Point> = Signal::new(Point::new(dp(0), dp(0)));\n",
    "\t\t\tlet look = style().when(hovered(), |look: Style| look.background(Color::white()));\n",
    "\t\t\tmount(window, <column>\n",
    "\t\t\t\t<text>{count.derive(|value: i32| i\"{value}\")}</text>\n",
    "\t\t\t\t<row style(look) focusable on_click(|| count.set(count.get() + 1))>\"Add\"</row>\n",
    "\t\t\t\t<scroll offset(offset) on_scroll(|wheel: Scroll| print(wheel.y.value()))><column /></scroll>\n",
    "\t\t\t</column>);\n",
    "\t\t},\n",
    "\t\tErr(let reason) => print(reason),\n",
    "\t}\n",
    "}\n",
);

/// gfx-path.md S2: `Path` and `PathBuilder` lower to the GPU crate's host
/// values, recognized by the externs that read them (as `TextLayout` and
/// `Texture` are), and parsing, building, reading and drawing a path to one
/// host call each. Emitted with `--stdout`: no cargo build (the built and
/// drawn path is `gfx_window.rs`'s).
#[test]
fn gfx_path_paths_lower_to_the_hosts_values_and_calls() {
    let staged = stage();
    std::fs::write(staged.join("native_probe_path.vl"), GFX_PATH_PROBE).expect("write the probe");
    let emitted = vilan(&staged)
        .args([
            "build",
            "--backend",
            "rust",
            "--stdout",
            "native_probe_path.vl",
        ])
        .output()
        .expect("emit the probe");
    let source = String::from_utf8_lossy(&emitted.stdout);
    assert!(
        emitted.status.success(),
        "the path probe was refused:\n{}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    for expected in [
        "vilan_rt_gfx::Path",
        "vilan_rt_gfx::host::PathBuilder",
        "vilan_rt_gfx::host::path_parse(",
        "vilan_rt_gfx::host::path_builder(",
        "vilan_rt_gfx::host::path_segment(",
        "vilan_rt_gfx::host::path_finish(",
        "vilan_rt_gfx::host::path_number(",
        "vilan_rt_gfx::host::path(",
        "vilan_rt_gfx::host::install();",
    ] {
        assert!(source.contains(expected), "no {expected}:\n{source}");
    }
}

const GFX_PATH_PROBE: &str = concat!(
    "import std::gfx::{ Color, FillRule, Frame, Offscreen, Path, PathPaint, Point, Stroke, dp };\n",
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tlet built = Path::builder().move_to(0.0, 0.0).line_to(4.0, 4.0).close().finish();\n",
    "\tmatch Path::from_svg(\"M20 6 9 17l-5-5\") {\n",
    "\t\tOk(let check) => {\n",
    "\t\t\tprint(check.bounds().width.value());\n",
    "\t\t\tlet drawn = Offscreen::new(dp(32), dp(32)).render(|frame: Frame| {\n",
    "\t\t\t\tframe.path(check, Point::new(dp(0), dp(0)), 1.0, PathPaint::Stroke(Stroke::new(2.0)), Color::black());\n",
    "\t\t\t\tframe.path(built, Point::new(dp(0), dp(0)), 2.0, PathPaint::Fill(FillRule::EvenOdd), Color::black());\n",
    "\t\t\t});\n",
    "\t\t\tprint(drawn.is_ok());\n",
    "\t\t},\n",
    "\t\tErr(let reason) => print(reason),\n",
    "\t}\n",
    "}\n",
);

const GFX_SYNC_PROBE: &str = concat!(
    "import std::gfx::{ TextLayout, TextStyle };\n",
    "import std::io::print;\n",
    "\n",
    "fun main() {\n",
    "\tprint(TextLayout::new(\"hi\", TextStyle::new()).line_count());\n",
    "}\n",
);

const BOTH_WINDOWS_PROBE: &str = concat!(
    "import std::gfx::{ Window, dp };\n",
    "import std::io::print;\n",
    "import std::window;\n",
    "\n",
    "fun main() {\n",
    "\tmatch window::Window::builder(\"about:blank\").open() {\n",
    "\t\tOk(let page) => page.close(),\n",
    "\t\tErr(let reason) => print(reason),\n",
    "\t}\n",
    "\tmatch Window::builder().size(dp(10), dp(10)).open() {\n",
    "\t\tOk(let window) => window.close(),\n",
    "\t\tErr(let reason) => print(reason),\n",
    "\t}\n",
    "}\n",
);

const GFX_EXIT_CODE_PROBE: &str = concat!(
    "import std::gfx::{ TextLayout, TextStyle };\n",
    "\n",
    "fun main(): i32 {\n",
    "\tTextLayout::new(\"hi\", TextStyle::new()).line_count().as_i32()\n",
    "}\n",
);

const STR_BINDING_PROBE: &str = concat!(
    "import std::io::print;\n",
    "\n",
    "enum Named {\n",
    "\tEnter,\n",
    "\tOther(str),\n",
    "}\n",
    "\n",
    "fun named(name: str): Named {\n",
    "\tmatch name {\n",
    "\t\t\"Enter\" => Named::Enter,\n",
    "\t\tlet other => Named::Other(other),\n",
    "\t}\n",
    "}\n",
    "\n",
    "fun main() {\n",
    "\tfor name in [\"Enter\", \"CapsLock\"] {\n",
    "\t\tmatch named(name) {\n",
    "\t\t\tNamed::Enter => print(\"enter\"),\n",
    "\t\t\tNamed::Other(let text) => print(i\"other {text} {text.len()}\"),\n",
    "\t\t}\n",
    "\t}\n",
    "}\n",
);

// ---------------------------------------------------------------------------
// B743: a closure that awaits, at every position a closure value reaches.
// ---------------------------------------------------------------------------

/// B743: one program on both backends, asserting node's lines on each. A
/// closure whose body awaits is a future-answering one natively wherever the
/// JS backend AWAITS a call through it (J2's channels: a binding declared or
/// adopted async, an `async |T| U` parameter or field, an adapted parameter),
/// and floats — runs to its first suspension, the rest later — wherever a call
/// through it is not awaited. The lines each body prints before and after its
/// suspension are the order a wrong choice changes.
fn assert_async_closure_probe(file: &str, source: &str, expected: &str) {
    let staged = stage();
    std::fs::write(staged.join(file), source).expect("write the probe program");
    assert_eq!(
        both_stdouts(&staged, file),
        (expected.to_string(), expected.to_string()),
        "{file}: a closure that awaits must run in node's order on both backends"
    );
}

/// (a) The bug as filed: a local `void` closure whose body awaits, called
/// through its binding. The analyzer adopts the binding as async (J2), so the
/// call awaits on both backends and the closure's body finishes before the
/// next line.
#[test]
fn b743_a_local_closure_that_awaits_is_awaited_where_it_is_called() {
    assert_async_closure_probe(
        "native_probe_b743_local_void.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun main() {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tboard(\"first\");\n",
            "\tprint(\"after first\");\n",
            "\tboard(\"second\");\n",
            "\tprint(\"after second\");\n",
            "}\n",
        ),
        concat!(
            "first start\n",
            "first end\n",
            "after first\n",
            "second start\n",
            "second end\n",
            "after second\n",
        ),
    );
}

/// (a) The same with a VALUE: an `i32` and a `str` read in an interpolation
/// (the `str` one is `held_text`'s shape in the ui examples, whose future
/// output has to be written, or a borrowing reader settles it as the unsized
/// `str`).
#[test]
fn b743_a_local_closure_that_awaits_answers_its_value_at_the_call() {
    assert_async_closure_probe(
        "native_probe_b743_local_value.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun main() {\n",
            "\tlet add = |x: i32| {\n",
            "\t\tprint(i\"add {x}\");\n",
            "\t\tsleep(1);\n",
            "\t\tx + 1\n",
            "\t};\n",
            "\tprint(i\"got {add(1)}\");\n",
            "\tlet quoted = || {\n",
            "\t\tsleep(1);\n",
            "\t\t\"held\"\n",
            "\t};\n",
            "\tprint(i\"[{quoted()}] {quoted().len()}\");\n",
            "\tprint(\"after\");\n",
            "}\n",
        ),
        concat!("add 1\n", "got 2\n", "[held] 4\n", "after\n",),
    );
}

/// (a) A binding DECLARED `async |str| void` and initialized with a literal.
#[test]
fn b743_a_binding_declared_async_holds_a_future_answering_closure() {
    assert_async_closure_probe(
        "native_probe_b743_declared_async.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun main() {\n",
            "\tlet board: async |str| void = |what| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tboard(\"first\");\n",
            "\tprint(\"after first\");\n",
            "}\n",
        ),
        concat!("first start\n", "first end\n", "after first\n",),
    );
}

/// (a) A local closure that calls another awaiting local closure is adopted
/// too, and so is awaited where it is called.
#[test]
fn b743_a_closure_calling_an_awaiting_closure_awaits_it_in_turn() {
    assert_async_closure_probe(
        "native_probe_b743_nested_local.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun main() {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tlet outer = || {\n",
            "\t\tboard(\"inner\");\n",
            "\t\tprint(\"outer done\");\n",
            "\t};\n",
            "\touter();\n",
            "\tprint(\"after outer\");\n",
            "}\n",
        ),
        concat!(
            "inner start\n",
            "inner end\n",
            "outer done\n",
            "after outer\n",
        ),
    );
}

/// (b) An awaiting binding answering a value, called directly and then handed
/// to a plain `|i32| i32` parameter, which the callee's adapted instance
/// awaits (F22).
#[test]
fn b743_an_awaiting_binding_answering_a_value_reaches_an_adapted_parameter() {
    assert_async_closure_probe(
        "native_probe_b743_adapted_parameter.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun apply(f: |i32| i32): i32 {\n",
            "\tf(1) + f(2)\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet slow = |x: i32| {\n",
            "\t\tprint(i\"x {x}\");\n",
            "\t\tsleep(1);\n",
            "\t\tx * 10\n",
            "\t};\n",
            "\tprint(i\"direct {slow(5)}\");\n",
            "\tlet total = apply(slow);\n",
            "\tprint(i\"sum {total}\");\n",
            "}\n",
        ),
        concat!("x 5\n", "direct 50\n", "x 1\n", "x 2\n", "sum 30\n",),
    );
}

/// (b) An awaiting binding called directly (awaited) and then handed to a
/// `|str| void` parameter, whose calls do not await it on either backend:
/// each call runs the body to its first suspension and the rest floats.
#[test]
fn b743_an_awaiting_binding_floats_at_a_synchronous_parameter() {
    assert_async_closure_probe(
        "native_probe_b743_sync_parameter.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun twice(f: |str| void) {\n",
            "\tf(\"a\");\n",
            "\tprint(\"between\");\n",
            "\tf(\"b\");\n",
            "\tprint(\"twice done\");\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tboard(\"direct\");\n",
            "\tprint(\"after direct\");\n",
            "\ttwice(board);\n",
            "\tprint(\"after twice\");\n",
            "}\n",
        ),
        concat!(
            "direct start\n",
            "direct end\n",
            "after direct\n",
            "a start\n",
            "between\n",
            "b start\n",
            "twice done\n",
            "after twice\n",
            "a end\n",
            "b end\n",
        ),
    );
}

/// (b) An awaiting binding handed to an `async |str| void` parameter: every
/// call through it awaits.
#[test]
fn b743_an_awaiting_binding_is_awaited_through_an_async_parameter() {
    assert_async_closure_probe(
        "native_probe_b743_async_parameter.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun twice(f: async |str| void) {\n",
            "\tf(\"a\");\n",
            "\tprint(\"between\");\n",
            "\tf(\"b\");\n",
            "\tprint(\"twice done\");\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\ttwice(board);\n",
            "\tprint(\"after twice\");\n",
            "}\n",
        ),
        concat!(
            "a start\n",
            "a end\n",
            "between\n",
            "b start\n",
            "b end\n",
            "twice done\n",
            "after twice\n",
        ),
    );
}

/// (b) The mirror: a SYNCHRONOUS closure binding handed to an `async |str|
/// void` parameter answers a ready future natively, the body running at the
/// call.
#[test]
fn b743_a_synchronous_binding_is_lifted_at_an_async_parameter() {
    assert_async_closure_probe(
        "native_probe_b743_lifted.vl",
        concat!(
            "fun twice(f: async |str| void) {\n",
            "\tf(\"a\");\n",
            "\tf(\"b\");\n",
            "\tprint(\"twice done\");\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet plain = |what: str| print(i\"{what} plain\");\n",
            "\ttwice(plain);\n",
            "\tprint(\"after twice\");\n",
            "}\n",
        ),
        concat!("a plain\n", "b plain\n", "twice done\n", "after twice\n",),
    );
}

/// (c) An awaiting binding called directly and then stored in a `|str| void`
/// field: a call through the field floats.
#[test]
fn b743_an_awaiting_binding_floats_in_a_synchronous_field() {
    assert_async_closure_probe(
        "native_probe_b743_sync_field.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "struct Holder {\n",
            "\trun: |str| void,\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tboard(\"direct\");\n",
            "\tprint(\"after direct\");\n",
            "\tlet holder = Holder { run = board };\n",
            "\t(holder.run)(\"field\");\n",
            "\tprint(\"after field\");\n",
            "}\n",
        ),
        concat!(
            "direct start\n",
            "direct end\n",
            "after direct\n",
            "field start\n",
            "after field\n",
            "field end\n",
        ),
    );
}

/// (c) The same through an ASSIGNMENT to the field.
#[test]
fn b743_an_awaiting_binding_assigned_to_a_synchronous_field_floats() {
    assert_async_closure_probe(
        "native_probe_b743_assigned_field.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "struct Holder {\n",
            "\trun: |str| void,\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tmut holder = Holder { run = |what| print(i\"{what} plain\") };\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tholder.run = board;\n",
            "\t(holder.run)(\"field\");\n",
            "\tprint(\"after field\");\n",
            "}\n",
        ),
        concat!("field start\n", "after field\n", "field end\n",),
    );
}

/// (c) An awaiting binding stored in an unannotated list, pushed on a
/// `List<|str| void>` and wrapped in `Some`: no call through any of them
/// awaits, on either backend.
#[test]
fn b743_an_awaiting_binding_floats_in_a_list_and_an_option() {
    assert_async_closure_probe(
        "native_probe_b743_containers.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun main() {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tboard(\"direct\");\n",
            "\tlet listed = [board];\n",
            "\tfor handler in listed {\n",
            "\t\thandler(\"listed\");\n",
            "\t}\n",
            "\tprint(\"after listed\");\n",
            "\tmut typed: List<|str| void> = [];\n",
            "\ttyped.push(board);\n",
            "\ttyped[0](\"typed\");\n",
            "\tprint(\"after typed\");\n",
            "\tlet maybe = Some(board);\n",
            "\tmatch maybe {\n",
            "\t\tSome(let found) => found(\"maybe\"),\n",
            "\t\tNone => {},\n",
            "\t}\n",
            "\tprint(\"after maybe\");\n",
            "}\n",
        ),
        concat!(
            "direct start\n",
            "direct end\n",
            "listed start\n",
            "after listed\n",
            "typed start\n",
            "after typed\n",
            "maybe start\n",
            "after maybe\n",
            "listed end\n",
            "typed end\n",
            "maybe end\n",
        ),
    );
}

/// (e) An awaiting binding called inside a function and then returned as its
/// `|str| void`: the caller's call floats.
#[test]
fn b743_an_awaiting_binding_floats_through_a_synchronous_return() {
    assert_async_closure_probe(
        "native_probe_b743_sync_return.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun make(): |str| void {\n",
            "\tlet board = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tboard(\"inside\");\n",
            "\tboard\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet made = make();\n",
            "\tmade(\"made\");\n",
            "\tprint(\"after made\");\n",
            "}\n",
        ),
        concat!(
            "inside start\n",
            "inside end\n",
            "made start\n",
            "after made\n",
            "made end\n",
        ),
    );
}

/// (a) A `mut` binding that starts synchronous and is REASSIGNED an awaiting
/// closure: adopted, so both of its values answer a future and both calls
/// await.
#[test]
fn b743_a_reassigned_binding_holds_a_future_answering_closure() {
    assert_async_closure_probe(
        "native_probe_b743_reassigned.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "fun main() {\n",
            "\tmut step = |what: str| print(i\"{what} plain\");\n",
            "\tstep(\"one\");\n",
            "\tstep = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tstep(\"two\");\n",
            "\tprint(\"after two\");\n",
            "}\n",
        ),
        concat!("one plain\n", "two start\n", "two end\n", "after two\n",),
    );
}

/// (a) A MODULE-level binding holding an awaiting closure.
#[test]
fn b743_a_module_binding_that_awaits_is_awaited_where_it_is_called() {
    assert_async_closure_probe(
        "native_probe_b743_module_binding.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "let board = |what: str| {\n",
            "\tprint(i\"{what} start\");\n",
            "\tsleep(1);\n",
            "\tprint(i\"{what} end\");\n",
            "};\n",
            "\n",
            "fun main() {\n",
            "\tboard(\"module\");\n",
            "\tprint(\"after module\");\n",
            "}\n",
        ),
        concat!("module start\n", "module end\n", "after module\n",),
    );
}

/// (a) A `mut` MODULE-level binding reassigned an awaiting closure.
#[test]
fn b743_a_reassigned_module_binding_holds_a_future_answering_closure() {
    assert_async_closure_probe(
        "native_probe_b743_module_reassigned.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "mut step = |what: str| print(i\"{what} plain\");\n",
            "\n",
            "fun main() {\n",
            "\tstep(\"one\");\n",
            "\tstep = |what: str| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t};\n",
            "\tstep(\"two\");\n",
            "\tprint(\"after two\");\n",
            "}\n",
        ),
        concat!("one plain\n", "two start\n", "two end\n", "after two\n",),
    );
}

/// The second symptom: a trait default is emitted once per receiver type,
/// from whichever body reaches it first, and it took that body's instance
/// record — so a default first reached inside an awaiting body was emitted
/// `async` and its synchronous call sites did not await it (`[object
/// Promise]` on node, a refused build natively). It is the ui-todo `when(..,
/// || text_input(..).width(..).padding(..))` refusal.
#[test]
fn b743_a_trait_default_first_reached_from_an_async_body_stays_synchronous() {
    assert_async_closure_probe(
        "native_probe_b743_trait_default.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "trait Sized2 {\n",
            "\tfun base(self): i32;\n",
            "\n",
            "\tfun doubled(self): i32 {\n",
            "\t\tself.base() * 2\n",
            "\t}\n",
            "}\n",
            "\n",
            "struct Box2 {\n",
            "\tvalue: i32,\n",
            "}\n",
            "\n",
            "impl Box2 with Sized2 {\n",
            "\tfun base(self): i32 {\n",
            "\t\tself.value\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun apply(f: || i32): i32 {\n",
            "\tf() + 1\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet slow = apply(|| {\n",
            "\t\tsleep(1);\n",
            "\t\tBox2 { value = 3 }.doubled()\n",
            "\t});\n",
            "\tprint(i\"slow {slow}\");\n",
            "\tlet four = Box2 { value = 4 };\n",
            "\tprint(i\"direct {four.doubled()}\");\n",
            "}\n",
        ),
        concat!("slow 7\n", "direct 8\n",),
    );
}

/// (b), (c), (e) for LITERALS, which already agreed before B743 and must keep
/// doing so: a literal at a `|str| void` parameter, in a `|str| void` field
/// and returned as one.
#[test]
fn b743_closures_that_await_at_synchronous_positions_still_float() {
    assert_async_closure_probe(
        "native_probe_b743_literals_float.vl",
        concat!(
            "import std::time::sleep;\n",
            "\n",
            "struct Holder {\n",
            "\trun: |str| void,\n",
            "}\n",
            "\n",
            "fun twice(f: |str| void) {\n",
            "\tf(\"a\");\n",
            "\tf(\"b\");\n",
            "\tprint(\"twice done\");\n",
            "}\n",
            "\n",
            "fun make(): |str| void {\n",
            "\t|what| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\ttwice(|what| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t});\n",
            "\tprint(\"after twice\");\n",
            "\tlet holder = Holder { run = |what| {\n",
            "\t\tprint(i\"{what} start\");\n",
            "\t\tsleep(1);\n",
            "\t\tprint(i\"{what} end\");\n",
            "\t} };\n",
            "\t(holder.run)(\"field\");\n",
            "\tprint(\"after field\");\n",
            "\tlet made = make();\n",
            "\tmade(\"made\");\n",
            "\tprint(\"after made\");\n",
            "}\n",
        ),
        concat!(
            "a start\n",
            "b start\n",
            "twice done\n",
            "after twice\n",
            "field start\n",
            "after field\n",
            "made start\n",
            "after made\n",
            "a end\n",
            "b end\n",
            "field end\n",
            "made end\n",
        ),
    );
}

/// B746: a backed enum written through `&mut` (a local, a field, an element, a
/// `&mut self` write direct and generic, the aggregates holding one) and matched
/// through a view, the same on both backends. Native was always right; JS lost
/// an int-backed write and threw on a str-backed one.
#[test]
fn b746_a_backed_enum_written_through_mut_is_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_backed_enum_through_mut.vl"),
        include_str!("native/backed_enum_through_mut.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_backed_enum_through_mut.vl"),
        Verdict::Identical,
        "a backed enum written through `&mut` must be written on both backends"
    );
}

/// B746: a whole-record set over a mirrored record holding backed-enum fields
/// lands, and the frames after it keep landing, the same on both backends.
#[test]
fn b746_a_mirrored_record_with_backed_enum_fields_lands_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_store_mirror_backed_enum.vl"),
        include_str!("native/store_mirror_backed_enum.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_store_mirror_backed_enum.vl"),
        Verdict::Identical,
        "a whole-record set over backed-enum fields must land on both backends"
    );
}

/// B749/B750: a scalar view read at a condition (`if`, `else if`, `then`, a
/// `for` loop's, a `match` guard) or as a unary or `&&`/`||` operand — `*`
/// over a parameter, a local view and a field view, and a `borrows` call
/// answering `&bool`/`&i32` read through — the same on both backends. JS
/// tested the call's pair (always true); natively `if flag(&holder)` was
/// rustc E0308.
#[test]
fn b749_a_scalar_view_at_a_condition_reads_the_value_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_scalar_view_conditions.vl"),
        include_str!("native/scalar_view_conditions.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_scalar_view_conditions.vl"),
        Verdict::Identical,
        "a scalar view at a condition or a unary operand must read the value on both backends"
    );
}

/// B685: a view fallback beside an `Option<&i32>` whose payload is read out
/// (`unwrap_or(&0)`, `unwrap_or_else`, `map`, interpolation, a binding), over
/// `Some` and `None`, the same on both backends. JS printed `0,01`.
#[test]
fn b685_a_view_fallback_is_read_out_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_view_fallback_reads.vl"),
        include_str!("native/view_fallback_reads.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_view_fallback_reads.vl"),
        Verdict::Identical,
        "a view fallback must be read out on both backends"
    );
}

/// B750: `is` over a `str`-backed enum or a `str` (a view or a value), and an
/// inline `match &place` over one, build natively and answer what JS answers.
/// Each was rustc E0308 (`Rc<str>` or `&Rc<str>` against a `&str` literal).
#[test]
fn b750_a_str_tested_through_a_view_or_by_is_builds_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_str_view_tests.vl"),
        include_str!("native/str_view_tests.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_str_view_tests.vl"),
        Verdict::Identical,
        "a str tested by `is` or an inline `match &place` must build and agree on both backends"
    );
}

/// B753: a view return whose leaf NAMES a place hands back the view of it —
/// a scalar field passed on, assigned, read with `*` and bound; a readonly one
/// at every value position; a nested path, a projection of a projection, a
/// tuple position, a list element, a `*v` leaf; a mid-body `ret`; `if` and
/// `match` tails over different places; methods; a generic at a struct; the
/// aggregate field view — the same on both backends. JS returned the scalar's
/// value where the caller reads a pair (a TypeError at the write); natively
/// the leaf was a value against the `&mut` signature (rustc E0308).
#[test]
fn b753_a_view_return_of_a_named_place_is_its_view_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_view_return_places.vl"),
        include_str!("native/view_return_places.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_view_return_places.vl"),
        Verdict::Identical,
        "a view return's place leaf must hand back its view on both backends"
    );
}

/// B758: a GENERIC view return is decided at the instance — `same<T>` at each
/// scalar pointee and at the aggregates, tail and written `&mut x`, readonly
/// too; the result read at every value position and returned by value; a
/// generic reaching into a generic container; a generic calling a generic; a
/// mid-body `ret`; a generic method; a trait method through a bound; a view
/// binding of the result; an element and a tuple position lent. JS read the
/// result by the declared pointee `T` (never a scalar) while the callee handed
/// back its instance's pair or value: writes were lost and `*` printed the
/// pair. Natively it was already right.
#[test]
fn b758_a_generic_view_return_agrees_at_every_instance_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_generic_view_returns.vl"),
        include_str!("native/generic_view_returns.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_generic_view_returns.vl"),
        Verdict::Identical,
        "a generic view return must hand back, and its caller read, the same view at every instance"
    );
}

/// B711 S1b: struct keys natively (R11) — every shape S1a pinned on JS, built
/// both ways and compared: the places (`s[k]` read, assigned, compound
/// assigned, written into, lent, over a view and a type-parameter subject,
/// through a literal and a held key, the generic accessor at scalar and struct
/// fields, paths, generic structs), the values (stored, captured, passed,
/// returned, composed, compared, hashed, named, erased, printed, folded in a
/// `const`, K1-K5), the places the backend lowers its own way (`self`, a
/// mutating call, a pattern subject, a captured `mut` binding, a `Shared`
/// cell, a module binding), B760's lifetime as a two-view key accessor meets
/// it, and the corpus program `struct-keys.vl`.
#[test]
fn keys_struct_keys_build_the_same_on_both_backends() {
    let staged = stage();
    let mut programs = Vec::new();
    for (name, program) in [
        (
            "native_probe_keys_places.vl",
            include_str!("native/keys_places.vl"),
        ),
        (
            "native_probe_keys_values.vl",
            include_str!("native/keys_values.vl"),
        ),
        (
            "native_probe_keys_edges.vl",
            include_str!("native/keys_edges.vl"),
        ),
        (
            "native_probe_keys_borrowed_lifetime.vl",
            include_str!("native/keys_borrowed_lifetime.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        programs.push(name);
    }
    programs.push("struct-keys.vl");
    let verdicts = legs_in_parallel("keys", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: struct keys must build and answer the same on both backends"
        );
    }
}

/// B711 S1c (R10): tuple keys natively — every shape the JS pins hold, built
/// both ways and compared: `t[k]` read, assigned, compound assigned, written
/// into at a struct element, lent `&` and `&mut`, handed back by the generic
/// accessor at a scalar and a struct element; a tuple-bounded parameter walked
/// by its keys and a tuple mapped from the family indexed by them; K2 through
/// a generic; a captured `mut` tuple, a module binding, a `Shared` cell, a
/// key held in a struct and in a list; loans into two tuples through held
/// keys; identity (`==`, `index`, a `HashMap` and a `HashSet` key); a nested
/// tuple element read and written whole; and `Debug` for every key type (the
/// struct key's hidden access appears nowhere). The corpus program
/// `tuple-keys.vl` is the first shape set.
#[test]
fn tuple_keys_build_the_same_on_both_backends() {
    let staged = stage();
    let mut programs = Vec::new();
    for (name, program) in [
        (
            "native_probe_tuple_keys_generic.vl",
            include_str!("native/tuple_keys_generic.vl"),
        ),
        (
            "native_probe_tuple_keys_values.vl",
            include_str!("native/tuple_keys_values.vl"),
        ),
        (
            "native_probe_keys_debug.vl",
            include_str!("native/keys_debug.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        programs.push(name);
    }
    programs.push("tuple-keys.vl");
    let verdicts = legs_in_parallel("tuple-keys", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: tuple keys must build and answer the same on both backends"
        );
    }
}

/// B711 S2a (struct-keys.md §3.5, R6): field syntax through `[field_syntax]`
/// methods natively — a read is the method call with a key literal argument,
/// so it builds wherever the call does: a handle answering the field's value,
/// a `&self` handle over a plain struct, a cursor composing keys with `then`
/// (read and written, in a list, in a closure, behind a view), and a generic
/// struct at two instantiations. The corpus program `field-syntax-keys.vl`
/// is the first shape set.
#[test]
fn field_syntax_builds_the_same_on_both_backends() {
    let staged = stage();
    let probe = "native_probe_field_syntax_handles.vl";
    std::fs::write(
        staged.join(probe),
        include_str!("native/field_syntax_handles.vl"),
    )
    .expect("write the probe program");
    let mut programs = vec![probe];
    programs.push("field-syntax-keys.vl");
    let verdicts = legs_in_parallel("field-syntax", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: field syntax must build and answer the same on both backends"
        );
    }
}

/// M211: a program whose keys are literals only — `Key` never written, a
/// lower-case struct rooting one, an upper-case binding's field read — builds
/// and answers the same on both backends with `std::key` loaded on demand.
#[test]
fn keys_loaded_on_demand_build_the_same_on_both_backends() {
    let staged = stage();
    let probe = "native_probe_key_on_demand.vl";
    std::fs::write(staged.join(probe), include_str!("native/key_on_demand.vl"))
        .expect("write the probe program");
    assert_eq!(
        compare(&staged, probe),
        Verdict::Identical,
        "{probe}: keys loaded on demand must build and answer the same on both backends"
    );
}

/// B711 S1c: a call handed two loans into one tuple, one `&mut` and one
/// through a tuple key (always held in a value), is refused by name natively,
/// as the struct-key form is: the position is chosen at run time.
#[test]
fn tuple_keys_two_loans_into_one_tuple_are_refused_by_name() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_tuple_keys_aliased.vl"),
        concat!(
            "import std::tuple::Tuple;\n",
            "\n",
            "fun both(x: &mut i32, y: &mut i32) {\n",
            "\tx += 1;\n",
            "\ty += 10;\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tmut t = (1, 2);\n",
            "\tlet (j, k) = t.keys();\n",
            "\tboth(&mut t[j], &mut t[k]);\n",
            "\tprint(t);\n",
            "}\n",
        ),
    )
    .expect("write the aliased probe");
    match compare(&staged, "native_probe_tuple_keys_aliased.vl") {
        Verdict::Refused(reason) => assert!(
            reason.contains("through a tuple key held in a value"),
            "refused for another reason: {reason}"
        ),
        other => panic!("expected a refusal by name, got {other:?}"),
    }
}

/// B711 S1b: a key rooted through its module (`model::Task.title`) natively,
/// its step owned by the declaring file.
#[test]
fn keys_a_module_qualified_root_builds_the_same_on_both_backends() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_keys_model.vl"),
        include_str!("native/keys_model.vl"),
    )
    .expect("write the model module");
    std::fs::write(
        staged.join("native_probe_keys_module_root.vl"),
        include_str!("native/keys_module_root.vl"),
    )
    .expect("write the probe program");
    assert_eq!(
        compare(&staged, "native_probe_keys_module_root.vl"),
        Verdict::Identical,
        "a module-qualified key root must build and answer the same on both backends"
    );
}

/// B711 S1b, the aliasing decision. Vilan declines exclusivity, so two
/// writable views into one value through two keys are accepted by the
/// checker, as two `&mut p.a` are. Natively a key LITERAL is its field
/// chain, so it is exactly the field form; a key HELD in a value names a place
/// chosen at run time, so a call handed two loans into one value through one
/// is refused by name (rustc would refuse the emitted call, E0499) — while
/// loans into two different values through the same keys build, and a
/// `&mut` place through a held key beside a by-value read of it settles the
/// read first.
#[test]
fn keys_two_loans_into_one_value_through_a_held_key_are_refused_by_name() {
    let staged = stage();
    let shared = concat!(
        "struct P {\n",
        "\ta: i32,\n",
        "\tb: i32,\n",
        "}\n",
        "\n",
        "fun both(x: &mut i32, y: &mut i32) {\n",
        "\tx += 1;\n",
        "\ty += 10;\n",
        "}\n",
        "\n",
        "fun take(x: &mut i32, y: i32) {\n",
        "\tx += y;\n",
        "}\n",
        "\n",
    );
    std::fs::write(
        staged.join("native_probe_keys_apart.vl"),
        format!(
            "{shared}{}",
            concat!(
                "fun main() {\n",
                "\tmut p = P { a = 1, b = 2 };\n",
                "\tmut q = P { a = 1, b = 2 };\n",
                "\tlet j = P.a;\n",
                "\tlet k = P.b;\n",
                "\tboth(&mut p[j], &mut q[k]);\n",
                "\tboth(&mut p[P.a], &mut p[P.b]);\n",
                "\ttake(&mut p[j], p[j]);\n",
                "\tprint(p.a + p.b + q.a + q.b);\n",
                "}\n",
            )
        ),
    )
    .expect("write the apart probe");
    std::fs::write(
        staged.join("native_probe_keys_aliased.vl"),
        format!(
            "{shared}{}",
            concat!(
                "fun main() {\n",
                "\tmut p = P { a = 1, b = 2 };\n",
                "\tlet j = P.a;\n",
                "\tlet k = P.b;\n",
                "\tboth(&mut p[j], &mut p[k]);\n",
                "\tprint(p.a + p.b);\n",
                "}\n",
            )
        ),
    )
    .expect("write the aliased probe");
    assert_eq!(
        compare(&staged, "native_probe_keys_apart.vl"),
        Verdict::Identical,
        "loans into two values, a literal's field chains, and a read beside a held key's loan \
         must build"
    );
    match compare(&staged, "native_probe_keys_aliased.vl") {
        Verdict::Refused(reason) => assert!(
            reason.contains("through a struct key held in a value"),
            "refused for another reason: {reason}"
        ),
        other => panic!("expected a refusal by name, got {other:?}"),
    }
}

/// B711 S1b, NOT BUILT: two `let` views into one value through two DIFFERENT
/// keys held in values, both live at once. The field form (`&mut p.a` and
/// `&mut p.b`) builds, because rustc sees two disjoint fields; a held key's
/// place is chosen at run time, so rustc refuses the second borrow (E0499) and
/// the program reads a backend defect. Two live views of the SAME field fail
/// the same way through fields and through keys alike. Un-ignore when the
/// emitter refuses this by name or lowers it (a liveness question the call
/// form above does not need).
#[test]
#[ignore = "B711 S1b leaves two live local views through two held keys to rustc (E0499)"]
fn keys_two_live_views_through_two_held_keys_build() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_keys_live_views.vl"),
        concat!(
            "struct P {\n",
            "\ta: i32,\n",
            "\tb: i32,\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tmut p = P { a = 1, b = 2 };\n",
            "\tlet j = P.a;\n",
            "\tlet k = P.b;\n",
            "\tlet u = &mut p[j];\n",
            "\tlet v = &mut p[k];\n",
            "\tu += 1;\n",
            "\tv += 10;\n",
            "\tprint(p.a + p.b);\n",
            "}\n",
        ),
    )
    .expect("write the probe");
    assert_eq!(
        compare(&staged, "native_probe_keys_live_views.vl"),
        Verdict::Identical
    );
}

/// B711 S3a (R11): `MaybeKey` natively — a key's access answers `Option`,
/// a literal's projections are plain functions with a `match` per variant
/// step. `maybe_keys_places.vl` reaches places by continuation over every
/// subject the backend lowers its own way (a binding, a view parameter, a
/// generic subject, a key the subject holds, a captured `mut` binding, a
/// `Shared` cell, a module binding), misses included; `maybe_keys_values.vl`
/// composes and compares keys (`then` across total and partial, `maybe()`,
/// `some()`, a map key, `starts_with`, names, `Debug`, steps' kinds, keys in
/// a list and a struct, a generic root and enum, nested variant steps); and
/// the corpus program `maybe-keys.vl`.
#[test]
fn maybe_keys_build_the_same_on_both_backends() {
    let staged = stage();
    let mut programs = Vec::new();
    for (name, program) in [
        (
            "native_probe_maybe_keys_places.vl",
            include_str!("native/maybe_keys_places.vl"),
        ),
        (
            "native_probe_maybe_keys_values.vl",
            include_str!("native/maybe_keys_values.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        programs.push(name);
    }
    programs.push("maybe-keys.vl");
    let verdicts = legs_in_parallel("maybe-keys", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: partial keys must build and answer the same on both backends"
        );
    }
}

/// B711 S3a: partial keys leave nothing live natively. `maybe_keys_leak.vl`
/// composes a hundred partial keys in a loop (`some()`, then a field past
/// it) and stores them in a list and a map; at exit none is live.
#[test]
fn maybe_keys_composed_partial_keys_leave_nothing_live_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_maybe_keys_leak.vl"),
        include_str!("native/maybe_keys_leak.vl"),
    )
    .expect("write the keyed probe");
    assert_eq!(
        compare(&staged, "native_probe_maybe_keys_leak.vl"),
        Verdict::Identical,
        "the partial-key probe must answer the same on both backends"
    );
    let output = vilan(&staged)
        .env("VILAN_NATIVE_LEAK_CENSUS", "1")
        .args([
            "run",
            "--backend",
            "rust",
            "native_probe_maybe_keys_leak.vl",
        ])
        .output()
        .expect("run the program natively");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr
            .lines()
            .any(|line| line == "vilan-native: key compositions minted=100 live=0"),
        "a hundred compositions, none live at exit:\n{stderr}"
    );
}

/// B711 S3b (R11): list and map steps natively — a literal holding a value
/// carries one capturing access (`MaybeAccess::capturing`: two projections
/// over the position or the entry's hash). `list_map_keys_places.vl`
/// reaches positions and entries by continuation over every subject the
/// backend lowers its own way, misses included; `list_map_keys_values.vl`
/// compares, names and composes them (`at`, `entry`, a struct map key hashed
/// by its own impl, keys in a table, `const` folds); and the corpus program
/// `list-map-keys.vl`.
#[test]
fn list_map_keys_build_the_same_on_both_backends() {
    let staged = stage();
    let mut programs = Vec::new();
    for (name, program) in [
        (
            "native_probe_list_map_keys_places.vl",
            include_str!("native/list_map_keys_places.vl"),
        ),
        (
            "native_probe_list_map_keys_values.vl",
            include_str!("native/list_map_keys_values.vl"),
        ),
    ] {
        std::fs::write(staged.join(name), program).expect("write the probe program");
        programs.push(name);
    }
    programs.push("list-map-keys.vl");
    let verdicts = legs_in_parallel("list-map-keys", programs.clone(), |program, target| {
        compare_in(&staged, program, target)
    });
    for (program, verdict) in programs.iter().zip(verdicts) {
        assert_eq!(
            verdict,
            Verdict::Identical,
            "{program}: list and map keys must build and answer the same on both backends"
        );
    }
}

/// B711 S3b: value-step keys leave nothing live natively.
/// `list_map_keys_leak.vl` makes fifty position literals and fifty `entry()`
/// keys in a loop and stores them in a list and a map; at exit none of the
/// hundred and fifty capturing accesses and compositions is live.
#[test]
fn list_map_keys_value_step_keys_leave_nothing_live_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_list_map_keys_leak.vl"),
        include_str!("native/list_map_keys_leak.vl"),
    )
    .expect("write the keyed probe");
    assert_eq!(
        compare(&staged, "native_probe_list_map_keys_leak.vl"),
        Verdict::Identical,
        "the value-step probe must answer the same on both backends"
    );
    let output = vilan(&staged)
        .env("VILAN_NATIVE_LEAK_CENSUS", "1")
        .args([
            "run",
            "--backend",
            "rust",
            "native_probe_list_map_keys_leak.vl",
        ])
        .output()
        .expect("run the program natively");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr
            .lines()
            .any(|line| line == "vilan-native: key compositions minted=150 live=0"),
        "a hundred and fifty, none live at exit:\n{stderr}"
    );
}

/// B711 S1b: keys leave nothing live natively. `keys_leak.vl` composes keys
/// with `then` in a loop and stores them in a list, a struct, a map and a
/// closure's capture; at exit no composition is live, and its counted cells
/// are exactly those of its keyless twin.
#[test]
fn keys_composed_keys_leave_nothing_live_natively() {
    let staged = stage();
    std::fs::write(
        staged.join("native_probe_keys_leak.vl"),
        include_str!("native/keys_leak.vl"),
    )
    .expect("write the keyed probe");
    std::fs::write(
        staged.join("native_probe_keys_leak_twin.vl"),
        include_str!("native/keys_leak_twin.vl"),
    )
    .expect("write the keyless twin");
    assert_eq!(
        compare(&staged, "native_probe_keys_leak.vl"),
        Verdict::Identical,
        "the keyed probe must answer the same on both backends"
    );
    let census = |program: &str| {
        let output = vilan(&staged)
            .env("VILAN_NATIVE_LEAK_CENSUS", "1")
            .args(["run", "--backend", "rust", program])
            .output()
            .expect("run the program natively");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let counts = |prefix: &str| {
            stderr
                .lines()
                .find(|line| line.starts_with(prefix))
                .map(|line| {
                    line[prefix.len()..]
                        .split(|character: char| !character.is_ascii_digit())
                        .filter(|piece| !piece.is_empty())
                        .map(|piece| piece.parse::<u64>().expect("a count"))
                        .collect::<Vec<_>>()
                })
        };
        (
            counts("vilan-native: cells minted=")
                .unwrap_or_else(|| panic!("{program} reported no leak census:\n{stderr}")),
            counts("vilan-native: key compositions minted="),
        )
    };
    let (cells, compositions) = census("native_probe_keys_leak.vl");
    let (twin_cells, twin_compositions) = census("native_probe_keys_leak_twin.vl");
    assert_eq!(cells, twin_cells, "keys add no counted cell");
    assert_eq!(
        compositions,
        Some(vec![100, 0]),
        "a hundred compositions, none live at exit"
    );
    assert_eq!(
        twin_compositions, None,
        "a keyless program composes nothing"
    );
}

// ---------------------------------------------------------------------------
// N216 slice 1: a native build says what it is doing.
// ---------------------------------------------------------------------------

/// A program with output on both streams: `out` on standard output, `dbg`'s
/// line on standard error.
const N216_PROBE: &str = "import std::io::print;\n\nfun main() {\n\tlet answer = 42;\n\tprint(\"out\");\n\tdbg(answer);\n}\n";

/// A cargo target directory of this test's own, EMPTIED first: the first-build
/// line is about a target with no debug build in it.
fn n216_cold_target(tag: &str) -> PathBuf {
    let target =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("native-differential-n216-{tag}"));
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(&target).expect("create the cold target directory");
    target
}

fn lines_of(text: &str) -> Vec<&str> {
    // Less cargo waiting on another build's lock: the CLI passes those lines
    // through, and they come and go with what else is building (the whole-set
    // differential runs many native builds at once), so no pin counts them.
    text.lines()
        .filter(|line| {
            !line
                .trim_start()
                .starts_with("Blocking waiting for file lock")
        })
        .collect()
}

/// N216: `vilan run --backend rust` says, on standard error and in order, who
/// chose the backend, that it is building and where, that a first build
/// compiles the runtime, cargo's own progress, and what it runs — and then the
/// program's output is the program's alone: standard output byte for byte,
/// standard error after the `Running` line identical to the JS run's. Into a
/// pipe there is no escape sequence and no carriage return in any of it. A
/// second run with nothing changed says only the backend line and `Running`.
#[test]
fn n216_a_native_run_says_what_it_does_and_leaves_the_streams_to_the_program() {
    let staged = stage();
    let file = "native_probe_n216_run.vl";
    std::fs::write(staged.join(file), N216_PROBE).expect("write the probe program");
    let target = n216_cold_target("run");
    let javascript = run_on_in(&staged, None, file, &target);
    assert_eq!(javascript.code, Some(0), "js: {}", javascript.stderr);

    let cold = vilan_in(&staged, &target)
        .args(["run", "--backend", "rust", file])
        .output()
        .expect("run natively, cold");
    let stderr = String::from_utf8_lossy(&cold.stderr).into_owned();
    assert_eq!(cold.status.code(), Some(0), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&cold.stdout),
        "out\n",
        "stdout is the program's alone"
    );
    assert!(
        !stderr.contains('\u{1b}') && !stderr.contains('\r'),
        "a pipe gets no escape sequence and no carriage return: {stderr:?}"
    );
    let (cli, program) = split_native_stderr(&stderr);
    assert_eq!(
        program, javascript.stderr,
        "after `Running`, the program's own stderr"
    );
    let said = lines_of(cli);
    assert_eq!(
        said[0], "info: building natively (`--backend rust`)",
        "{cli}"
    );
    assert!(
        said[1].starts_with(&format!("Building {file} natively, with cargo in ")),
        "{cli}"
    );
    assert!(
        said[2].starts_with("info: the first native build here compiles the runtime"),
        "{cli}"
    );
    let compiling_runtime = said
        .iter()
        .position(|line| line.trim_start().starts_with("Compiling vilan-rt "))
        .unwrap_or_else(|| panic!("cargo's own progress is passed through: {cli}"));
    assert!(compiling_runtime > 2, "{cli}");
    let last = said.last().expect("a last line");
    assert!(
        last.starts_with("Running ") && last.ends_with(")") && last.contains(" (built in "),
        "the last thing the CLI says is what it runs: {cli}"
    );
    assert!(
        !said
            .iter()
            .any(|line| line.trim_start().starts_with("Finished ")),
        "cargo's closing line is the CLI's to say: {cli}"
    );
    assert!(
        !cli.contains("warning"),
        "no rustc warning reaches the terminal: {cli}"
    );

    let warm = vilan_in(&staged, &target)
        .args(["run", "--backend", "rust", file])
        .output()
        .expect("run natively, warm");
    let stderr = String::from_utf8_lossy(&warm.stderr).into_owned();
    assert_eq!(warm.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&warm.stdout), "out\n");
    let (cli, program) = split_native_stderr(&stderr);
    assert_eq!(program, javascript.stderr);
    let said = lines_of(cli);
    assert_eq!(
        said.len(),
        2,
        "nothing to build is one line besides the backend's: {cli}"
    );
    assert_eq!(said[0], "info: building natively (`--backend rust`)");
    assert!(
        said[1].starts_with("Running ") && said[1].ends_with(" (up to date)"),
        "{cli}"
    );

    let built = vilan_in(&staged, &target)
        .args(["build", "--backend", "rust", file])
        .output()
        .expect("build natively, warm");
    let stderr = String::from_utf8_lossy(&built.stderr).into_owned();
    assert_eq!(built.status.code(), Some(0), "{stderr}");
    let said = lines_of(&stderr);
    assert_eq!(said.len(), 2, "{stderr}");
    assert_eq!(said[0], "info: building natively (`--backend rust`)");
    assert!(
        said[1].starts_with("Up to date natively (checked in "),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&built.stdout);
    assert!(
        stdout.starts_with(&format!("Compiled {file} -> ")) && stdout.lines().count() == 1,
        "`build` says where the binary is on stdout, as it always did: {stdout}"
    );
}

/// N216: the backend line names who chose it — the manifest key, by the
/// manifest's path — and a command on the default backend says nothing of
/// its own: the JS path prints what it always printed.
#[test]
fn n216_the_backend_line_names_the_manifest_and_the_default_says_nothing() {
    let staged = stage();
    let package = staged.join("n216pkg");
    std::fs::create_dir_all(package.join("src")).expect("create the package");
    std::fs::write(
        package.join("vilan.toml"),
        "[package]\nname = \"n216pkg\"\nbackend = \"rust\"\n",
    )
    .expect("write the manifest");
    std::fs::write(package.join("src").join("main.vl"), N216_PROBE).expect("write the program");
    let native = vilan(&staged)
        .args(["run", "n216pkg"])
        .output()
        .expect("run the package natively");
    let stderr = String::from_utf8_lossy(&native.stderr).into_owned();
    assert_eq!(native.status.code(), Some(0), "{stderr}");
    let manifest = Path::new("n216pkg").join("vilan.toml");
    assert_eq!(
        stderr.lines().next(),
        Some(
            format!(
                "info: building natively (`backend = \"rust\"` in {})",
                manifest.display()
            )
            .as_str()
        ),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("info: building natively").count(),
        1,
        "once: {stderr}"
    );

    // The flag overrides the manifest back to the default: no line.
    let javascript = vilan(&staged)
        .args(["run", "--backend", "js", "n216pkg"])
        .output()
        .expect("run the package on the JS backend");
    let said = String::from_utf8_lossy(&javascript.stderr).into_owned();
    assert_eq!(javascript.status.code(), Some(0), "{said}");
    assert_eq!(String::from_utf8_lossy(&javascript.stdout), "out\n");
    assert!(
        !said.contains("info:") && !said.contains("Running"),
        "{said}"
    );
    // And the default, with no manifest key and no flag.
    let file = "native_probe_n216_default.vl";
    std::fs::write(staged.join(file), N216_PROBE).expect("write the probe program");
    let default = run_on(&staged, None, file);
    assert_eq!(default.code, Some(0), "{}", default.stderr);
    assert!(
        !default.stderr.contains("info:") && !default.stderr.contains("Running"),
        "{}",
        default.stderr
    );
}

/// N216: the emitted Rust is not the developer's code, so a rustc warning
/// about it does not reach them now that cargo's output is passed through:
/// an `unreachable_code` after a `ret;` and an `unused_assignments` of a `mut`
/// written twice both warn without the prelude's `allow(warnings)`.
#[test]
fn n216_rustc_warnings_about_the_emitted_rust_do_not_appear() {
    let staged = stage();
    let file = "native_probe_n216_warns.vl";
    std::fs::write(
        staged.join(file),
        "import std::io::print;\n\nfun main() {\n\tmut count = 1;\n\tcount = 2;\n\tlet label = \"x\";\n\tprint(\"done\");\n\tret;\n\tprint(label);\n}\n",
    )
    .expect("write the probe program");
    let built = vilan(&staged)
        .args(["build", "--backend", "rust", file])
        .output()
        .expect("build natively");
    let stderr = String::from_utf8_lossy(&built.stderr).into_owned();
    assert_eq!(built.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("Compiling native_probe_n216_warns "),
        "the program's own crate was compiled in this build, so its warnings would show: {stderr}"
    );
    assert!(!stderr.contains("warning"), "{stderr}");
}
