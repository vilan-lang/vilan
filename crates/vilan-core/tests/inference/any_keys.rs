//! Struct keys, stage S4 (B711, `proposal/struct-keys.md` §3.6 and §4):
//! `AnyKey<S>`, a key made from run-time data — read back from the text
//! `name()` writes (`parse`), listed (`all`), erased from a typed key (`of`)
//! and turned back into one (`typed<F>`, `maybe_typed<F>`) — and keys on the
//! wire by step index, decoded as untrusted input, and in stored data by name.
//! All of it lives in `std::key::erased`, which loads only where it is
//! imported. On the JS backend; the native twin is `native_differential`'s
//! `b711_s4_*` program.
//!
//! One subject module of the `inference` test binary; the harness it is
//! written against lives in `support.rs`.

use crate::support::*;

/// A root with every step a key takes: nested fields, an `Option`'s payload,
/// a variant's payload slots, a list's and an array's positions, and map
/// entries under each key type whose `Hash` reads back.
const PRELUDE: &str = r#"
import std::key::erased::AnyKey;
import std::hash_map::HashMap;

[derive(Hashable, PartialEq)]
struct Id { n: i32, tag: str }
enum Shape { Circle(f64), Rect(f64, f64), Empty }
[derive(Hashable, PartialEq)]
enum Color { Red, Green }
struct Owner { name: str }
struct Meta { owner: str, stars: i32 }
struct Doc {
	title: Option<str>,
	meta: Meta,
	tags: List<str>,
	scores: HashMap<str, i32>,
	shape: Shape,
	grid: [i32; 3],
	owner: Option<Owner>,
	by_n: HashMap<i32, str>,
	by_id: HashMap<Id, str>,
	by_f: HashMap<f64, str>,
	by_flag: HashMap<bool, str>,
	by_color: HashMap<Color, str>,
}

fun doc(): Doc {
	mut scores: HashMap<str, i32> = HashMap::new();
	scores.insert("ada", 3);
	mut by_n: HashMap<i32, str> = HashMap::new();
	by_n.insert(7, "seven");
	mut by_id: HashMap<Id, str> = HashMap::new();
	by_id.insert(Id { n = 1, tag = "x" }, "one");
	mut by_f: HashMap<f64, str> = HashMap::new();
	by_f.insert(1.5, "a");
	mut by_flag: HashMap<bool, str> = HashMap::new();
	by_flag.insert(true, "yes");
	mut by_color: HashMap<Color, str> = HashMap::new();
	by_color.insert(Color::Red, "red");
	Doc {
		title = Some("t"),
		meta = Meta { owner = "ada", stars = 1 },
		tags = ["a", "b", "c"],
		scores,
		shape = Shape::Rect(1.0, 2.0),
		grid = [1, 2, 3],
		owner = Some(Owner { name = "bo" }),
		by_n,
		by_id,
		by_f,
		by_flag,
		by_color,
	}
}

fun parsed(text: str): str {
	match AnyKey<Doc>::parse(text) {
		Some(let key) => key.name(),
		None => "refused",
	}
}
"#;

fn runs(body: &str, expected_stdout: &str) {
    assert_compiles_and_runs(&format!("{PRELUDE}\n{body}"), expected_stdout);
}

// --- parse: what `name()` writes reads back ---------------------------------

/// Every path a literal can write reads back as the same path: its `name()`
/// is the text, and its path equals the literal's (identity, R1).
#[test]
fn b711_s4_parse_reads_back_every_name_a_literal_writes() {
    runs(
        r#"
fun same<F>(key: MaybeKey<Doc, F>) {
	match AnyKey<Doc>::parse(key.name()) {
		Some(let back) => print(i"{key.name()} {back.path() == key.path()}"),
		None => print(i"{key.name()} refused"),
	}
}

fun main() {
	same(Doc.meta.owner);
	same(Doc.meta);
	same(Doc.title::Some);
	same(Doc.shape::Rect.0);
	same(Doc.shape::Rect.1);
	same(Doc.shape::Circle);
	same(Doc.tags[2]);
	same(Doc.grid[1]);
	same(Doc.scores["ada"]);
	same(Doc.owner::Some.name);
	same(Doc.by_n[7]);
	same(Doc.by_id[Id { n = 1, tag = "x" }]);
	same(Doc.by_f[1.5]);
	same(Doc.by_flag[true]);
}
"#,
        "meta.owner true\nmeta true\ntitle::Some true\nshape::Rect.0 true\nshape::Rect.1 true\n\
         shape::Circle true\ntags[2] true\ngrid[1] true\nscores[\"ada\"] true\n\
         owner::Some.name true\nby_n[7] true\nby_id[\"[1,\\\"x\\\"]\"] true\nby_f[1.5] true\n\
         by_flag[true] true\n",
    );
}

