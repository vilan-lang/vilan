//! Struct keys, slice S3b (B711, `proposal/struct-keys.md` §3.4, R5): steps
//! that HOLD a value — a `List`'s or a fixed array's position
//! (`Doc.tags[i]`) and a `HashMap`'s entry (`Doc.scores[name]`) — as
//! `MaybeKey` steps, the bracket evaluated where the literal is written; the
//! same steps as methods for generic code (`k.at(i)`, `k.entry(key)`); their
//! identity (a position by its index, an entry by its key's `Hash`); and the
//! refusals. On the JS backend; the native twins are `native_differential`'s
//! `list_map_keys_*` programs.
//!
//! One subject module of the `inference` test binary; the harness it is
//! written against lives in `support.rs`.

use crate::support::*;

/// A struct with every collection a value step reaches, and some it does not.
const VALUE_PRELUDE: &str = r#"
import std::hash_map::HashMap;

struct Row { name: str, note: Option<str> }
struct Doc {
	tags: List<str>,
	scores: HashMap<str, i32>,
	grid: [i32; 4],
	rows: List<Row>,
	matrix: List<List<i32>>,
	maybe_tags: Option<List<str>>,
	notes: List<Option<str>>,
}

fun doc(): Doc {
	mut scores: HashMap<str, i32> = HashMap::new();
	scores.insert("ada", 3);
	scores.insert("bo", 5);
	Doc {
		tags = ["a", "b", "c"],
		scores,
		grid = [1, 2, 3, 4],
		rows = [Row { name = "r0", note = None }, Row { name = "r1", note = Some("n") }],
		matrix = [[1, 2], [3, 4]],
		maybe_tags = Some(["x"]),
		notes = [None, Some("y")],
	}
}
"#;

fn value_runs(body: &str, expected_stdout: &str) {
    assert_compiles_and_runs(&format!("{VALUE_PRELUDE}\n{body}"), expected_stdout);
}

fn value_refused(body: &str, message_part: &str) {
    assert_fails_with(&format!("{VALUE_PRELUDE}\n{body}"), message_part);
}

// --- the literal ------------------------------------------------------------

/// Each literal form is a `MaybeKey` of the place's type — the annotations
/// are the assertion: a list position, a map entry, an array position, a
/// field past a position, a variant step past a field past a position, two
/// positions, a position past a variant step, and a variant step past a
/// position.
#[test]
fn list_map_keys_every_literal_form_is_a_maybe_key_of_the_place_type() {
    value_runs(
        r#"
        fun main() {
            let i: usize = 1;
            let tag: MaybeKey<Doc, str> = Doc.tags[2];
            let held: MaybeKey<Doc, str> = Doc.tags[i];
            let score: MaybeKey<Doc, i32> = Doc.scores["ada"];
            let cell: MaybeKey<Doc, i32> = Doc.grid[3];
            let name: MaybeKey<Doc, str> = Doc.rows[i].name;
            let note: MaybeKey<Doc, str> = Doc.rows[1].note::Some;
            let entry: MaybeKey<Doc, i32> = Doc.matrix[1][0];
            let first: MaybeKey<Doc, str> = Doc.maybe_tags::Some[0];
            let noted: MaybeKey<Doc, str> = Doc.notes[i]::Some;
            let d = doc();
            print(tag.get(&d));
            print(held.get(&d));
            print(score.get(&d));
            print(cell.get(&d));
            print(name.get(&d));
            print(note.get(&d));
            print(entry.get(&d));
            print(first.get(&d));
            print(noted.get(&d));
        }
        "#,
        "Some(\"c\")\nSome(\"b\")\nSome(3)\nSome(4)\nSome(\"r1\")\nSome(\"n\")\nSome(3)\nSome(\"x\")\nSome(\"y\")\n",
    );
}

/// The bracket is any expression, evaluated ONCE, where the literal is
/// written: the key holds the value, so a later change to what the bracket
/// read does not move the key, and a key used twice runs the bracket once.
#[test]
fn list_map_keys_the_bracket_is_evaluated_once_where_the_literal_is_written() {
    value_runs(
        r#"
        fun next(counter: &mut usize): usize {
            counter += 1;
            *counter
        }

        fun main() {
            mut counter: usize = 0;
            let d = doc();
            let key = Doc.tags[next(&mut counter)];
            print(key.get(&d));
            print(key.get(&d));
            print(counter);
            mut at: usize = 0;
            let first = Doc.tags[at];
            at = 2;
            print(first.get(&d));
            print(Doc.tags[at].get(&d));
            mut who = "ada";
            let ada = Doc.scores[who];
            who = "bo";
            print(ada.get(&d));
            print(Doc.scores[who].get(&d));
            print(Doc.tags[next(&mut counter)].get(&d));
            print(counter);
        }
        "#,
        "Some(\"b\")\nSome(\"b\")\n1\nSome(\"a\")\nSome(\"c\")\nSome(3)\nSome(5)\nSome(\"c\")\n2\n",
    );
}

/// A scalar VIEW as the bracket is read through: the key holds the value it
/// viewed when the literal was written.
#[test]
fn list_map_keys_a_view_bracket_is_read_through() {
    value_runs(
        r#"
        fun key_at(at: &usize): MaybeKey<Doc, str> {
            Doc.tags[at]
        }

        fun score_of(who: &str): MaybeKey<Doc, i32> {
            Doc.scores[who]
        }

        fun main() {
            let d = doc();
            mut at: usize = 1;
            let key = key_at(&at);
            at = 0;
            print(key.get(&d));
            print(key_at(&at).get(&d));
            let who = "bo";
            print(score_of(&who).get(&d));
        }
        "#,
        "Some(\"b\")\nSome(\"a\")\nSome(5)\n",
    );
}

// --- access -----------------------------------------------------------------

/// The four continuations through a position, on a hit and past the end: a
/// miss is `None` / `false`, never a panic, and `put` past the end pushes
/// nothing.
#[test]
fn list_map_keys_a_position_misses_past_the_end_and_creates_nothing() {
    value_runs(
        r#"
        fun main() {
            mut d = doc();
            print(Doc.tags[1].get(&d));
            print(Doc.tags[3].get(&d));
            print(Doc.tags[1].view(&d, |t| print(*t)));
            print(Doc.tags[9].view(&d, |t| print(*t)));
            print(Doc.tags[0].change(&mut d, |t| { t = *t + "!"; }));
            print(Doc.tags[3].change(&mut d, |t| { t = "never"; }));
            print(Doc.tags[2].put(&mut d, "z"));
            print(Doc.tags[3].put(&mut d, "pushed?"));
            print(d.tags);
            print(Doc.grid[3].put(&mut d, 40));
            print(Doc.grid[2].change(&mut d, |cell| { cell += 30; }));
            print(d.grid);
            print(Doc.rows[1].name.put(&mut d, "renamed"));
            print(Doc.rows[5].name.put(&mut d, "never"));
            print(d.rows.len());
            print(d.rows[1].name);
            print(Doc.matrix[0][1].put(&mut d, 20));
            print(Doc.matrix[0][7].put(&mut d, 70));
            print(d.matrix);
        }
        "#,
        "Some(\"b\")\nNone\nb\ntrue\nfalse\ntrue\nfalse\ntrue\nfalse\n[\"a!\", \"b\", \"z\"]\n\
         true\ntrue\n[1, 2, 33, 40]\ntrue\nfalse\n2\nrenamed\ntrue\nfalse\n[[1, 20], [3, 4]]\n",
    );
}

/// The four continuations through an entry, on a held key and an absent one:
/// a miss is `None` / `false`, and `put` under an absent key inserts nothing.
#[test]
fn list_map_keys_an_entry_misses_where_the_map_holds_no_key_and_creates_nothing() {
    value_runs(
        r#"
        fun main() {
            mut d = doc();
            print(Doc.scores["ada"].get(&d));
            print(Doc.scores["cy"].get(&d));
            print(Doc.scores["bo"].view(&d, |s| print(*s)));
            print(Doc.scores["cy"].view(&d, |s| print(*s)));
            print(Doc.scores["ada"].change(&mut d, |s| { s += 10; }));
            print(Doc.scores["cy"].change(&mut d, |s| { s += 10; }));
            print(Doc.scores["bo"].put(&mut d, 50));
            print(Doc.scores["cy"].put(&mut d, 1));
            print(d.scores.len());
            print(d.scores.get("ada"));
            print(d.scores.get("bo"));
            print(d.scores.contains_key("cy"));
            print(d.scores.keys());
        }
        "#,
        "Some(3)\nNone\n5\ntrue\nfalse\ntrue\nfalse\ntrue\nfalse\n2\nSome(13)\nSome(50)\nfalse\n[\"ada\", \"bo\"]\n",
    );
}