/// Text that names no place of `Doc`, or that `name()` would not write for the
/// place it names, is refused — never a key to another place.
#[test]
fn b711_s4_parse_refuses_text_that_names_no_place() {
    runs(
        r#"
fun main() {
	for text in [
		"", "nope", "meta.nobody", ".meta", "meta.", "meta..owner", "meta owner",
		"title::None", "title::Some.0", "shape::Rect", "shape::Rect.2", "shape::Circle.0",
		"shape::Empty", "shape::Rect.01", "tags[02]", "tags[]", "tags[-1]", "tags[1",
		"grid[3]", "scores[ada]", "scores[1]", "scores[\"\\u0061da\"]", "by_n[7.0]",
		"by_n[\"7\"]", "by_f[null]", "by_color[null]", "by_flag[0]", "meta[0]",
		"tags.length", "owner.name", "title::Some::Some",
	] {
		print(i"{text} -> {parsed(text)}");
	}
}
"#,
        "\u{20}-> refused\nnope -> refused\nmeta.nobody -> refused\n.meta -> refused\n\
         meta. -> refused\nmeta..owner -> refused\nmeta owner -> refused\n\
         title::None -> refused\ntitle::Some.0 -> refused\nshape::Rect -> refused\n\
         shape::Rect.2 -> refused\nshape::Circle.0 -> refused\nshape::Empty -> refused\n\
         shape::Rect.01 -> refused\ntags[02] -> refused\ntags[] -> refused\n\
         tags[-1] -> refused\ntags[1 -> refused\ngrid[3] -> refused\n\
         scores[ada] -> refused\nscores[1] -> refused\nscores[\"\\u0061da\"] -> refused\n\
         by_n[7.0] -> refused\nby_n[\"7\"] -> refused\nby_f[null] -> refused\n\
         by_color[null] -> refused\nby_flag[0] -> refused\nmeta[0] -> refused\n\
         tags.length -> refused\nowner.name -> refused\ntitle::Some::Some -> refused\n",
    );
}

/// A field std labels `[internal]` is no member outside std, so it has no
/// name: `parse` refuses it and `all()` leaves it out.
#[test]
fn b711_s4_an_internal_std_field_has_no_name() {
    assert_compiles_and_runs(
        r#"
import std::key::erased::AnyKey;
struct Task { title: str }
fun main() {
	print(AnyKey<Key<Task, str>>::parse("erased") is None);
	print(AnyKey<Key<Task, str>>::all().len());
}
"#,
        "true\n0\n",
    );
}

/// A root that is not a struct, and a resource, name no place.
#[test]
fn b711_s4_a_root_with_no_fields_names_no_place() {
    assert_compiles_and_runs(
        r#"
import std::key::erased::AnyKey;
[resource] struct Handle { fd: i32 }
struct Holds { inner: Option<Handle> }
fun main() {
	print(AnyKey<i32>::all().len());
	print(AnyKey<i32>::parse("x") is None);
	print(AnyKey<Handle>::parse("fd") is None);
	print(AnyKey<Handle>::all().len());
	print(AnyKey<Holds>::parse("inner") is None);
}
"#,
        "0\ntrue\ntrue\n0\ntrue\n",
    );
}