/// An entry after a removal and after a `slot` left `None` (the table's
/// tombstone) misses; an entry written through `slot` is reached in place.
#[test]
fn list_map_keys_an_entry_reads_the_map_s_live_slots_only() {
    value_runs(
        r#"
        fun main() {
            mut d = doc();
            d.scores.remove("ada");
            print(Doc.scores["ada"].get(&d));
            print(Doc.scores["ada"].put(&mut d, 1));
            d.scores.slot("cy");
            print(Doc.scores["cy"].get(&d));
            d.scores.slot("cy") = Some(7);
            print(Doc.scores["cy"].get(&d));
            print(Doc.scores["cy"].put(&mut d, 8));
            print(d.scores.get("cy"));
        }
        "#,
        "None\nfalse\nNone\nSome(7)\ntrue\nSome(8)\n",
    );
}

/// A struct map key is found by its OWN `Hashable` impl — the map's lookup —
/// so a key that hashes by a subset of its fields reaches the entry a map
/// keeps under any key of that subset.
#[test]
fn list_map_keys_an_entry_is_found_by_the_key_type_s_own_hash() {
    assert_compiles_and_runs(
        r#"
        import std::hash_map::HashMap;
        import std::hash::{ Hash, Hashable, canonical_hash };

        struct Tag { id: i32, label: str }

        impl Tag with Hashable {
            fun hash(self): Hash {
                canonical_hash(self.id)
            }
        }

        struct Doc { by_tag: HashMap<Tag, str> }

        fun main() {
            mut by_tag: HashMap<Tag, str> = HashMap::new();
            by_tag.insert(Tag { id = 1, label = "one" }, "first");
            let d = Doc { by_tag };
            print(Doc.by_tag[Tag { id = 1, label = "other" }].get(&d));
            print(Doc.by_tag[Tag { id = 2, label = "one" }].get(&d));
            print(Doc.by_tag[Tag { id = 1, label = "x" }] == Doc.by_tag[Tag { id = 1, label = "y" }]);
        }
        "#,
        "Some(\"first\")\nNone\ntrue\n",
    );
}

/// The continuations keep nothing they are handed (S3a), so a closure
/// capturing a VIEW may be handed to `view` and `change` through a value
/// step; `put` keeps its value, so a view-capturing closure put through one
/// is refused as the direct store is.
#[test]
fn list_map_keys_put_through_a_value_step_refuses_a_view_capturing_closure() {
    let holder = r#"
        struct Holder { fs: List<|| i32>, counts: List<i32> }
    "#;
    assert_fails_with(
        &format!(
            r#"{holder}
            fun stash(h: &mut Holder, n: &i32) {{
                Holder.fs[0].put(h, || *n);
            }}

            fun main() {{
                mut h = Holder {{ fs = [|| 0], counts = [] }};
                let n = 4;
                stash(&mut h, &n);
            }}
            "#
        ),
        "a view cannot escape its scope",
    );
    assert_compiles_and_runs(
        &format!(
            r#"{holder}
            fun total(h: &Holder, acc: &mut i32): bool {{
                Holder.counts[1].view(h, |count| {{
                    acc = *acc + *count;
                }})
            }}

            fun main() {{
                let h = Holder {{ fs = [], counts = [1, 2] }};
                mut sum = 10;
                print(total(&h, &mut sum));
                print(sum);
            }}
            "#
        ),
        "true\n12\n",
    );
}

// --- methods ----------------------------------------------------------------

/// `k.at(i)` on a key (either kind) whose field is a `List` or a fixed array,
/// and `k.entry(key)` on one whose field is a `HashMap`, are the value
/// steps for generic code: equal to the literal, and reaching its place.
#[test]
fn list_map_keys_at_and_entry_are_the_steps_for_generic_code() {
    value_runs(
        r#"
        fun nth<S>(key: Key<S, List<str>>, at: usize, subject: &S): Option<str> {
            key.at(at).get(subject)
        }

        fun score<S>(key: Key<S, HashMap<str, i32>>, who: str, subject: &mut S): bool {
            key.entry(who).change(subject, |s| { s += 1; })
        }

        fun main() {
            mut d = doc();
            print(nth(Doc.tags, 1, &d));
            print(nth(Doc.tags, 8, &d));
            print(score(Doc.scores, "ada", &mut d));
            print(score(Doc.scores, "cy", &mut d));
            print(d.scores.get("ada"));
            print(Doc.tags.at(2) == Doc.tags[2]);
            print(Doc.scores.entry("bo") == Doc.scores["bo"]);
            print(Doc.grid.at(1).get(&d));
            print(Doc.grid.at(1) == Doc.grid[1]);
            print(Doc.maybe_tags.some().at(0) == Doc.maybe_tags::Some[0]);
            print(Doc.maybe_tags.some().at(0).get(&d));
            print(Doc.rows.at(1).then(Row.name) == Doc.rows[1].name);
            print(Doc.matrix.at(1).at(1).get(&d));
        }
        "#,
        "Some(\"b\")\nNone\ntrue\nfalse\nSome(4)\ntrue\ntrue\nSome(2)\ntrue\ntrue\nSome(\"x\")\ntrue\nSome(4)\n",
    );
}

// --- identity ---------------------------------------------------------------

/// K3-K5 over value steps: a position is identified by its index, an entry
/// by its key's hash, however written; two positions (or two entries) of one
/// parent are disjoint places, and a write through one leaves the other's
/// read alone; a path past a value step starts with it and with its field;
/// a table keyed by keys finds a position however it was written.
#[test]
fn list_map_keys_identity_is_the_position_or_the_key_s_hash() {
    value_runs(
        r#"
        fun main() {
            let i: usize = 1;
            print(Doc.tags[1] == Doc.tags[i]);
            print(Doc.tags[1] == Doc.tags[2]);
            print(Doc.scores["ada"] == Doc.scores["ada"]);
            print(Doc.scores["ada"] == Doc.scores["bo"]);
            print(Doc.tags[1].starts_with(Doc.tags[2]) || Doc.tags[2].starts_with(Doc.tags[1]));
            print(Doc.rows[1].name.starts_with(Doc.rows[1]));
            print(Doc.rows[1].name.starts_with(Doc.rows));
            print(Doc.rows[1].name.starts_with(Doc.rows[0]));
            print(Doc.scores["ada"].starts_with(Doc.scores));
            // K4: disjoint places.
            let before = doc();
            mut d = doc();
            Doc.tags[1].put(&mut d, "z");
            Doc.scores["ada"].put(&mut d, 0);
            print(Doc.tags[2].get(&d) == Doc.tags[2].get(&before));
            print(Doc.tags[0].get(&d) == Doc.tags[0].get(&before));
            print(Doc.scores["bo"].get(&d) == Doc.scores["bo"].get(&before));
            // K5.
            print(Doc.rows.at(1).then(Row.name).path() == Doc.rows.at(1).path().then(Row.name.path()));
            // A table keyed by keys.
            mut seen: HashMap<MaybeKey<Doc, str>, i32> = HashMap::new();
            seen.insert(Doc.tags[1], 1);
            print(seen.get(Doc.tags.at(i)));
            print(seen.get(Doc.tags[2]));
        }
        "#,
        "true\nfalse\ntrue\nfalse\nfalse\ntrue\ntrue\nfalse\ntrue\ntrue\ntrue\ntrue\ntrue\nSome(1)\nNone\n",
    );
}