/// A recursive type is a finite shape with a cycle: a path of any depth
/// reads back.
#[test]
fn b711_s4_parse_walks_a_recursive_type() {
    assert_compiles_and_runs(
        r#"
import std::key::erased::AnyKey;
struct Node { label: str, kids: List<Node> }
fun main() {
	let tree = Node { label = "r", kids = [Node { label = "a", kids = [] }, Node { label = "b", kids = [Node { label = "b0", kids = [] }] }] };
	let deep = AnyKey<Node>::parse("kids[1].kids[0].label").unwrap();
	print(deep.maybe_typed<str>().unwrap().get(&tree));
	print(deep.typed<str>() is None);
	print(AnyKey<Node>::parse("kids[1].kids[0].kids[9].label").unwrap().maybe_typed<str>().unwrap().get(&tree));
}
"#,
        "Some(\"b0\")\ntrue\nNone\n",
    );
}

// --- all, of, identity ------------------------------------------------------

/// `all()` lists the top-level fields in declaration order; an erased key is
/// equal to, and hashes as, the typed key of its path; `starts_with` and
/// `Debug` read as the other keys' do.
#[test]
fn b711_s4_all_of_and_identity() {
    runs(
        r#"
fun main() {
	let all = AnyKey<Doc>::all();
	print(all.map(|key| key.name()));
	print(all[1] == AnyKey<Doc>::of(Doc.meta));
	print(all[1].hash() == Doc.meta.hash());
	print(AnyKey<Doc>::of_maybe(Doc.title::Some) == AnyKey<Doc>::parse("title::Some").unwrap());
	let owner = AnyKey<Doc>::parse("meta.owner").unwrap();
	print(owner.starts_with(all[1]));
	print(all[1].starts_with(owner));
	print(owner.debug());
	print(owner.path() == Doc.meta.owner.path());
}
"#,
        "[\"title\", \"meta\", \"tags\", \"scores\", \"shape\", \"grid\", \"owner\", \"by_n\", \"by_id\", \
         \"by_f\", \"by_flag\", \"by_color\"]\ntrue\ntrue\ntrue\ntrue\nfalse\n\
         AnyKey(Doc.meta.owner)\ntrue\n",
    );
}

// --- typed and maybe_typed --------------------------------------------------

/// `typed<F>()` answers a real key: equal to the literal, a place for `s[k]`,
/// `&mut s[k]` and a view return, a `[field_syntax]` door's key; `None` for a
/// path that ends at another type or may miss.
#[test]
fn b711_s4_typed_answers_a_real_key() {
    runs(
        r#"
fun at<S, F>(subject: &mut S, key: Key<S, F>): &mut F borrows subject {
	subject[key]
}

struct Handle<T> { name: str }
impl Handle<type T> {
	[field_syntax]
	fun at<U>(self, key: Key<T, U>): Handle<U> {
		Handle { name = self.name + "/" + key.name() }
	}
}

fun main() {
	mut d = doc();
	let stars = AnyKey<Doc>::parse("meta.stars").unwrap().typed<i32>().unwrap();
	print(stars == Doc.meta.stars);
	print(d[stars]);
	d[stars] = 5;
	d[stars] += 1;
	print(d.meta.stars);
	let view = &mut d[stars];
	view += 10;
	print(d.meta.stars);
	at(&mut d, stars) = 40;
	print(d.meta.stars);
	let handle: Handle<Doc> = Handle { name = "h" };
	print(handle.at(stars).name);
	print(AnyKey<Doc>::parse("meta").unwrap().typed<Meta>().unwrap() == Doc.meta);
	print(AnyKey<Doc>::parse("meta.stars").unwrap().typed<str>() is None);
	print(AnyKey<Doc>::parse("meta").unwrap().typed<Doc>() is None);
	print(AnyKey<Doc>::parse("title::Some").unwrap().typed<str>() is None);
	print(AnyKey<Doc>::parse("tags[0]").unwrap().typed<str>() is None);
}
"#,
        "true\n1\n6\n16\n40\nh/meta.stars\ntrue\ntrue\ntrue\ntrue\ntrue\n",
    );
}

/// `maybe_typed<F>()` answers the partial key of any path ending at an `F`:
/// equal to the literal, and reaching the same place by continuation.
#[test]
fn b711_s4_maybe_typed_answers_a_real_partial_key() {
    runs(
        r#"
fun main() {
	mut d = doc();
	let width = AnyKey<Doc>::parse("shape::Rect.1").unwrap().maybe_typed<f64>().unwrap();
	print(width == Doc.shape::Rect.1);
	print(width.get(&d));
	print(width.put(&mut d, 9.5));
	print(Doc.shape::Rect.1.get(&d));
	let entry = AnyKey<Doc>::parse("scores[\"ada\"]").unwrap().maybe_typed<i32>().unwrap();
	print(entry == Doc.scores["ada"]);
	entry.put(&mut d, 40);
	print(d.scores.get("ada"));
	let one = AnyKey<Doc>::parse("by_id[\"[1,\\\"x\\\"]\"]").unwrap().maybe_typed<str>().unwrap();
	print(one == Doc.by_id[Id { n = 1, tag = "x" }]);
	print(one.get(&d));
	let tag = AnyKey<Doc>::parse("tags[1]").unwrap().maybe_typed<str>().unwrap();
	tag.change(&mut d, |place| { place = "B"; });
	print(d.tags);
	print(AnyKey<Doc>::parse("tags[9]").unwrap().maybe_typed<str>().unwrap().get(&d));
	let total = AnyKey<Doc>::parse("meta.owner").unwrap().maybe_typed<str>().unwrap();
	print(total == Doc.meta.owner.maybe());
	print(total.get(&d));
	print(AnyKey<Doc>::parse("shape::Rect.1").unwrap().maybe_typed<i32>() is None);
}
"#,
        "true\nSome(2.0)\ntrue\nSome(9.5)\ntrue\nSome(40)\ntrue\nSome(\"one\")\n\
         [\"a\", \"B\", \"c\"]\nNone\ntrue\nSome(\"ada\")\ntrue\n",
    );
}

/// In generic code `AnyKey<T>` and `typed<F>` are read at each instance.
#[test]
fn b711_s4_generic_code_reads_each_instance() {
    assert_compiles_and_runs(
        r#"
import std::key::erased::AnyKey;
struct Pair<T> { left: T, right: T }
struct Holder { pair: Pair<i32>, names: Pair<str> }

fun narrow<S, F>(text: str): Option<Key<S, F>> {
	match AnyKey<S>::parse(text) {
		Some(let key) => key.typed<F>(),
		None => None,
	}
}

struct Wrapper<T> { value: T }
impl Wrapper<type T> {
	fun names_of<F>(self): List<str> {
		mut out: List<str> = [];
		for key in AnyKey<T>::all() {
			if key.typed<F>() is Some(_) {
				out.push(key.name());
			}
		}
		out
	}
}

fun main() {
	mut holder = Holder { pair = Pair { left = 1, right = 2 }, names = Pair { left = "l", right = "r" } };
	let right = narrow<Holder, str>("names.right").unwrap();
	print(right == Holder.names.right);
	holder[right] = "R";
	print(holder.names.right);
	print(narrow<Holder, i32>("names.right") is None);
	print(narrow<Pair<i32>, i32>("left") is Some(_));
	print(narrow<Pair<str>, i32>("left") is None);
	let w = Wrapper { value = holder };
	print(w.names_of<Pair<i32>>());
	print(w.names_of<Pair<str>>());
}
"#,
        "true\nR\ntrue\ntrue\ntrue\n[\"pair\"]\n[\"names\"]\n",
    );
}

// --- the wire: by step index ------------------------------------------------