/// A value step's `KeyStep`: no owner (it belongs to no declaration), no
/// name, `index()` the position (`0` for an entry), no payload `position()`,
/// and it may miss. A position step and an entry step are never the same
/// step, even at the same number.
#[test]
fn list_map_keys_a_value_step_s_key_step_answers() {
    assert_compiles_and_runs(
        r#"
        import std::hash_map::HashMap;
        import std::hash::canonical_hash;

        struct Doc { tags: List<str>, by_index: HashMap<usize, str> }

        fun main() {
            let position = Doc.tags[2].path().steps()[1];
            print(position.owner() == "");
            print(position.name() == "");
            print(position.index());
            print(position.position());
            print(position.may_miss());
            let entry = Doc.by_index[2].path().steps()[1];
            print(entry.owner() == "");
            print(entry.index());
            print(entry.position());
            print(entry.may_miss());
            print(canonical_hash(position) == canonical_hash(entry));
            print(Doc.tags.path().steps()[0].may_miss());
        }
        "#,
        "true\ntrue\n2\nNone\ntrue\ntrue\n0\nNone\ntrue\nfalse\nfalse\n",
    );
}

/// `name()` spells a position as written (`tags[2]`), and an entry by its
/// key's `Hash` as JSON text (`scores["ada"]`, a number bare, a struct key's
/// canonical text quoted); `Debug` spells the whole key as written.
#[test]
fn list_map_keys_name_and_debug_spell_a_value_step() {
    assert_compiles_and_runs(
        r#"
        import std::hash_map::HashMap;
        import std::hash::Hashable;

        [derive(Hashable)]
        struct Id { n: i32 }
        struct Row { name: str }
        struct Doc { tags: List<str>, scores: HashMap<str, i32>, by_n: HashMap<i32, Row>, by_id: HashMap<Id, str>, rows: List<Row> }

        fun main() {
            let i: usize = 4;
            print(Doc.tags[2].name());
            print(Doc.tags[i].name());
            print(Doc.scores["ada"].name());
            print(Doc.by_n[7].name.name());
            print(Doc.by_id[Id { n = 1 }].name());
            print(Doc.rows[0].name.debug());
            print(Doc.scores["a\"b"].name());
            print(Doc.rows[1].path().debug());
        }
        "#,
        "tags[2]\ntags[4]\nscores[\"ada\"]\nby_n[7].name\nby_id[\"[1]\"]\nDoc.rows[0].name\nscores[\"a\\\"b\"]\nKeyPath(Doc.rows[1])\n",
    );
}

/// Value steps fold in a `const` expression, and so does a function that
/// reaches places through them (the const evaluator walks positions and
/// entries as the emitted helpers do).
#[test]
fn list_map_keys_fold_in_a_const_expression() {
    value_runs(
        r#"
        fun grown(): Doc {
            mut d = doc();
            Doc.tags[1].put(&mut d, "z");
            Doc.scores["ada"].change(&mut d, |s| { s += 4; });
            Doc.scores["cy"].put(&mut d, 1);
            let held: MaybeKey<Doc, i32> = Doc.scores["bo"];
            held.change(&mut d, |s| { s += 100; });
            Doc.grid[0].put(&mut d, 9);
            d
        }

        fun main() {
            print(const Doc.tags[1].get(&doc()));
            print(const Doc.tags[5].get(&doc()));
            print(const Doc.scores["ada"].name());
            let key = const Doc.tags[1];
            print(key.get(&doc()));
            let entry = const Doc.scores["bo"];
            print(entry.get(&doc()));
            let d = const grown();
            print(d.tags);
            print(d.scores.get("ada"));
            print(d.scores.get("bo"));
            print(d.scores.len());
            print(d.grid);
        }
        "#,
        "Some(\"b\")\nNone\nscores[\"ada\"]\nSome(\"b\")\nSome(5)\n[\"a\", \"z\", \"c\"]\nSome(7)\nSome(105)\n2\n[9, 2, 3, 4]\n",
    );
}

// --- refusals ---------------------------------------------------------------

/// A position takes a `usize`; a map entry the map's key type.
#[test]
fn list_map_keys_a_bracket_of_the_wrong_type_is_refused() {
    value_refused(
        "fun main() { let n: i32 = 1; let k = Doc.tags[n]; }",
        "`Doc.tags` is a `List<str>`, so its position step takes a `usize`, the index `xs[i]` \
         takes, and `n` has type `i32`; convert it with `.as_usize()`",
    );
    value_refused(
        "fun main() { let k = Doc.grid[true]; }",
        "`Doc.grid` is a `[i32; 4]`, so its position step takes a `usize`",
    );
    value_refused(
        "fun main() { let k = Doc.scores[3]; }",
        "`Doc.scores` is a `HashMap<str, i32>`, so its entry step takes the map's key type, \
         `str`, and `3` has type `i32`",
    );
}

/// A map whose own key type did not resolve has its diagnostic where the type
/// is written; the entry step adds no second sentence about `unknown`.
#[test]
fn list_map_keys_a_bracket_is_not_checked_against_a_type_that_did_not_resolve() {
    let source = "import std::hash_map::HashMap;\n\
                  struct Doc { by: HashMap<Missing, str> }\n\
                  fun main() { let k = Doc.by[7]; }";
    assert_fails_with(source, "cannot find type 'Missing'");
    assert_fails_without(source, "entry step takes the map's key type");
}

/// An array position the type proves is never there names no place.
#[test]
fn list_map_keys_an_array_position_out_of_its_type_s_range_is_refused() {
    value_refused(
        "fun main() { let k = Doc.grid[4]; }",
        "`Doc.grid` is a `[i32; 4]`, whose positions are 0 to 3: `[4]` is never there, so it \
         names no place a key can reach",
    );
}

/// Only a `List`, a fixed array and a `HashMap` take a value step (R13): a
/// set, a tuple, a reactive cell, a struct and a scalar are refused, each
/// naming what does.
#[test]
fn list_map_keys_a_value_step_into_no_collection_is_refused() {
    let prelude = r#"
        import std::hash_set::HashSet;
        import std::reactive::SignalCell;
        struct Grid { cells: List<i32> }
        struct Doc { set: HashSet<str>, pair: (i32, i32), cell: SignalCell<i32>, grid: Grid, n: i32 }
    "#;
    let rule = "a value step (`[..]`) in a key reaches a `List`'s or a fixed array's position, \
                or a `HashMap`'s entry, and nothing else: ";
    for (step, reason) in [
        (
            "Doc.set[\"x\"]",
            "`Doc.set` is a `HashSet`, which holds no place per member: test one with \
             `.contains(..)`",
        ),
        (
            "Doc.pair[0]",
            "`Doc.pair` is a tuple, and a key does not step into a tuple's positions",
        ),
        (
            "Doc.cell[0]",
            "`Doc.cell` is a `SignalCell<i32>`, which has no places a key can name",
        ),
        (
            "Doc.grid[0]",
            "`Doc.grid` is a `Grid`, a struct: a key reaches its fields with a field step \
             (`Doc.grid.cells`), and a type defines no steps of its own",
        ),
        (
            "Doc.n[0]",
            "`Doc.n` is a `i32`, which has no places a key can name",
        ),
    ] {
        assert_fails_with(
            &format!("{prelude}\nfun main() {{ let k = {step}; }}"),
            &format!("{rule}{reason}"),
        );
    }
}

/// A key held in a value takes its value steps as methods; `[..]` on it is
/// a subscript of a key, refused with the methods named. A `MaybeKey` with a
/// value step indexes no struct (S3a's rule).
#[test]
fn list_map_keys_a_value_step_on_a_held_key_or_a_value_is_refused() {
    value_refused(
        "fun main() { let k = Doc.tags; let at = k[0]; }",
        "cannot index Key<Doc, List<str>>: a value step (`[..]`) stands only in a key \
         literal's path (`Doc.tags[i]`), and this key is held in a value: extend it with \
         `.at(i)` for a list's or an array's position, or `.entry(key)` for a map's entry",
    );
    value_refused(
        "fun main() { let d = doc(); print(d[Doc.tags[0]]); }",
        "this key is a `MaybeKey`: its place may not be there, so `s[k]` cannot name it",
    );
    // A subscript of a VALUE is the ordinary subscript.
    value_runs(
        "fun main() { let d = doc(); print(d.tags[1]); print(d.rows[0].name); }",
        "b\nr0\n",
    );
}