/// The bytes of a few keys, pinned: a key is a list of steps, each a list led
/// by its kind — `[0, field]`, `[1, variant, slot]`, `[2, position]`,
/// `[3, "hash as JSON"]` — and no owner or name rides.
#[test]
fn b711_s4_the_wire_format_is_pinned() {
    runs(
        r#"
import std::json::encode_json;
import std::binary::encode_binary;

fun main() {
	print(encode_json(Doc.meta.owner));
	print(encode_json(Doc.shape::Rect.1));
	print(encode_json(Doc.tags[2]));
	print(encode_json(Doc.scores["ada"]));
	print(encode_json(Doc.owner::Some.name));
	print(encode_json(AnyKey<Doc>::parse("grid[1]").unwrap()));
	print(encode_binary(Doc.meta.owner).to_hex());
	print(encode_binary(Doc.shape::Rect.1).to_hex());
	print(encode_binary(Doc.scores["ada"]).to_hex());
}
"#,
        "[[0,1],[0,0]]\n[[0,4],[1,1,1]]\n[[0,2],[2,2]]\n[[0,3],[3,\"\\\"ada\\\"\"]]\n\
         [[0,6],[1,0,0],[0,0]]\n[[0,5],[2,1]]\n\
         02000000020000000000000001000000020000000000000000000000\n\
         0200000002000000000000000400000003000000010000000100000001000000\n\
         020000000200000000000000030000000200000003000000050000002261646122\n",
    );
}

/// A decode round-trips every kind of step, through both codecs, to a key
/// equal to the one encoded.
#[test]
fn b711_s4_a_decode_round_trips() {
    runs(
        r#"
import std::json::{ decode_json, encode_json };
import std::binary::{ decode_binary, encode_binary };

fun main() {
	let key: Key<Doc, str> = decode_json(encode_json(Doc.meta.owner)).unwrap();
	print(key == Doc.meta.owner);
	mut d = doc();
	d[key] = "cy";
	print(d.meta.owner);
	let partial: MaybeKey<Doc, str> = decode_binary(encode_binary(Doc.owner::Some.name)).unwrap();
	print(partial == Doc.owner::Some.name);
	print(partial.get(&d));
	let entry: MaybeKey<Doc, str> = decode_json(encode_json(Doc.by_id[Id { n = 1, tag = "x" }])).unwrap();
	print(entry.get(&d));
	let any: AnyKey<Doc> = decode_binary(encode_binary(AnyKey<Doc>::parse("tags[2]").unwrap())).unwrap();
	print(any.name());
	let total: MaybeKey<Doc, i32> = decode_json("[[0,1],[0,1]]").unwrap();
	print(total == Doc.meta.stars.maybe());
}
"#,
        "true\ncy\ntrue\nSome(\"bo\")\nSome(\"one\")\ntags[2]\ntrue\n",
    );
}

/// Hostile bytes: every step out of range, of the wrong kind for its place, of
/// the wrong length, negative, ending at another type, or (for a `Key`)
/// passing a step that may miss, is a decode error — never a key.
#[test]
fn b711_s4_a_hostile_decode_is_an_error() {
    runs(
        r#"
import std::json::decode_json;

fun key(text: str): str {
	let read: Result<Key<Doc, str>, str> = decode_json(text);
	match read {
		Ok(let key) => i"Ok({key.name()})",
		Err(let reason) => reason,
	}
}

fun partial(text: str): str {
	let read: Result<MaybeKey<Doc, i32>, str> = decode_json(text);
	match read {
		Ok(let key) => i"Ok({key.name()})",
		Err(let reason) => reason,
	}
}

fun main() {
	print(key("[[0,1],[0,0]]"));
	print(key("[]"));
	print(key("[[0,99]]"));
	print(key("[[0,-1]]"));
	print(key("[[0,1]]"));
	print(key("[[0,1],[0,1]]"));
	print(key("[[0,2],[2,0]]"));
	print(key("[[1,1]]"));
	print(key("[[0,1,0],[0,0]]"));
	print(key("[[0,1],[7,0]]"));
	print(key("[[0,0],[1,0,0]]"));
	print(key("[[0,6],[1,1,0],[0,0]]"));
	print(key("[[0,1],[0,0],[0,0]]"));
	print(key("[[0,1],[0,0]"));
	print(key("not json"));
	print(key("[[0,1],[0,0]],[0,0]"));
	print(partial("[[0,3],[3,\"\\\"ada\\\"\"]]"));
	print(partial("[[0,3],[3,\"1\"]]"));
	print(partial("[[0,3],[3,\"\\\"\\\\u0061da\\\"\"]]"));
	print(partial("[[0,4],[1,0,1]]"));
	print(partial("[[0,4],[1,2,0]]"));
	print(partial("[[0,5],[2,3]]"));
	print(partial("[[0,7],[3,\"\\\"7\\\"\"]]"));
	print(partial("[[0,9],[3,\"null\"]]"));
	print(partial("[[0,11],[3,\"0\"]]"));
	print(partial("[[0,10],[3,\"0\"]]"));
	print(partial("[[0,1],[0,1]]"));
	print(partial("[[0,1000000],[0,1]]"));
}
"#,
        "Ok(meta.owner)\na key has at least one step\na key's step 0 names no place of its root\n\
         a key's step 0 names no place of its root\n\
         the key `meta` reaches a place of another type\n\
         the key `meta.stars` reaches a place of another type\n\
         the key `tags[0]` may miss, and a `Key` always reaches its place: read it as a `MaybeKey`\n\
         a key's step 0 names no place of its root\na key's step 0 names no place of its root\n\
         a key's step 1 names no place of its root\n\
         the key `title::Some` may miss, and a `Key` always reaches its place: read it as a `MaybeKey`\n\
         a key's step 1 names no place of its root\na key's step 2 names no place of its root\n\
         malformed JSON\nmalformed JSON\nmalformed JSON\nOk(scores[\"ada\"])\n\
         a key's step 1 names no place of its root\na key's step 1 names no place of its root\n\
         a key's step 1 names no place of its root\na key's step 1 names no place of its root\n\
         a key's step 1 names no place of its root\na key's step 1 names no place of its root\n\
         a key's step 1 names no place of its root\n\
         the key `by_color[0]` reaches a place of another type\n\
         a key's step 1 names no place of its root\n\
         Ok(meta.stars)\na key's step 0 names no place of its root\n",
    );
}

/// A binary frame that claims more steps than it holds fails at the first
/// missing one, and stops reading: the count is untrusted too.
#[test]
fn b711_s4_a_frame_claiming_more_steps_than_it_holds_is_an_error() {
    runs(
        r#"
import std::binary::decode_binary;
import std::bytes::Bytes;

fun main() {
	let frame = Bytes::alloc(4);
	frame.set_u32(0, 2147483647);
	let read: Result<AnyKey<Doc>, str> = decode_binary(frame);
	print(read is Err(_));
	let short = Bytes::alloc(12);
	short.set_u32(0, 2);
	short.set_u32(4, 2);
	let truncated: Result<Key<Doc, str>, str> = decode_binary(short);
	print(truncated is Err(_));
}
"#,
        "true\ntrue\n",
    );
}

// --- stored data: by name ---------------------------------------------------

/// A key in stored data is its `name()`; reading it back goes through `parse`
/// (and `typed`), so a name that names no field of the key's type is an error.
#[test]
fn b711_s4_stored_data_goes_by_name() {
    runs(
        r#"
import std::json::{ FromJson, Json };

[derive(Json, PartialEq)]
struct Saved { key: Key<Doc, str>, partial: MaybeKey<Doc, str>, any: AnyKey<Doc> }

fun main() {
	let saved = Saved { key = Doc.meta.owner, partial = Doc.owner::Some.name, any = AnyKey<Doc>::parse("scores[\"ada\"]").unwrap() };
	let text = saved.to_json();
	print(text);
	let again = Saved::from_json(text).unwrap();
	print(again == saved);
	print(again.key == Doc.meta.owner);
	print(Saved::from_json("{\"key\":\"meta.stars\",\"partial\":\"title::Some\",\"any\":\"title\"}"));
	print(Saved::from_json("{\"key\":\"title::Some\",\"partial\":\"title::Some\",\"any\":\"title\"}"));
	print(Saved::from_json("{\"key\":\"meta.owner\",\"partial\":\"shape::Rect.0\",\"any\":\"title\"}"));
	print(Saved::from_json("{\"key\":\"meta.owner\",\"partial\":\"title::Some\",\"any\":\"nobody\"}"));
	print(Saved::from_json("{\"key\":\"meta.owner\",\"partial\":\"title::Some\",\"any\":3}"));
}
"#,
        "{\"key\":\"meta.owner\",\"partial\":\"owner::Some.name\",\"any\":\"scores[\\\"ada\\\"]\"}\n\
         true\ntrue\nErr(\"`meta.stars` reaches a place of another type\")\n\
         Err(\"`title::Some` may miss, and a `Key` always reaches its place: read it as a `MaybeKey`\")\n\
         Err(\"`shape::Rect.0` reaches a place of another type\")\n\
         Err(\"`nobody` names no place of the key's root\")\nErr(\"expected a string\")\n",
    );
}