/// A generic root's map key is the root's parameter where the literal is
/// written, which the bracket cannot be checked against: refused, with the
/// method that works where the type is known. A position needs no such type.
#[test]
fn list_map_keys_an_entry_under_a_generic_root_is_refused() {
    assert_fails_with(
        r#"
        import std::hash_map::HashMap;
        import std::hash::Hashable;
        struct Table<K: Hashable> { rows: HashMap<K, i32>, order: List<K> }
        fun main() { let k = Table.rows["a"]; }
        "#,
        "`Table.rows` is a `HashMap<K, i32>` whose key type is a parameter of the generic \
         `Table`, and a map entry step in a key literal needs the key type where it is \
         written: make the key, then step with `.entry(\"a\")` where its type is known",
    );
    assert_compiles_and_runs(
        r#"
        import std::hash_map::HashMap;
        import std::hash::Hashable;
        struct Table<K: Hashable> { rows: HashMap<K, i32>, order: List<K> }
        fun main() {
            let t: Table<str> = Table { rows = HashMap::new(), order = ["a", "b"] };
            let k: MaybeKey<Table<str>, str> = Table.order[1];
            print(k.get(&t));
            let rows: Key<Table<str>, HashMap<str, i32>> = Table.rows;
            print(rows.entry("a").get(&t));
        }
        "#,
        "Some(\"b\")\nNone\n",
    );
}

/// A map keyed by a type that is not `Hashable` is refused where the map type
/// is written; the entry step says nothing more.
#[test]
fn list_map_keys_an_entry_into_a_map_of_no_hashable_key_adds_no_refusal() {
    let diagnostics = failure_diagnostics(
        r#"
        import std::hash_map::HashMap;
        struct Id { n: i32 }
        struct Doc { by_id: HashMap<Id, str> }
        fun main() { let k = Doc.by_id[Id { n = 1 }]; }
        "#,
    );
    assert!(
        diagnostics
            .iter()
            .all(|(message, _)| !message.contains("has no method 'hash'")),
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|(message, _)| message.contains("'Id' does not implement trait 'Hashable'")),
        "{diagnostics:#?}"
    );
}

/// A file that writes no `Hashable` still steps into a map: the entry's
/// `hash()` is the compiler's, not the author's (the trait-scope rule asks
/// only what the author wrote).
#[test]
fn list_map_keys_an_entry_needs_no_hashable_import() {
    value_runs(
        "fun main() { print(Doc.scores[\"bo\"].get(&doc())); }",
        "Some(5)\n",
    );
}

// --- emission -----------------------------------------------------------------

/// A literal with a value step is built where it is written, its constant
/// steps one hoisted constant each, and a continuation through one calls the
/// accessor of its SHAPE with the operands first: `Doc.tags[1]` and
/// `Doc.tags[i]` share one accessor, which tests the length before it
/// descends; an entry's looks the hash up in the map's table.
#[test]
fn list_map_keys_a_literal_is_built_where_it_is_written_with_one_accessor_per_shape() {
    let js = compile(&format!(
        "{VALUE_PRELUDE}\nfun main() {{ let d = doc(); let i: usize = 1; \
         print(Doc.tags[1].get(&d)); print(Doc.tags[i].get(&d)); \
         print(Doc.scores[\"ada\"].get(&d)); let k = Doc.tags[i]; print(k.get(&d)); }}"
    ))
    .expect("compiles");
    assert_eq!(
        js.matches("if (a0 >= v1.length) {").count(),
        1,
        "one accessor for both positions' `get`:\n{js}"
    );
    assert!(
        js.contains("[ \"\", i, \"\", [ 2 ] ]"),
        "a position step built inline:\n{js}"
    );
    assert!(
        js.contains("value[1][0][0].get(a0);"),
        "an entry looks its hash up in the map's table:\n{js}"
    );
    assert!(
        js.contains("__mkey_get(d, k, 0)"),
        "a held key walks its steps:\n{js}"
    );
}