/// An entry under a key type the program declares reads back whatever kind of
/// `Hash` its `Hashable` answers — a derived one (the JSON text of the value,
/// an enum's and an `Option`'s too) and a hand-written one (a number here) —
/// and reaches the entry on the far side of the wire. An entry of a kind the
/// type never makes is a place nothing is at; `null`, the one spelling two
/// hashes share (a `NaN`'s and an infinity's), is refused under every key
/// type. And a POSITION the wire's `i32` lane cannot carry — at or past
/// 2^31 - 1, where a larger index would wrap into another position and where
/// the native JSON reader lands every larger number — is written as `-1` and
/// refused when read: the decode fails, and never answers a key to another
/// position. `parse` reads such a position by its text, which no lane bounds.
/// The program is `native_differential`'s twin, so both backends print this.
#[test]
fn b711_s4_declared_key_types_read_back_and_a_position_past_the_wire_lane_is_refused() {
    assert_compiles_and_runs(
        include_str!("../../../vilan-cli/tests/native/any_keys_entries.vl"),
        EXPECTED_ENTRIES,
    );
}

const EXPECTED_ENTRIES: &str = r#"by_id[7] -> seven
by_color["[1]"] -> green
by_color["[2,1,\"x\"]"] -> mix
by_opt["[0,1]"] -> one
by_opt["[1]"] -> none
by_id[8] -> nothing there
by_id["7"] -> nothing there
by_color[0] -> nothing there
by_id[null] -> refused
by_color[null] -> refused
by_opt[null] -> refused
tags[4294967297]
[[0,3],[2,-1]]
[[0,3],[2,-1]]
[[0,3],[2,2147483646]]
a key's step 1 names no place of its root
tags[2147483646]
true
a key's step 1 names no place of its root
a key's step 1 names no place of its root
tags[1]
true
"#;

// --- the module loads only where it is imported -----------------------------

/// A key on the wire in a program that never imports `std::key::erased` is
/// refused as not `Wire`, and the refusal names the import.
#[test]
fn b711_s4_a_key_on_the_wire_without_the_module_names_the_import() {
    assert_fails_with(
        r#"
import std::json::encode_json;
struct Task { title: str }
fun main() {
	print(encode_json(Task.title));
}
"#,
        "'Key<Task, str>' does not implement trait 'Wire', required by a generic bound of this \
         call; a key is `Wire` (by its steps' positions) through `std::key::erased`, which loads \
         only where it is imported: add `import std::key::erased;`",
    );
    assert_fails_with(
        r#"
struct Task { title: str }
[derive(Wire)]
struct Message { key: MaybeKey<Task, str> }
fun main() {}
"#,
        "or a type with an `impl .. with Wire`); a key is `Wire` (by its steps' positions) through \
         `std::key::erased`, which loads only where it is imported: add `import std::key::erased;`",
    );
    assert_compiles_and_runs(
        r#"
import std::json::encode_json;
import std::key::erased;
struct Task { title: str }
fun main() {
	print(encode_json(Task.title));
}
"#,
        "[[0,0]]\n",
    );
}

/// A program that does not import the module builds no shape: its emitted
/// code holds none of the module's functions.
#[test]
fn b711_s4_a_program_without_the_module_carries_none_of_it() {
    let js = compile(
        r#"
struct Task { title: str }
fun main() {
	let key = Task.title;
	print(key.name());
}
"#,
    )
    .expect("compiles");
    for needle in ["AnyKey", "shape_of", "locate", "parse_path"] {
        assert!(
            !js.contains(needle),
            "`{needle}` in a program without AnyKey:\n{js}"
        );
    }
}
