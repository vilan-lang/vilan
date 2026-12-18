//! The std surface (I4), bounded-generic dispatch (B55/B56/B58), resource
//! payloads through generics (B62/B65/B66/B101), and method resolution (B57,
//! B72, B74, B98).
//!
//! One subject module of the `inference` test binary; the harness it is
//! written against lives in `support.rs`.

use crate::support::*;

// --- I4: the std surface batch (proposal/std-surface.md) ---------------------
//
// The ranked gap list's v1 cut: `List`'s search (`find`/`contains`/`index_of`),
// order (`reverse`/`sort`/`sort_by`), splice (`insert`/`remove`) and `join`
// methods, plus `f64`/`f32.clamp`. Placement is part of the contract — every
// method below except `join` must resolve from a program that imports nothing
// but `print` (`the_std_surface_batch_needs_no_import` pins that), and `join`'s
// `Display` bound forces it into `display.vl`, which the steering diagnostic
// further down covers.

#[test]
fn list_find_returns_the_first_match() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let xs = [3, 8, 5, 9];
            print(xs.find(|n| n > 4).unwrap_or(0));   // 8 — first, not last
            print(xs.find(|n| n > 90).is_none());     // true
            mut empty: List<i32> = [];
            print(empty.find(|n| n > 0).is_none());   // true
        }
        "#,
        "8\ntrue\ntrue\n",
    );
}

#[test]
fn list_find_short_circuits_at_the_first_match() {
    // The hand-rolled shape it replaces (proposal/std-surface.md §2.2) had no
    // short-circuit; this one does, and the visit count proves it.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let xs = [1, 2, 3, 4];
            mut visits = 0;
            let found = xs.find(|n| { visits += 1; n > 1 });
            print(found.unwrap_or(0));  // 2
            print(visits);              // 2 — stopped, did not walk 3 and 4
        }
        "#,
        "2\n2\n",
    );
}

#[test]
fn list_contains_and_index_of_compare_by_value() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let xs = [10, 20, 30, 20];
            print(xs.contains(20));                 // true
            print(xs.contains(25));                 // false
            print(xs.index_of(20).unwrap_or(99));   // 1 — the first
            print(xs.index_of(30).unwrap_or(99));   // 2
            print(xs.index_of(99).is_none());       // true
            let words = ["a", "b"];
            print(words.contains("b"));             // true
        }
        "#,
        "true\nfalse\n1\n2\ntrue\ntrue\n",
    );
}

#[test]
fn list_reverse_returns_a_new_list() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let xs = [1, 2, 3];
            let ys = xs.reverse();
            print(ys[0]);       // 3
            print(ys[2]);       // 1
            print(xs[0]);       // 1 — the receiver is untouched
            mut empty: List<i32> = [];
            print(empty.reverse().len());  // 0
        }
        "#,
        "3\n1\n1\n0\n",
    );
}

#[test]
fn list_sort_orders_by_ord() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let xs = [3, 1, 2];
            let sorted = xs.sort();
            print(sorted[0]);
            print(sorted[1]);
            print(sorted[2]);
            print(xs[0]);       // 3 — the receiver is untouched
            let words = ["pear", "apple", "fig"];
            print(words.sort()[0]);   // apple — `str` is `Ord`
        }
        "#,
        "1\n2\n3\n3\napple\n",
    );
}

#[test]
fn list_sort_is_not_a_lexicographic_string_sort() {
    // The native `Array.prototype.sort` defaults to comparing STRINGIFIED
    // elements, which would order these 1, 10, 2. `sort` passes `Ord::compare`.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let sorted = [10, 2, 1].sort();
            print(sorted[0]);
            print(sorted[1]);
            print(sorted[2]);
        }
        "#,
        "1\n2\n10\n",
    );
}

#[test]
fn list_sort_by_uses_the_comparator() {
    assert_compiles_and_runs(
        r#"
        import std::{ io::print, compare::Ordering };
        fun main() {
            let xs = [3, 1, 2];
            let descending = xs.sort_by(|a, b| {
                if a > b { Ordering::Less } else {
                    if a < b { Ordering::Greater } else { Ordering::Equal }
                }
            });
            print(descending[0]);
            print(descending[1]);
            print(descending[2]);
            print(xs[0]);   // 3 — the receiver is untouched
        }
        "#,
        "3\n2\n1\n3\n",
    );
}

#[test]
fn list_sort_by_is_stable() {
    // proposal/std-surface.md §3.1: stability is a hard requirement, inherited
    // from ECMA-262's stable `Array.prototype.sort` (ES2019). Two elements per
    // key, distinct secondary data — equal keys must keep their input order.
    assert_compiles_and_runs(
        r#"
        import std::{ io::print, compare::Ordering };
        struct Item {
            key: i32,
            tag: str,
        }
        fun main() {
            mut xs: List<Item> = [];
            xs.push(Item { key = 1, tag = "a" });
            xs.push(Item { key = 0, tag = "b" });
            xs.push(Item { key = 1, tag = "c" });
            xs.push(Item { key = 0, tag = "d" });
            mut out = "";
            for item in xs.sort_by(|a, b| a.key.compare(b.key)) {
                out = out + item.tag;
            }
            print(out);   // bdac — not badc, not bdca
        }
        "#,
        "bdac\n",
    );
}

#[test]
fn list_insert_shifts_the_tail_and_appends_at_len() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            mut xs = [1, 2, 4];
            xs.insert(2, 3);
            print(xs.len());   // 4
            print(xs[1]);      // 2
            print(xs[2]);      // 3
            print(xs[3]);      // 4
            xs.insert(4, 5);   // index == len is legal: an append
            print(xs[4]);      // 5
            xs.insert(0, 0);
            print(xs[0]);      // 0
            print(xs.len());   // 6
        }
        "#,
        "4\n2\n3\n4\n5\n0\n6\n",
    );
}

#[test]
fn list_remove_returns_the_element_and_closes_the_gap() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            mut xs = [1, 2, 3];
            print(xs.remove(1));   // 2
            print(xs.len());       // 2
            print(xs[0]);          // 1
            print(xs[1]);          // 3
            print(xs.remove(1));   // 3 — the last element
            print(xs.len());       // 1
        }
        "#,
        "2\n2\n1\n3\n3\n1\n",
    );
}

#[test]
fn list_remove_out_of_bounds_panics_like_the_subscript() {
    // proposal/std-surface.md §3.2: `remove`/`insert` follow `[]`'s panic, not
    // `get`'s `Option` — a bad INDEX is a caller bug, and the wording is `[]`'s.
    assert_run_panics(
        r#"
        fun main() {
            mut xs = [1, 2, 3];
            xs.remove(5);
        }
        main();
        "#,
        "index out of bounds: the length is 3 but the index is 5",
    );
}

#[test]
fn list_remove_at_a_negative_index_is_refused() {
    // An index is a `usize` since I5 S2: the negative `remove` that used to
    // reach the runtime bounds check is refused where it is written (B407).
    assert_fails_with(
        r#"
        fun main() {
            mut xs = [1, 2, 3];
            xs.remove(-1);
        }
        main();
        "#,
        "`usize` is unsigned (0 ..= 2^53 on the JS backend), so the negative literal `-1` is out of range",
    );
}

#[test]
fn list_insert_past_len_panics() {
    // `index == len` appends; `index > len` is the caller bug.
    assert_run_panics(
        r#"
        fun main() {
            mut xs = [1, 2, 3];
            xs.insert(4, 9);
        }
        main();
        "#,
        "index out of bounds: the length is 3 but the index is 4",
    );
}

#[test]
fn list_join_renders_display_elements() {
    assert_compiles_and_runs(
        r#"
        import std::{ io::print, display::Display };
        fun main() {
            let words = ["alpha", "beta", "gamma"];
            print(words.join(", "));
            print([1, 2, 3].join("-"));
            mut empty: List<str> = [];
            print(empty.join(", ") == "");   // true
            print(["solo"].join(", "));
        }
        "#,
        "alpha, beta, gamma\n1-2-3\ntrue\nsolo\n",
    );
}

#[test]
fn list_join_renders_a_user_display_impl() {
    assert_compiles_and_runs(
        r#"
        import std::{ io::print, display::Display };
        struct Tag {
            name: str,
        }
        impl Tag with Display {
            fun to_string(self): str {
                i"<{self.name}>"
            }
        }
        fun main() {
            mut tags: List<Tag> = [];
            tags.push(Tag { name = "red" });
            tags.push(Tag { name = "blue" });
            print(tags.join(" "));
        }
        "#,
        "<red> <blue>\n",
    );
}

#[test]
fn floats_clamp_without_being_ord() {
    // proposal/std-surface.md §1.4: `clamp` was `Ord`'s trait default, and the
    // floats are deliberately not `Ord` (NaN), so they had none. Same recipe.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            print(5f.clamp(0f, 3f));      // 3
            print((0f - 2f).clamp(0f, 3f)); // 0
            print(1.5f.clamp(0f, 3f));    // 1.5
            let wide = 5f.as_f32();
            print(wide.clamp(0f.as_f32(), 3f.as_f32()));  // 3
        }
        "#,
        "3\n0\n1.5\n3\n",
    );
}

#[test]
fn the_std_surface_batch_needs_no_import() {
    // The placement contract (proposal/std-surface.md §1.1): a method's
    // discoverability is decided by which std file it lives in. Everything in
    // the batch except `join` sits in an always-loaded module, so a program
    // that imports nothing but `print` reaches all of it.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            mut xs = [3, 1, 2];
            print(xs.reverse()[0]);
            print(xs.sort()[0]);
            print(xs.sort_by(|a, b| a.compare(b))[2]);
            print(xs.contains(2));
            print(xs.index_of(2).unwrap_or(99));
            print(xs.find(|n| n > 2).unwrap_or(0));
            xs.insert(0, 9);
            print(xs.remove(0));
            print(5f.clamp(0f, 3f));
        }
        "#,
        "2\n1\n3\ntrue\n2\n3\n9\n3\n",
    );
}

// --- I9: `HashMap`/`HashSet`; R-e: the old names are gone ---------------------
//
// The hash collections are `std::hash_map::HashMap` and `std::hash_set::HashSet`.
// `std::map::Map` and `std::set::Set` had their one release as `[deprecated]`
// re-exports (v0.42.0) and R-e (Order 46, ruled) removed them, with the reactive
// cells' short names A148 renamed in v0.43.0: a use of an old name is refused,
// and the refusal names the new one.

#[test]
fn r_e_the_removed_collection_modules_are_refused_with_the_new_path() {
    for (import, steer) in [
        (
            "import std::map::Map;",
            "`std::map` was removed: its `Map` is `std::hash_map::HashMap`",
        ),
        (
            "import std::set::Set;",
            "`std::set` was removed: its `Set` is `std::hash_set::HashSet`",
        ),
        (
            "import std::map;",
            "`std::map` was removed: its `Map` is `std::hash_map::HashMap`",
        ),
        (
            "import std::map_cell::MapCell;",
            "`std::map_cell` is `std::reactive::hash_map_cell` now, and its `MapCell` is `HashMapCell`",
        ),
        (
            "import std::set_cell;",
            "`std::set_cell` is `std::reactive::hash_set_cell` now, and its `SetCell` is `HashSetCell`",
        ),
    ] {
        assert_fails_once_with(&format!("{import}\n\nfun main() {{}}\n"), steer);
    }
}

/// A154: every module that moved under a namespace is refused at its OLD path
/// with where it went — from the one table the editor's fix also reads — and
/// resolves at its new one. No forwarding modules (the ruling's (2)).
#[test]
fn a154_every_moved_module_is_refused_at_its_old_path_and_resolves_at_its_new_one() {
    for (old, new) in vilan_core::parsing::MOVED_STD_MODULES {
        let steer = vilan_core::parsing::moved_std_module_message(old, new);
        // `std::web` resolves now (the namespace), so its old spelling shows
        // only through a name the prelude exports; its own pin is below.
        // `null` is a keyword, so no import path can spell `std::null` or
        // `std::js::null` — the module is reached as the primitive type.
        if *old == "null" {
            continue;
        }
        // A reclaimed path is a live module again: its old meaning is pinned
        // by name below.
        if *old != "web" && !vilan_core::parsing::RECLAIMED_STD_MODULES.contains(old) {
            assert_fails_once_with(&format!("import std::{old};\n\nfun main() {{}}\n"), &steer);
        }
        assert_compiles(&format!("import std::{new};\n\nfun main() {{}}\n"));
    }
}

/// native-ui.md P2 reclaimed `std::ui` (the web UI's old path) for the native
/// UI framework: the web UI's names under it still steer to `std::web::ui`,
/// alone or in a brace list, while `std::ui`'s own names resolve and a name
/// neither declares is an ordinary miss.
#[test]
fn a154_the_reclaimed_ui_path_steers_the_web_uis_names_and_resolves_its_own() {
    let steer = vilan_core::parsing::moved_std_module_message("ui", "web::ui");
    for import in ["import std::ui::view;", "import std::ui::{ Slot };"] {
        assert_fails_once_with(&format!("{import}\n\nfun main() {{}}\n"), &steer);
    }
    // One refusal per name reached, as `std::web::{ Signal, SignalCell }` has.
    assert_fails_with("import std::ui::{ View, view };\n\nfun main() {}\n", &steer);
    assert_compiles("import std::ui::{ column, row, style, text };\n\nfun main() {}\n");
    assert_compiles("import std::ui;\n\nfun main() {}\n");
    assert_fails_with(
        "import std::ui::no_such_name;\n\nfun main() {}\n",
        "cannot find 'no_such_name' in the imported path",
    );
}

#[test]
fn a154_a_moved_module_inside_a_brace_list_is_refused_where_it_is_written() {
    assert_fails_once_with(
        "import std::{ io::print, rpc_server::Server };\n\nfun main() {\n\tprint(\"x\");\n}\n",
        "`std::rpc_server` moved to `std::rpc::server`",
    );
    assert_fails_once_with(
        "import std::delta::{ ListCell };\n\nfun main() {}\n",
        "`std::delta` moved to `std::reactive::delta`",
    );
}

#[test]
fn a154_the_old_web_prelude_path_is_refused_and_a_typo_under_the_namespace_is_not() {
    // `std::web::Signal` was the web prelude's re-export; `web` resolves (the
    // namespace), `Signal` misses, and the refusal names the move.
    assert_fails_once_with(
        "import std::web::Signal;\n\nfun main() {}\n",
        "`std::web` moved to `std::web::prelude`",
    );
    assert_compiles("import std::web::prelude::Signal;\n\nfun main() {}\n");
    // A name the prelude does NOT export is an ordinary miss under the
    // namespace — the steer would point at a path that does not have it either.
    assert_fails_once_with(
        "import std::web::dmo;\n\nfun main() {}\n",
        "cannot find 'dmo' in the imported path",
    );
}

#[test]
fn r_e_every_renamed_collection_name_is_refused_with_its_new_name() {
    for (old, new, module) in [
        ("Map", "HashMap", "hash_map"),
        ("Set", "HashSet", "hash_set"),
        ("MapCell", "HashMapCell", "reactive"),
        ("SetCell", "HashSetCell", "reactive"),
        ("MapEntry", "HashMapEntry", "reactive"),
        ("SetEntry", "HashSetEntry", "reactive"),
        ("MapMemo", "HashMapMemo", "reactive"),
        ("SetMemo", "HashSetMemo", "reactive"),
        ("TrackedMap", "TrackedHashMap", "reactive"),
    ] {
        // Imported from the module that declares the new name: the old one is
        // refused there, naming the new.
        assert_fails_once_with(
            &format!("import std::{module}::{old};\n\nfun main() {{}}\n"),
            &format!("`{old}` was renamed `{new}`: write `import std::{module}::{new};`"),
        );
    }
    // Written with no import at all, in a type and in a value position: the
    // ordinary miss, carrying the same steer.
    assert_fails_with(
        "fun main() {\n\tlet table: Map<str, i32> = HashMap::new();\n}\n",
        "cannot find type 'Map'; `Map` was renamed `HashMap` — `import std::hash_map::HashMap;`",
    );
    assert_fails_with(
        "fun main() {\n\tlet cell = MapCell::new();\n}\n",
        "`MapCell` was renamed `HashMapCell` — `import std::reactive::HashMapCell;`",
    );
}

/// A program's own `Map` is its own: the steer is a miss's, so a declaration
/// of the name never meets it.
#[test]
fn r_e_a_programs_own_map_is_untouched() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        struct Map {
            size: i32,
        }

        fun main() {
            let map = Map { size = 3 };
            print(map.size);
        }
        "#,
        "3\n",
    );
}

#[test]
fn i9_the_new_names_do_not_warn() {
    let warnings = warnings(
        r#"
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;

        fun main() {
            mut scores: HashMap<str, i32> = HashMap::new();
            scores.insert("a", 1);
            mut seen: HashSet<i32> = HashSet::new();
            seen.insert(1);
        }
        "#,
    );
    assert!(warnings.is_empty(), "{warnings:#?}");
}

/// The iteration contract the new names keep: INSERTION order (papers-44's
/// probe found both backends agree on it). An overwrite keeps its key's place,
/// a remove and re-insert goes to the end, and a set's duplicate insert keeps
/// its value's place.
#[test]
fn i9_hash_map_and_hash_set_iterate_in_insertion_order() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;

        fun main() {
            mut m: HashMap<str, i32> = HashMap::new();
            m.insert("a", 1);
            m.insert("b", 2);
            m.insert("c", 3);
            m.insert("a", 10);
            m.remove("b");
            m.insert("b", 20);
            m.insert("d", 4);
            print(m.keys());
            print(m.values());
            mut s: HashSet<i32> = HashSet::new();
            s.insert(3);
            s.insert(1);
            s.insert(2);
            s.insert(3);
            s.remove(1);
            s.insert(1);
            print(s.values());
        }
        "#,
        "[\"a\", \"c\", \"b\", \"d\"]\n[10, 3, 20, 4]\n[3, 2, 1]\n",
    );
}

/// Q8 (ruled with I9): `==` on the hash collections is ORDER-INSENSITIVE — the
/// same keys with equal values, the same members. Each order-only difference
/// is equal, each value/size/member difference is not, a derived `PartialEq`
/// over a struct holding a map compares through it, and a map of maps compares
/// its values with it. `native_differential` holds the Rust backend to the same
/// answers.
#[test]
fn i9_hash_collection_equality_ignores_insertion_order() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;

        [derive(PartialEq)]
        struct Holder {
            scores: HashMap<str, i32>,
        }

        fun main() {
            mut a: HashMap<str, i32> = HashMap::new();
            a.insert("x", 1);
            a.insert("y", 2);
            mut b: HashMap<str, i32> = HashMap::new();
            b.insert("y", 2);
            b.insert("x", 1);
            print(a == b);
            b.insert("y", 3);
            print(a == b);
            print(a != b);
            mut c: HashMap<str, i32> = HashMap::new();
            c.insert("x", 1);
            print(a == c);
            c.insert("z", 2);
            print(a == c);
            print(Holder { scores = a } == Holder { scores = [("y", 2), ("x", 1)].to_map() });
            print(Holder { scores = a } == Holder { scores = c });
            let s: HashSet<i32> = [1, 2, 3].to_set();
            print(s == [3, 2, 1].to_set());
            print(s == [3, 2].to_set());
            print(s == [3, 2, 4].to_set());
            mut nested: HashMap<str, HashMap<str, i32>> = HashMap::new();
            nested.insert("a", a);
            mut other: HashMap<str, HashMap<str, i32>> = HashMap::new();
            other.insert("a", [("y", 2), ("x", 1)].to_map());
            print(nested == other);
        }
        "#,
        "true\nfalse\ntrue\nfalse\nfalse\ntrue\nfalse\ntrue\nfalse\nfalse\ntrue\n",
    );
}

/// A map whose VALUE type has no `PartialEq` has no `==`: the impl is bounded
/// `V: PartialEq`, so the refusal is the ordinary one, at the operator.
#[test]
fn i9_a_map_of_incomparable_values_has_no_equality() {
    assert_fails_with(
        r#"
        import std::hash_map::HashMap;

        struct Opaque { n: i32 }

        fun main() {
            let a: HashMap<str, Opaque> = HashMap::new();
            let b: HashMap<str, Opaque> = HashMap::new();
            let same = a == b;
        }
        "#,
        "PartialEq",
    );
}

// --- I8's maps half: `HashMap::get_or_insert(key, make)` --------------------

/// A miss makes once and stores; a hit makes nothing; the value read back is
/// the one stored. The maker counts its runs through a `Shared`, so "made
/// nothing" is observed rather than inferred from the answer.
#[test]
fn i8_hash_map_get_or_insert_makes_once_on_a_miss_and_never_on_a_hit() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::shared::Shared;

        fun main() {
            let runs = Shared::new(0);
            mut widths: HashMap<str, i32> = HashMap::new();
            print(widths.get_or_insert("a", || { runs.write() = runs.read() + 1; 5 }));
            print(widths.get_or_insert("a", || { runs.write() = runs.read() + 1; 9 }));
            print(widths.get("a").unwrap_or(0));
            print(widths.get_or_insert("b", || { runs.write() = runs.read() + 1; 7 }));
            print(widths.len());
            print(runs.read());
        }
        "#,
        "5\n5\n5\n7\n2\n2\n",
    );
}

/// The key a miss stores is the caller's key, by value: a derived-`Hashable`
/// struct key is found again by an EQUAL, distinct value, and `keys()` answers
/// the stored key itself.
#[test]
fn i8_hash_map_get_or_insert_stores_the_key_it_was_given() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;

        [derive(Hashable, PartialEq)]
        struct Point { x: i32, y: i32 }

        fun main() {
            mut names: HashMap<Point, str> = HashMap::new();
            print(names.get_or_insert(Point { x = 1, y = 2 }, || "first"));
            print(names.get_or_insert(Point { x = 1, y = 2 }, || "second"));
            for key in names.keys() {
                print(key.x + key.y);
            }
        }
        "#,
        "first\nfirst\n3\n",
    );
}

// --- B689 / M182 / M191: a `HashMap` read and written in place -------------
//
// proposal/hash-map-lend.md §4 and §10. `peek` lends the slot under a key as an
// `&Option<V>`; `slot` answers the slot ITSELF, an `&mut Option<V>` the map
// keeps (None is a tombstone every read skips, Some under an absent key lands
// LAST, a present key keeps its place), and `Option::get_or_insert` fills it and
// answers the payload in place — M182's grouping idiom with no handle type. The
// native leg is `native_differential`'s
// `b689_hash_map_lends_in_place_on_both_backends`.

/// §4.1: `peek` on an absent key reads `&None`; on a present key it reads the
/// stored value, and a write through `slot` is what the next `peek` sees.
#[test]
fn m191_peek_reads_the_slot_and_sees_a_write_through_slot() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;

        fun main() {
            mut scores: HashMap<str, List<i32>> = HashMap::new();
            print(scores.peek("ada", |slot| slot.is_none()));
            scores.insert("ada", [1, 2]);
            print(scores.peek("ada", |slot| slot.map_or(|list| list.len(), 0usize)));
            scores.slot("ada").get_or_insert([]).push(3);
            print(scores.peek("ada", |slot| slot.map_or(|list| list.len(), 0usize)));
            print(scores.get("ada").unwrap_or([]));
            print(scores.peek("alan", |slot| slot.is_some()));
        }
        "#,
        "true\n2\n3\n[1, 2, 3]\nfalse\n",
    );
}

/// §10 rule 1: a slot left `None` is a TOMBSTONE — `contains_key`, `len`,
/// `get`, `keys()`, `values()` and `entries()` all agree the key is gone the
/// moment the view leaves it so, before any later write settles it.
#[test]
fn m191_a_slot_left_none_is_a_tombstone_every_read_skips() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;

        fun main() {
            mut ages: HashMap<str, i32> = HashMap::new();
            ages.insert("ada", 36);
            ages.insert("alan", 41);
            ages.insert("grace", 85);
            let was = ages.slot("alan").take();
            print(was);
            print(ages.contains_key("alan"));
            print(ages.len());
            print(ages.keys());
            print(ages.values());
            print(ages.entries().len());
            print(ages.get("alan").is_none());
            print(ages.peek("alan", |slot| slot.is_none()));
        }
        "#,
        "Some(41)\nfalse\n2\n[\"ada\", \"grace\"]\n[36, 85]\n2\ntrue\ntrue\n",
    );
}

/// §10 rules 2-3: a slot made `Some` under an ABSENT key lands last; under a
/// PRESENT key the key keeps its position whatever is written; a `None` left
/// under an absent key inserts nothing; a key emptied through its slot and
/// written again goes LAST (the next write settled the tombstone).
#[test]
fn m191_a_slot_inserts_an_absent_key_last_and_keeps_a_present_keys_place() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;

        fun main() {
            mut ages: HashMap<str, i32> = HashMap::new();
            ages.insert("ada", 36);
            ages.insert("alan", 41);
            ages.slot("grace") = Some(85);
            ages.slot("ada") = Some(37);
            print(ages.slot("linus").is_none());
            print(ages.keys());
            print(ages.values());
            print(ages.contains_key("linus"));
            print(ages.len());
            let _gone = ages.slot("alan").take();
            ages.slot("alan") = Some(42);
            for entry in ages.entries() {
                print(i"{entry.0} {entry.1}");
            }
        }
        "#,
        "true\n[\"ada\", \"alan\", \"grace\"]\n[37, 41, 85]\nfalse\n3\nada 37\ngrace 85\nalan 42\n",
    );
}

/// `Option::get_or_insert` makes its value only on a miss — `lazy`, so on a
/// hit the maker is not evaluated at all (it counts its runs through a
/// `Shared`) — and the push lands in place either way; on a scalar payload the
/// answer is a place too (`+= 1` counts).
#[test]
fn m191_get_or_insert_makes_its_value_only_on_a_miss_and_changes_in_place() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::shared::Shared;

        fun fresh(runs: Shared<i32>): List<i32> {
            runs.write() = runs.read() + 1;
            [0]
        }

        fun main() {
            let runs = Shared::new(0);
            mut groups: HashMap<str, List<i32>> = HashMap::new();
            groups.slot("a").get_or_insert(fresh(runs)).push(1);
            groups.slot("a").get_or_insert(fresh(runs)).push(2);
            groups.slot("b").get_or_insert(fresh(runs)).push(3);
            groups.slot("a").get_or_insert(fresh(runs)).push(4);
            print(groups.get("a").unwrap_or([]));
            print(groups.get("b").unwrap_or([]));
            print(groups.keys());
            print(runs.read());
            mut counts: HashMap<str, i32> = HashMap::new();
            for word in ["to", "be", "or", "not", "to", "be"] {
                counts.slot(word).get_or_insert(0) += 1;
            }
            print(counts.entries());
            mut cached: Option<List<i32>> = None;
            cached.get_or_insert([7]).push(8);
            cached.get_or_insert([9]).push(10);
            print(cached);
        }
        "#,
        "[0, 1, 2, 4]\n[0, 3]\n[\"a\", \"b\"]\n2\n[(\"to\", 2), (\"be\", 2), (\"or\", 1), (\"not\", 1)]\nSome([7, 8, 10])\n",
    );
}

/// M182's grouping idiom on the M191 spelling, the item's own repro: rows into
/// each key's list in insertion order, every push landing in place — O(1) per
/// push, pinned as CODEGEN SHAPE: the loop pushes onto what
/// `slot(..).get_or_insert(..)` answers, and on a hit neither of those two
/// copies the list (on a miss `slot` copies the KEY the table keeps and
/// `get_or_insert` the `[]` it stores).
#[test]
fn m182_the_entry_idiom_groups_rows_under_their_keys_in_place() {
    let source = r#"
        import std::io::print;
        import std::hash_map::HashMap;

        fun main() {
            mut groups: HashMap<i32, List<i32>> = HashMap::new();
            mut index = 0;
            for index < 10 {
                groups.slot(index % 3).get_or_insert([]).push(index);
                index += 1;
            }
            for entry in groups.entries() {
                print(entry.0);
                print(entry.1);
            }
        }
        "#;
    assert_compiles_and_runs(source, "0\n[0, 3, 6, 9]\n1\n[1, 4, 7]\n2\n[2, 5, 8]\n");
    let js = compile(source).expect("the grouping compiles");
    let push = js
        .lines()
        .find(|line| line.contains(".push(index)"))
        .unwrap_or_else(|| panic!("the loop pushes in place:\n{js}"));
    assert!(
        push.contains("get_or_insert") && push.contains("slot(groups"),
        "the push lands on the slot's payload:\n{push}"
    );
    assert!(
        !push.contains("__clone") && !push.contains("insert(groups"),
        "no copy out and no put-back:\n{push}"
    );
    for name in ["slot", "__nmap_slot"] {
        let body = emitted_function(&js, name).replace("__clone(key", "");
        assert!(
            !body.contains("__clone"),
            "`{name}` copies the value:\n{body}"
        );
    }
    // `get_or_insert` copies the value it MADE, once, on the miss that stores
    // it (a forced `lazy` is the caller's to read again); the hit path, which
    // every push after the first takes, copies nothing.
    let get_or_insert = emitted_function(&js, "get_or_insert");
    for line in get_or_insert
        .lines()
        .filter(|line| line.contains("__clone"))
    {
        assert!(
            line.contains("__replace(self, [ 0, "),
            "`get_or_insert` copies off the miss:\n{get_or_insert}"
        );
    }
}

/// The view's second-class rule (spec memory.md §6.5, rule 4): a slot held in
/// a local is a view of the map, so writing the map while it lives is refused
/// — the existing view refusal, nothing new.
#[test]
fn m191_a_slot_held_across_a_write_of_its_map_is_refused() {
    assert_fails_with(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;

        fun main() {
            mut map: HashMap<str, i32> = HashMap::new();
            map.insert("a", 1);
            let held = map.slot("a");
            map.insert("b", 2);
            print(held.take());
        }
        "#,
        "while a view into it is live",
    );
}

/// Value semantics through the one table: `insert` KEEPS a copy of the key
/// and the value it is given (`NativeMap::insert` takes `own key, own value`, as
/// `List::push` does), so the caller's later writes to its own bindings do not
/// reach the map — nor, through the same external, a `HashSet`'s member, which
/// the JS backend aliased before. A value copied OUT by `get` is the caller's.
#[test]
fn b689_insert_keeps_copies_of_what_it_is_given() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;

        fun main() {
            mut map: HashMap<List<i32>, List<i32>> = HashMap::new();
            mut key = [1];
            mut value = [10];
            map.insert(key, value);
            key.push(2);
            value.push(20);
            print(map.keys());
            print(map.values());
            mut got = map.get([1]).unwrap_or([]);
            got.push(30);
            print(map.values());
            mut set: HashSet<List<i32>> = HashSet::new();
            mut member = [1];
            set.insert(member);
            member.push(2);
            print(set.contains([1]));
            for item in set {
                print(item);
            }
        }
        "#,
        "[[1]]\n[[10]]\n[[10]]\ntrue\n[1]\n",
    );
}

/// §4.5, the CODEGEN SHAPE of B689's repro: the store's keyed step lends the
/// map's slot — `at`'s two closures call `peek`/`slot` (M191), which reach the
/// slot through `__nmap_lend`/`__nmap_slot`, and NONE of the four clones the
/// value. A
/// read through `at(1).some().title.get()` copies only the leaf (the
/// timings are the lane report's: a timing is not a gate).
#[test]
fn b689_the_store_keyed_step_lends_the_slot_without_a_copy() {
    let js = compile(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::reactive::store::Store;

        [derive(PartialEq, Storable)]
        struct Record {
            title: str,
            notes: List<str>,
        }

        [derive(Storable)]
        struct State {
            records: HashMap<i32, Record>,
        }

        fun main() {
            mut records: HashMap<i32, Record> = HashMap::new();
            records.insert(1, Record { title = "first", notes = ["a", "b"] });
            let store = Store::new(State { records });
            print(store.records.at(1).some().title.get().unwrap_or("?"));
            let _changed = store.records.at(1).some().title.patch("renamed");
            print(store.records.at(1).some().title.get().unwrap_or("?"));
        }
        "#,
    )
    .expect("the B689 repro compiles");
    let at = emitted_function(&js, "at");
    // The emitter suffixes a name another function already took (`peek2`),
    // so the two the step calls are read off its own body.
    let callee = |method: &str, marker: &str| -> String {
        at.match_indices(marker)
            .map(|(end, _)| {
                let head = &at[..end];
                let start = head
                    .rfind(|character: char| !(character.is_alphanumeric() || character == '_'))
                    .map_or(0, |offset| offset + 1);
                head[start..].to_string()
            })
            .find(|name| name.starts_with(method))
            .unwrap_or_else(|| panic!("the keyed step lends through `{method}`:\n{at}"))
    };
    let (peek, slot) = (
        callee("peek", "(held, key, f)"),
        callee("slot", "(held, key))"),
    );
    for name in ["at", &peek, &slot, "__nmap_lend", "__nmap_slot"] {
        let body = emitted_function(&js, name);
        // The one copy on the path is of the KEY, which `slot` hands the table
        // to keep on a miss (as `insert` does); the value is never copied.
        let without_the_new_key = body.replace("__clone(key)", "");
        assert!(
            !without_the_new_key.contains("__clone"),
            "`{name}` copies on the keyed step:\n{body}"
        );
    }
    assert!(
        emitted_function(&js, &peek).contains("__nmap_lend("),
        "`peek` is the in-place lend"
    );
    assert!(
        emitted_function(&js, &slot).contains("__nmap_slot("),
        "`slot` is the in-place write"
    );
}

/// §4.5 run, and §4.6: the same reads and writes through `at(key)` answer the
/// values they did when the step copied — a write through `some().title`
/// lands in the map, `at(2).set(Some(..))` inserts, `at(1).set(None)` removes.
#[test]
fn b689_a_store_write_through_the_keyed_step_lands_in_place() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::reactive::store::Store;

        [derive(PartialEq, Storable)]
        struct Record {
            title: str,
            notes: List<str>,
        }

        [derive(Storable)]
        struct State {
            records: HashMap<i32, Record>,
        }

        fun main() {
            mut records: HashMap<i32, Record> = HashMap::new();
            records.insert(1, Record { title = "first", notes = ["a"] });
            let store = Store::new(State { records });
            let title = store.records.at(1).some().title;
            print(title.get().unwrap_or("?"));
            let _changed = title.patch("renamed");
            print(title.get().unwrap_or("?"));
            store.records.at(2).set(Some(Record { title = "second", notes = [] }));
            print(store.records.len());
            store.records.at(1).set(None);
            print(store.records.len());
            print(store.records.at(1).get().is_none());
            print(store.records.at(2).some().title.get().unwrap_or("?"));
        }
        "#,
        "first\nrenamed\n2\n1\ntrue\nsecond\n",
    );
}

/// `Memo::get_or_insert` stays three steps (read, make, write) rather than a
/// call to `HashMap::get_or_insert` through `write()`, because a maker may ask
/// the same memo again: the memoized recursion. Pinned so a "thin wrapper"
/// refactor that runs the maker under a live `write()` view has to answer it.
#[test]
fn i8_a_memo_maker_may_ask_the_same_memo_again() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::memo::Memo;

        let fibs: Memo<i32, i32> = Memo::new();

        fun fib(n: i32): i32 {
            if n < 2 {
                n
            } else {
                fibs.get_or_insert(n, || fib(n - 1) + fib(n - 2))
            }
        }

        fun main() {
            print(fib(30));
            print(fibs.len());
        }
        "#,
        "832040\n29\n",
    );
}

// --- I4's open tail: Map/Set parity (proposal/std-surface.md §1.2/§3) --------
//
// The unranked "Map/Set parity" row v1 left unshipped: `entries`/
// `contains_value` on `Map`, `union`/`intersection`/`difference` on `Set`.
// `map`/`filter`/`for_each` on either are deliberately NOT here — the audit
// never settled what they would return (a `Map`, a `List`, values only, pairs?)
// and, once `entries()` exists, the composable route
// (`map.entries().iter()...`) already covers the need with no ambiguity to
// invent. `str` carries no ranked or unranked gap in the audit (§1.3) — nothing
// to pin.

#[test]
fn map_entries_pairs_keys_and_values_in_insertion_order() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        fun main() {
            mut scores: HashMap<str, i32> = HashMap::new();
            scores.insert("alice", 1);
            scores.insert("bob", 2);
            scores.insert("alice", 99);   // overwrite -- position does not move
            mut order = "";
            mut total = 0;
            for entry in scores.entries() {
                order = order + entry.0;
                total = total + entry.1;
            }
            print(order);                 // alicebob -- alice keeps its first slot
            print(total);                 // 101 -- the overwritten value, not 1 + 2
            print(scores.entries().len()); // 2 -- overwrite is not a new pair
        }
        "#,
        "alicebob\n101\n2\n",
    );
}

#[test]
fn map_entries_on_an_empty_map_is_empty() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        fun main() {
            mut empty: HashMap<str, i32> = HashMap::new();
            print(empty.entries().len());   // 0
            print(empty.entries().is_empty()); // true
        }
        "#,
        "0\ntrue\n",
    );
}

#[test]
fn map_contains_value_compares_by_value_not_by_key() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        fun main() {
            mut scores: HashMap<str, i32> = HashMap::new();
            scores.insert("x", 5);
            scores.insert("y", 5);   // a duplicate value under a different key
            print(scores.contains_value(5));    // true
            print(scores.contains_value(6));    // false -- absent
            print(scores.contains_key("z"));    // false -- "z" was never a key
        }
        "#,
        "true\nfalse\nfalse\n",
    );
}

#[test]
fn map_contains_value_on_an_empty_map_is_false() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        fun main() {
            mut empty: HashMap<str, i32> = HashMap::new();
            print(empty.contains_value(0));
        }
        "#,
        "false\n",
    );
}

#[test]
fn set_union_combines_and_dedupes_the_overlap() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        fun main() {
            mut a: HashSet<i32> = HashSet::new();
            a.insert(1);
            a.insert(2);
            a.insert(3);
            mut b: HashSet<i32> = HashSet::new();
            b.insert(2);
            b.insert(3);
            b.insert(4);
            let combined = a.union(b);
            print(combined.len());          // 4 -- {1,2,3,4}, 2 and 3 not doubled
            print(combined.contains(1));    // true
            print(combined.contains(4));    // true
            print(a.len());                 // 3 -- the receiver is untouched
        }
        "#,
        "4\ntrue\ntrue\n3\n",
    );
}

#[test]
fn set_union_with_an_empty_set_is_identity_either_direction() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        fun main() {
            mut a: HashSet<i32> = HashSet::new();
            a.insert(1);
            a.insert(2);
            mut empty: HashSet<i32> = HashSet::new();
            print(a.union(empty).len());       // 2
            print(empty.union(a).len());       // 2
            print(empty.union(empty).len());   // 0 -- both sides empty
        }
        "#,
        "2\n2\n0\n",
    );
}

#[test]
fn set_intersection_keeps_only_the_shared_elements() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        fun main() {
            mut a: HashSet<i32> = HashSet::new();
            a.insert(1);
            a.insert(2);
            a.insert(3);
            mut b: HashSet<i32> = HashSet::new();
            b.insert(2);
            b.insert(3);
            b.insert(4);
            let shared = a.intersection(b);
            print(shared.len());            // 2
            print(shared.contains(2));      // true
            print(shared.contains(1));      // false

            mut disjoint: HashSet<i32> = HashSet::new();
            disjoint.insert(100);
            print(a.intersection(disjoint).len());   // 0 -- no overlap
        }
        "#,
        "2\ntrue\nfalse\n0\n",
    );
}

#[test]
fn set_difference_keeps_elements_absent_from_the_other_side() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        fun main() {
            mut a: HashSet<i32> = HashSet::new();
            a.insert(1);
            a.insert(2);
            a.insert(3);
            mut b: HashSet<i32> = HashSet::new();
            b.insert(2);
            b.insert(3);
            let remainder = a.difference(b);
            print(remainder.len());          // 1
            print(remainder.contains(1));    // true
            print(remainder.contains(2));    // false

            print(a.difference(a).len());    // 0 -- a set minus itself is empty
            mut empty: HashSet<i32> = HashSet::new();
            print(a.difference(empty).len()); // 3 -- nothing removed
        }
        "#,
        "1\ntrue\nfalse\n0\n3\n",
    );
}

#[test]
fn the_map_set_parity_batch_needs_only_its_own_type_import() {
    // Placement pin, mirroring `the_std_surface_batch_needs_no_import`: `map.vl`
    // pulls `compare::PartialEq` in transitively, so `contains_value` needs no
    // separate import beyond `Map` itself; `union`/`intersection`/`difference`
    // carry no extra bound beyond `Set`'s own `T: Hashable`.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;
        fun main() {
            mut scores: HashMap<str, i32> = HashMap::new();
            scores.insert("a", 1);
            mut total = 0;
            for entry in scores.entries() {
                total = total + entry.1;
            }
            print(total);
            print(scores.contains_value(1));

            mut xs: HashSet<i32> = HashSet::new();
            xs.insert(1);
            mut ys: HashSet<i32> = HashSet::new();
            ys.insert(2);
            print(xs.union(ys).len());
            print(xs.intersection(ys).len());
            print(xs.difference(ys).len());
        }
        "#,
        "1\ntrue\n2\n0\n1\n",
    );
}

// --- B85: `for x in <set>` fires for every form of the iterable ---------------
//
// The `Set` loop lowering (`__set_iter`, walking the backing map's values) used
// to be chosen from a type lookup on the ITERABLE EXPRESSION, and that lookup is
// silent for every expression that stores no type on its own id — a parameter
// (`self` above all), a call result, a `*view`. Those loops fell through to a
// bare `for...of` over the struct's one-element field array, so a 3-element set
// counted 1, silently. The type now comes from the analyzer's own per-loop
// record (`for_each_iterable_types`), which is total by construction; these pins
// cover one shape of iterable each, plus the sibling containers whose loops must
// keep lowering exactly as before.

#[test]
fn a_set_loop_over_self_inside_its_own_generic_impl_walks_the_elements() {
    // The recorded repro (std-surface.md §7.7). `self` is the case std's own
    // `Set` methods have been routing around via `self.table.values()` by
    // convention since I4; the direct form is what a user writes first.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        import std::hash::Hashable;
        impl HashSet<type T: Hashable> {
            fun probe(self): i32 {
                mut n = 0;
                for x in self {
                    n = n + 1;
                }
                n
            }
        }
        fun main() {
            mut s: HashSet<i32> = HashSet::new();
            s.insert(1);
            s.insert(2);
            s.insert(3);
            print(s.probe());   // 3, not 1
        }
        "#,
        "3\n",
    );
}

#[test]
fn a_set_loop_over_self_yields_the_elements_not_the_backing_field() {
    // Counting alone would also pass a loop that walked the right NUMBER of
    // wrong things, so this one sums the elements: the backing-array lowering
    // yields the `NativeMap` itself, which does not add.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        import std::hash::Hashable;
        impl HashSet<type T: Hashable> {
            fun total(self): i32 {
                mut sum = 0;
                for x in self {
                    sum = sum + 1;
                }
                sum
            }
        }
        impl HashSet<i32> {
            fun sum(self): i32 {
                mut sum = 0;
                for x in self {
                    sum = sum + x;
                }
                sum
            }
        }
        fun main() {
            mut s: HashSet<i32> = HashSet::new();
            s.insert(10);
            s.insert(20);
            s.insert(30);
            print(s.total());   // 3
            print(s.sum());     // 60 -- real elements, in insertion order
        }
        "#,
        "3\n60\n",
    );
}

#[test]
fn a_set_loop_inside_its_own_impl_builds_a_correct_union() {
    // The payoff, and the shape that found the bug: a `union` written the direct
    // way (`for value in self` / `for value in other`) rather than through
    // `self.table.values()`. The first draft of std's `union` was exactly this
    // and returned length 1 for a 4-element union. std's existing methods keep
    // their `.table.values()` idiom (rewriting them would be churn) -- what this
    // pins is that the convention is no longer load-bearing.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        import std::hash::Hashable;
        impl HashSet<type T: Hashable> {
            fun merged(self, other: HashSet<T>): HashSet<T> {
                mut result: HashSet<T> = HashSet::new();
                for value in self {
                    result.insert(value);
                }
                for value in other {
                    result.insert(value);
                }
                result
            }
        }
        fun main() {
            mut a: HashSet<i32> = HashSet::new();
            a.insert(1);
            a.insert(2);
            a.insert(3);
            mut b: HashSet<i32> = HashSet::new();
            b.insert(3);
            b.insert(4);
            print(a.merged(b).len());   // 4, not 1
        }
        "#,
        "4\n",
    );
}

#[test]
fn a_set_loop_over_a_mut_self_receiver_walks_the_elements() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        import std::hash::Hashable;
        impl HashSet<type T: Hashable> {
            fun probe(&mut self): i32 {
                mut n = 0;
                for x in self {
                    n = n + 1;
                }
                n
            }
        }
        fun main() {
            mut s: HashSet<i32> = HashSet::new();
            s.insert(1);
            s.insert(2);
            print(s.probe());
        }
        "#,
        "2\n",
    );
}

#[test]
fn a_set_loop_over_a_plain_parameter_walks_the_elements() {
    // Not an `impl` at all, and not generic: `self` was only the most common
    // parameter, never the special one. A concrete `Set<i32>` parameter and a
    // generic `Set<T>` one were equally broken.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        import std::hash::Hashable;
        fun count_concrete(s: HashSet<i32>): i32 {
            mut n = 0;
            for x in s {
                n = n + 1;
            }
            n
        }
        fun count_generic<T: Hashable>(s: HashSet<T>): i32 {
            mut n = 0;
            for x in s {
                n = n + 1;
            }
            n
        }
        fun main() {
            mut s: HashSet<i32> = HashSet::new();
            s.insert(1);
            s.insert(2);
            s.insert(3);
            print(count_concrete(s));
            print(count_generic(s));
        }
        "#,
        "3\n3\n",
    );
}

#[test]
fn a_set_loop_over_a_call_result_or_a_view_walks_the_elements() {
    // The other two forms that store no type on their own expr id. A `let`
    // binding and a field access always worked (both are recorded), and are
    // here as the regression half of the same pin.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        struct Holder {
            inner: HashSet<i32>,
        }
        fun make(): HashSet<i32> {
            mut s: HashSet<i32> = HashSet::new();
            s.insert(1);
            s.insert(2);
            s.insert(3);
            s
        }
        fun from_call(): i32 {
            mut n = 0;
            for x in make() {
                n = n + 1;
            }
            n
        }
        fun from_view(s: &HashSet<i32>): i32 {
            mut n = 0;
            for x in *s {
                n = n + 1;
            }
            n
        }
        fun from_field(holder: Holder): i32 {
            mut n = 0;
            for x in holder.inner {
                n = n + 1;
            }
            n
        }
        fun main() {
            let s = make();
            print(from_call());                       // call result
            print(from_view(&s));                     // *view
            print(from_field(Holder { inner = s }));  // field access
            mut n = 0;
            for x in s {                              // plain `let` binding
                n = n + 1;
            }
            print(n);
        }
        "#,
        "3\n3\n3\n3\n",
    );
}

#[test]
fn a_set_loop_survives_nesting_and_a_closure_parameter() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_set::HashSet;
        fun make(): HashSet<i32> {
            mut s: HashSet<i32> = HashSet::new();
            s.insert(1);
            s.insert(2);
            s.insert(3);
            s
        }
        fun main() {
            mut n = 0;
            for s in [make(), make()] {
                for x in s {
                    n = n + 1;
                }
            }
            print(n);   // 6 -- the loop binding is a `HashSet`, not an element
            let count = |s: HashSet<i32>| {
                mut c = 0;
                for x in s {
                    c = c + 1;
                }
                c
            };
            print(count(make()));
        }
        "#,
        "6\n3\n",
    );
}

#[test]
fn the_sibling_containers_iterate_inside_their_own_impls_too() {
    // The sweep's other half. `List` and `str` are JS-native iterables, so their
    // loops never needed a type-driven lowering and were never broken -- pinned
    // here so the B85 change is proven not to have moved them either.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        impl List<type T> {
            fun count(self): i32 {
                mut n = 0;
                for x in self {
                    n = n + 1;
                }
                n
            }
        }
        impl str {
            fun letters(self): i32 {
                mut n = 0;
                for c in self {
                    n = n + 1;
                }
                n
            }
        }
        fun main() {
            print([1, 2, 3].count());
            print("abc".letters());
        }
        "#,
        "3\n3\n",
    );
}

#[test]
// Found by B85's sweep as a known bug; closed at the same cut by B80's
// for-loop rule — the two lanes converged on it from opposite sides.
fn a_for_loop_over_a_map_is_refused_rather_than_walking_the_backing_field() {
    // `Map` has NO native loop lowering and no `next` -- it is not iterable at
    // all. But the analyzer only refuses an uniterable subject when it is a
    // generic or a bare trait `Self` (B56); a STRUCT with no protocol method
    // falls through to a native `for...of`, which over `Map`'s flat field array
    // yields its one backing `NativeMap`. So `for entry in scores` compiles and
    // "iterates" exactly once, whatever the map holds -- at every call site, not
    // just inside `Map`'s own impl, so this is B85's neighbour and not B85.
    //
    // The fix is B56's own rule ("this is an error, not a silent lowering")
    // extended from generics to structs, with the natively-iterable built-ins
    // (`List`, `Set`, `str`, `[T; n]`) as the exception. Giving `Map` a loop
    // lowering instead would be new surface: std-surface.md §7.7 declined to
    // settle what `Map` iteration yields (keys? values? pairs?), and
    // `map.entries()` already covers the need.
    assert_fails_with(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        fun main() {
            mut scores: HashMap<str, i32> = HashMap::new();
            scores.insert("a", 1);
            scores.insert("b", 2);
            mut n = 0;
            for entry in scores {
                n = n + 1;
            }
            print(n);
        }
        "#,
        "cannot iterate",
    );
}

// --- I4: the `to_string()` steering diagnostic (proposal/std-surface.md §5) ---
//
// `display.vl` sits outside the always-loaded core set and outside its
// transitive import closure, so `42.to_string()` fails with a bare "no method"
// until the program names `Display`. The steer is a fourth appended hint at the
// `MethodLookup::NoMethod` arm, backed by a std-wide index of trait-provided
// method names built in the same lazy pass as the B4 import steer's.

#[test]
fn a_missing_to_string_steers_to_the_display_import() {
    assert_fails_spanning(
        r#"
        import std::io::print;
        fun main() {
            let x = 42;
            print(x.to_string());
        }
        "#,
        "to_string",
        "i32 has no method 'to_string'; import std::display::Display to use it \
         (`import std::display::Display;`)",
    );
}

#[test]
fn the_to_string_steer_covers_every_display_impl_subject() {
    for (literal, type_name) in [
        ("42", "i32"),
        ("true", "bool"),
        ("1.5f", "f64"),
        ("7n", "BigInt"),
        // A126: the sized family implements `Display` too.
        ("200u8", "u8"),
        ("3u53", "u53"),
        ("1.5f32", "f32"),
    ] {
        let source = format!(
            r#"
            fun main() {{
                let value = {literal};
                let _ = value.to_string();
            }}
            "#
        );
        let diagnostics = failure_diagnostics(&source);
        assert!(
            diagnostics.iter().any(|(message, _)| message
                == &format!(
                    "{type_name} has no method 'to_string'; import std::display::Display \
                     to use it (`import std::display::Display;`)"
                )),
            "no steered diagnostic for {type_name}; got: {diagnostics:#?}"
        );
    }
}

#[test]
fn the_join_miss_steers_to_the_display_import() {
    // `join`'s `Display` bound forces it into `display.vl`, so a plain `List`
    // program cannot see it — the steer is the mitigation the audit specified.
    assert_fails_spanning(
        r#"
        import std::io::print;
        fun main() {
            let words = ["a", "b"];
            print(words.join(", "));
        }
        "#,
        "join",
        "import std::display::Display to use it",
    );
}

#[test]
fn the_import_steer_does_not_survive_the_import() {
    // B5's no-repetition spirit: once `Display` is imported the call resolves,
    // so there is no diagnostic left to carry a hint.
    assert_compiles_and_runs(
        r#"
        import std::{ io::print, display::Display };
        fun main() {
            print(42.to_string());
        }
        "#,
        "42\n",
    );
}

#[test]
fn a_method_no_std_trait_provides_carries_no_import_steer() {
    let diagnostics = failure_diagnostics(
        r#"
        fun main() {
            let x = 42;
            let _ = x.frobnicate();
        }
        "#,
    );
    assert!(
        diagnostics
            .iter()
            .any(|(message, _)| message == "i32 has no method 'frobnicate'"),
        "expected the bare no-method error; got: {diagnostics:#?}"
    );
}

#[test]
fn the_import_steer_does_not_fire_for_a_user_type() {
    // The index is keyed by the SUBJECT HEAD, so a user type that happens to
    // miss a method std provides on some other type must stay unsteered.
    let diagnostics = failure_diagnostics(
        r#"
        struct Point {
            x: i32,
        }
        fun main() {
            let p = Point { x = 1 };
            let _ = p.to_string();
        }
        "#,
    );
    assert!(
        diagnostics
            .iter()
            .any(|(message, _)| message == "Point has no method 'to_string'"),
        "expected the bare no-method error; got: {diagnostics:#?}"
    );
}

#[test]
fn an_unsatisfied_bound_is_reported_as_a_bound_not_as_a_steered_miss() {
    // Why the steer needs no "is that module already loaded?" guard: once
    // `display` loads, `join` RESOLVES, so a `T` without `Display` fails on the
    // BOUND, at the bound's own site — the "no method" arm is never reached and
    // there is no diagnostic left to tell the reader to import what they have.
    let diagnostics = failure_diagnostics(
        r#"
        import std::{ io::print, display::Display };
        struct Opaque {
            n: i32,
        }
        fun main() {
            mut xs: List<Opaque> = [];
            xs.push(Opaque { n = 1 });
            print(xs.join(", "));
        }
        "#,
    );
    assert!(
        diagnostics
            .iter()
            .any(|(message, _)| message.contains("'Opaque' does not implement trait 'Display'")),
        "expected the bound failure; got: {diagnostics:#?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|(message, _)| message.contains("has no method 'join'")),
        "a loaded module's bounded impl must not read as a missing method; got: {diagnostics:#?}"
    );
}

// --- B55/B56: bounded-generic dispatch through a re-dispatched callee, and
// --- `for` over a non-concrete subject (proposal/iterator-adapters.md P2/P3) --

/// The adapter shape: `self.upstream.next()` where `upstream: U, U: Iter<T>`,
/// driven by the `for`-loop protocol. The loop emitted its `next` callee by
/// BARE ID — the concrete-function path — so the generic `Passthrough::next`
/// body was walked with no substitution, `U` never bound, and the inner
/// bounded call resolved to the trait's abstract member: an EMPTY function
/// body, exit 0, `TypeError` at runtime.
#[test]
fn a_for_loop_over_a_generic_adapter_drives_its_upstream() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> { fun next(&mut self): Option<T>; }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        struct Passthrough<U, T> { upstream: U }
        impl Passthrough<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> { self.upstream.next() }
        }

        fun main() {
            mut p = Passthrough { upstream = Counting { at = 0, limit = 3 } };
            for v in p { print(v); }
        }
        "#,
        "1\n2\n3\n",
    );
}

/// The same shape reached through a DIRECT call rather than the loop — the
/// control that was already correct, pinned so the loop fix does not regress
/// it.
#[test]
fn a_direct_call_on_a_generic_adapter_drives_its_upstream() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> { fun next(&mut self): Option<T>; }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        struct Passthrough<U, T> { upstream: U }
        impl Passthrough<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> { self.upstream.next() }
        }

        fun main() {
            mut p = Passthrough { upstream = Counting { at = 0, limit = 3 } };
            match p.next() { Some(let v) => print(v), None => print(-1) }
        }
        "#,
        "1\n",
    );
}

/// B55's second trigger: an adapter CONSTRUCTED by a trait default. `Self`
/// nested in the default's return type (`Taken<Self, T>`) was left as the
/// abstract `Type::Trait`, so `Taken`'s `U` bound to the bare trait and
/// `self.upstream.next()` resolved to the trait's abstract member.
#[test]
fn a_trait_default_constructing_an_adapter_binds_self_to_the_receiver() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        struct Taken<U, T> { upstream: U, remaining: i32 }

        trait Iter<T> {
            fun next(&mut self): Option<T>;
            fun taken(self, count: i32): Taken<Self, T> {
                Taken { upstream = self, remaining = count }
            }
        }

        impl Taken<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> {
                if self.remaining <= 0 { ret None; }
                self.remaining = self.remaining - 1;
                self.upstream.next()
            }
        }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        fun main() {
            mut t = Counting { at = 0, limit = 5 }.taken(3);
            match t.next() { Some(let v) => print(v), None => print(-1) }
        }
        "#,
        "1\n",
    );
}

/// The same `Self`-in-a-type-argument gap at its smallest: a trait default
/// returning `Wrap<Self>` must yield `Wrap<Dog>`, so the payload is callable.
/// It used to yield `Wrap<Marker>` — a bare trait type, which has no methods.
#[test]
fn a_trait_default_returning_a_wrapper_of_self_yields_the_concrete_type() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        struct Wrap<U> { inner: U }

        trait Marker {
            fun tag(self): i32;
            fun wrapped(self): Wrap<Self> { Wrap { inner = self } }
        }

        struct Dog { legs: i32 }
        impl Dog with Marker { fun tag(self): i32 { self.legs } }

        fun main() { print(Dog { legs = 4 }.wrapped().inner.tag()); }
        "#,
        "4\n",
    );
}

/// A bare `Self` return keeps working — the exact-equality case the structural
/// substitution subsumes.
#[test]
fn a_trait_default_returning_bare_self_yields_the_concrete_type() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Marker {
            fun tag(self): i32;
            fun itself(self): Self { self }
        }

        struct Dog { legs: i32 }
        impl Dog with Marker { fun tag(self): i32 { self.legs } }

        fun main() { print(Dog { legs = 4 }.itself().tag()); }
        "#,
        "4\n",
    );
}

/// The full adapter pipeline both triggers compose into: a trait-default
/// constructor feeding a trait-default terminal over a bounded generic.
#[test]
fn a_trait_default_adapter_pipeline_runs() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::list::List;
        import std::option::{Option, Some, None};

        struct Taken<U, T> { upstream: U, remaining: i32 }

        trait Iter<T> {
            fun next(&mut self): Option<T>;
            fun taken(self, count: i32): Taken<Self, T> {
                Taken { upstream = self, remaining = count }
            }
            fun to_list(mut self): List<T> {
                mut out = List::new();
                for {
                    match self.next() {
                        Some(let v) => out.push(v),
                        None => jump break,
                    }
                }
                out
            }
        }

        impl Taken<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> {
                if self.remaining <= 0 { ret None; }
                self.remaining = self.remaining - 1;
                self.upstream.next()
            }
        }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        fun main() { print(Counting { at = 0, limit = 5 }.taken(3).to_list().len()); }
        "#,
        "3\n",
    );
}

/// `Self` in a return type reaches a GENERIC receiver too: inside
/// `relay<T: Marker>`, `t.wrapped()` is `Wrap<T>` — abstract here, concrete at
/// each monomorphization. It used to stay `Wrap<Marker>`, and the payload read
/// as a bare trait value with no members.
#[test]
fn a_self_returning_default_called_on_a_generic_receiver_stays_generic() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        struct Wrap<U> { inner: U }

        trait Marker {
            fun tag(self): i32;
            fun wrapped(self): Wrap<Self> { Wrap { inner = self } }
        }

        struct Dog { legs: i32 }
        impl Dog with Marker { fun tag(self): i32 { self.legs } }

        fun relay<T: Marker>(t: T): i32 { t.wrapped().inner.tag() }

        fun main() { print(relay(Dog { legs = 4 })); }
        "#,
        "4\n",
    );
}

/// Nesting: an adapter over an adapter, driven by the loop protocol. The
/// per-instantiation binding has to COMPOSE — the inner `Passthrough`'s `U` is
/// bound by the outer one's monomorphization.
#[test]
fn a_two_hop_generic_adapter_drives_through_both_layers() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> { fun next(&mut self): Option<T>; }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        struct Passthrough<U, T> { upstream: U }
        impl Passthrough<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> { self.upstream.next() }
        }

        fun main() {
            mut p = Passthrough {
                upstream = Passthrough { upstream = Counting { at = 0, limit = 3 } }
            };
            for v in p { print(v); }
        }
        "#,
        "1\n2\n3\n",
    );
}

/// B56, the trait-default shape: `self` inside a default is `Type::Trait`, so
/// the protocol guard missed and the loop fell through to a native `for...of`
/// over the struct's flat field array — a 3-element source yielded the two
/// FIELDS of `Counting`, silently.
#[test]
fn a_for_loop_over_self_in_a_trait_default_drives_the_protocol() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::list::List;
        import std::option::{Option, Some, None};

        trait Iter<T> {
            fun next(&mut self): Option<T>;
            fun to_list(mut self): List<T> {
                mut out = List::new();
                for v in self { out.push(v); }
                out
            }
        }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        fun main() { print(Counting { at = 0, limit = 3 }.to_list().len()); }
        "#,
        "3\n",
    );
}

/// B56, the bounded-generic shape: `it: I` with `I: Iter<i32>` is
/// `Type::Generic`, which missed the same guard. The loop summed the
/// receiver's FIELDS (`0 + 3`) instead of its elements (`1 + 2 + 3`).
#[test]
fn a_for_loop_over_a_bounded_generic_drives_the_protocol() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> { fun next(&mut self): Option<T>; }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        fun consume<I: Iter<i32>>(mut it: I): i32 {
            mut total = 0;
            for v in it { total = total + v; }
            total
        }

        fun main() { print(consume(Counting { at = 0, limit = 3 })); }
        "#,
        "6\n",
    );
}

/// B56, the diagnostic side: a `for` over a generic subject whose bounds
/// provide no iterator has nothing to iterate. It used to emit a native
/// `for...of` over an arbitrary value — `TypeError: it is not iterable` from a
/// clean compile. It must be a compile error.
#[test]
fn a_for_loop_over_an_unbounded_generic_is_a_compile_error() {
    assert_fails_with(
        r#"
        import std::io::print;

        fun consume<I>(it: I): i32 {
            mut total = 0;
            for _v in it { total = total + 1; }
            total
        }

        fun main() { print(consume(7)); }
        "#,
        "cannot iterate",
    );
}

/// B56, the generic-impl shape: `self` inside `impl Passthrough<type U: Iter<T>,
/// type T>` IS a `Type::Struct`, so it reached the protocol — and then hit
/// B55's bare-id emission. Both must hold at once.
#[test]
fn a_for_loop_over_self_in_a_generic_impl_drives_the_protocol() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> { fun next(&mut self): Option<T>; }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        struct Passthrough<U, T> { upstream: U }
        impl Passthrough<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> { self.upstream.next() }
            fun total(mut self): i32 {
                mut n = 0;
                for _v in self { n = n + 1; }
                n
            }
        }

        fun main() {
            print(Passthrough { upstream = Counting { at = 0, limit = 3 } }.total());
        }
        "#,
        "3\n",
    );
}

/// A generic bounded by a trait that provides no protocol method is the same
/// error as an unbounded one — the bound has to be an ITERATOR bound, not just
/// any bound.
#[test]
fn a_for_loop_over_a_generic_with_a_non_iterator_bound_is_a_compile_error() {
    assert_fails_with(
        r#"
        import std::io::print;

        trait Tag { fun tag(self): i32; }
        struct Counting { at: i32 }
        impl Counting with Tag { fun tag(self): i32 { 7 } }

        fun drive<I: Tag>(it: I) { for _v in it { print(1); } }
        fun main() { drive(Counting { at = 0 }); }
        "#,
        "cannot iterate",
    );
}

/// A trait default containing `for v in self` that no type ever instantiates
/// must still compile — the protocol resolution runs on the DECLARATION, and it
/// must not manufacture a diagnostic for a default nobody uses.
#[test]
fn an_uninstantiated_trait_default_iterating_self_still_compiles() {
    assert_compiles(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> {
            fun next(&mut self): Option<T>;
            fun count_them(mut self): i32 { mut n = 0; for _v in self { n = n + 1; } n }
        }

        struct Nothing { x: i32 }
        fun main() { print(Nothing { x = 1 }.x); }
        "#,
    );
}

/// Mixed: a bounded-generic FUNCTION whose `for` drives a generic ADAPTER —
/// B56's constraint dispatch feeding B55's per-instantiation emission.
#[test]
fn a_bounded_generic_function_drives_a_generic_adapter() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> { fun next(&mut self): Option<T>; }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        struct Passthrough<U, T> { upstream: U }
        impl Passthrough<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> { self.upstream.next() }
        }

        fun drive<I: Iter<i32>>(mut it: I) { for v in it { print(v); } }

        fun main() {
            drive(Passthrough { upstream = Counting { at = 0, limit = 3 } });
        }
        "#,
        "1\n2\n3\n",
    );
}

/// Mixed the other way: a TRAIT DEFAULT's `for v in self`, specialized for a
/// generic adapter — the `Self` re-dispatch and the adapter's own binding at
/// once.
#[test]
fn a_trait_default_loop_specialized_for_a_generic_adapter_counts_elements() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::{Option, Some, None};

        trait Iter<T> {
            fun next(&mut self): Option<T>;
            fun count_them(mut self): i32 { mut n = 0; for _v in self { n = n + 1; } n }
        }

        struct Counting { at: i32, limit: i32 }
        impl Counting with Iter<i32> {
            fun next(&mut self): Option<i32> {
                if self.at < self.limit { self.at = self.at + 1; Some(self.at) } else { None }
            }
        }

        struct Passthrough<U, T> { upstream: U }
        impl Passthrough<type U: Iter<T>, type T> with Iter<T> {
            fun next(&mut self): Option<T> { self.upstream.next() }
        }

        fun main() {
            print(Passthrough { upstream = Counting { at = 0, limit = 4 } }.count_them());
        }
        "#,
        "4\n",
    );
}

// --- B58: a bound on a trait's OWN generic parameter reaches its default ---
// --- bodies (proposal/iterator-adapters.md P4) -----------------------------

/// The headline shape: `trait Holder<T: Bound>`'s default calls one of
/// `Bound`'s members on a `T`-typed value. The analyzer always resolved the
/// member through the bound; codegen could not GROUND it — a trait default was
/// specialized under an EMPTY substitution, so the recorded
/// `GenericDispatch::OnConstraint(T, ..)` found no binding for `T` and fell
/// through to the trait's abstract member. (Pre-B55 that emitted an empty body
/// and threw at runtime; since B55's never-silent guard it is a hard error.)
#[test]
fn a_trait_default_calls_a_bound_member_on_its_own_parameter() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }

        trait Holder<T: Bound> {
            fun item(self): T;
            fun describe(self): str { self.item().label() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> { fun item(self): Dog { Dog {} } }

        fun main() { print(DogBox {}.describe()); }
        "#,
        "dog\n",
    );
}

/// The dispatch must follow the INSTANTIATING type, not merely compile: two
/// impls of the same trait at different parameters, each producing its own
/// implementation's output from the one shared default body.
#[test]
fn a_trait_default_bound_call_dispatches_per_implementing_type() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }
        struct Cat {}
        impl Cat with Bound { fun label(self): str { "cat" } }

        trait Holder<T: Bound> {
            fun item(self): T;
            fun describe(self): str { self.item().label() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> { fun item(self): Dog { Dog {} } }
        struct CatBox {}
        impl CatBox with Holder<Cat> { fun item(self): Cat { Cat {} } }

        fun main() { print(DogBox {}.describe()); print(CatBox {}.describe()); }
        "#,
        "dog\ncat\n",
    );
}

/// The guard rail, unchanged: an UNBOUNDED trait parameter still refuses
/// member access in a default body, with the same clean diagnostic it always
/// gave. The fix grounds a bound that was declared — it does not invent one.
#[test]
fn a_trait_default_cannot_call_a_member_on_an_unbounded_parameter() {
    assert_fails_with(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }

        trait Holder<T> {
            fun item(self): T;
            fun describe(self): str { self.item().label() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> { fun item(self): Dog { Dog {} } }

        fun main() { print(DogBox {}.describe()); }
        "#,
        "cannot call method 'label' on T",
    );
}

/// A multi-bound parameter (`T: A + B`) reaches the members of BOTH bounds
/// from the same default body — the bound list is scanned, not just its head.
#[test]
fn a_trait_default_reaches_the_members_of_every_bound() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Speaks { fun speak(self): str; }
        trait Named { fun name(self): str; }

        struct Dog {}
        impl Dog with Speaks { fun speak(self): str { "woof" } }
        impl Dog with Named { fun name(self): str { "rex" } }

        trait Holder<T: Speaks + Named> {
            fun item(self): T;
            fun both(self): str { self.item().name() + " says " + self.item().speak() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> { fun item(self): Dog { Dog {} } }

        fun main() { print(DogBox {}.both()); }
        "#,
        "rex says woof\n",
    );
}

/// The bound call nested inside a CLOSURE in the default body — the closure is
/// emitted within the specialized instance, so it inherits its substitution.
/// Two instantiations, so a stale binding cannot pass this.
#[test]
fn a_trait_default_bound_call_inside_a_closure_dispatches_per_type() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }
        struct Cat {}
        impl Cat with Bound { fun label(self): str { "cat" } }

        trait Holder<T: Bound> {
            fun item(self): T;
            fun shout(self): str { let render = || self.item().label(); render() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> { fun item(self): Dog { Dog {} } }
        struct CatBox {}
        impl CatBox with Holder<Cat> { fun item(self): Cat { Cat {} } }

        fun main() { print(DogBox {}.shout()); print(CatBox {}.shout()); }
        "#,
        "dog\ncat\n",
    );
}

/// An impl that OVERRIDES the bound-using default is unaffected: the override
/// wins, including for a sibling default that calls it on `self`.
#[test]
fn an_impl_overriding_a_bound_using_default_still_wins() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }

        trait Holder<T: Bound> {
            fun item(self): T;
            fun describe(self): str { self.item().label() }
            fun twice(self): str { self.describe() + self.describe() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> {
            fun item(self): Dog { Dog {} }
            fun describe(self): str { "OVERRIDE" }
        }

        fun main() { print(DogBox {}.twice()); }
        "#,
        "OVERRIDEOVERRIDE\n",
    );
}

/// Regression guard for B55's root cause B: `Self`-typed values in the SAME
/// body as parameter-typed ones. The default body seeds `T` now, and that must
/// not disturb the `Self` re-dispatch — `self.me()` still returns the concrete
/// receiver, and the round trip keeps both halves per instantiation.
#[test]
fn a_trait_default_mixes_self_typed_and_parameter_typed_values() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }
        struct Cat {}
        impl Cat with Bound { fun label(self): str { "cat" } }

        trait Holder<T: Bound> {
            fun item(self): T;
            fun tag(self): str;
            fun mixed(self): str { self.tag() + ":" + self.item().label() }
            fun me(self): Self { self }
            fun round(self): str { self.me().mixed() }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> {
            fun item(self): Dog { Dog {} }
            fun tag(self): str { "D" }
        }
        struct CatBox {}
        impl CatBox with Holder<Cat> {
            fun item(self): Cat { Cat {} }
            fun tag(self): str { "C" }
        }

        fun main() { print(DogBox {}.round()); print(CatBox {}.round()); }
        "#,
        "D:dog\nC:cat\n",
    );
}

/// The bound-to-bound leg — P4's own quoted repro. The default hands its `T`
/// to a binder that requires the SAME bound (`impl Wrap<type U: Bound>`).
/// This failed in the analyzer, not codegen: the return-type-only inference
/// re-bound the call's declared return `T` — which, `item` being a member of
/// the very trait whose default this is, IS the enclosing parameter — to the
/// expectation, dropping its bound and reporting "generic parameter 'U' is
/// missing the bound ': Bound'".
#[test]
fn a_trait_default_passes_its_parameter_to_a_binder_requiring_the_same_bound() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Wrap<U> { inner: U }
        impl Wrap<type U: Bound> { fun show(self): str { self.inner.label() } }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }

        trait Holder<T: Bound> {
            fun item(self): T;
            fun wrapped(self): Wrap<T> { Wrap { inner = self.item() } }
        }

        struct DogBox {}
        impl DogBox with Holder<Dog> { fun item(self): Dog { Dog {} } }

        fun main() { print(DogBox {}.wrapped().show()); }
        "#,
        "dog\n",
    );
}

/// A GENERIC impl: the trait argument is written in the impl's own terms
/// (`impl Bag<type E: Bound> with Holder<E>`), so grounding `T` takes two hops
/// — the impl's binder from the concrete receiver, then the trait's parameter
/// through it. Two element types, so the hop cannot be a constant.
#[test]
fn a_generic_impl_grounds_the_traits_parameter_through_its_own_binder() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        trait Bound { fun label(self): str; }

        struct Dog {}
        impl Dog with Bound { fun label(self): str { "dog" } }
        struct Cat {}
        impl Cat with Bound { fun label(self): str { "cat" } }

        struct Bag<E> { element: E }
        trait Holder<T: Bound> {
            fun item(self): T;
            fun describe(self): str { self.item().label() }
        }
        impl Bag<type E: Bound> with Holder<E> { fun item(self): E { self.element } }

        fun main() {
            print(Bag { element = Dog {} }.describe());
            print(Bag { element = Cat {} }.describe());
        }
        "#,
        "dog\ncat\n",
    );
}

// --- B62: a pattern capture that takes ownership of a resource payload is
// destroyed at its scope end (`proposal/affine-moves.md` §7) ------------------

/// The `[resource] struct Res` + `Drop` preamble every B62 pin below shares.
const B62_PRELUDE: &str = r#"
    import std::io::print;
    import std::option::Option::{ self, Some, None };
    import std::drop::{ Drop, drop };
    [resource] struct Res {
        tag: str,
    }
    impl Res with Drop {
        fun drop(&mut self) {
            print(i"drop {self.tag}");
        }
    }
"#;

fn b62_program(body: &str) -> String {
    format!("{B62_PRELUDE}{body}")
}

#[test]
fn b62_a_match_leg_capture_is_destroyed_at_the_leg_end() {
    // The filed bug. Matching by value CONSUMES the subject (R6), so `o`'s own
    // scope-end teardown is suppressed and the capture is the payload's only
    // owner — but the drop planner never enrolled it, so the leg ended and
    // nothing was destroyed. Before the fix this printed `leg payload\nafter`
    // and leaked; it is the idiom B60 steers `if is_some { unwrap }` toward,
    // which is what made it urgent.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "payload" });
                match o {
                    Some(let r) => print(i"leg {r.tag}"),
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg payload\ndrop payload\nafter\n",
    );
}

#[test]
fn b62_a_nested_pattern_capture_is_destroyed() {
    // The capture sits two levels down (`Some((let r, let n))`) and only one
    // element is a resource: the enrollment is per CAPTURE, decided by the
    // capture's own type, not by the pattern's shape.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<(Res, i32)> = Some((Res { tag = "nested" }, 7));
                match o {
                    Some((let r, let n)) => print(i"leg {r.tag} {n}"),
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg nested 7\ndrop nested\nafter\n",
    );
}

#[test]
fn b62_a_mut_match_capture_is_destroyed() {
    // `mut` at a binder changes mutability, not ownership. (A `mut` resource
    // PARAMETER is rejected — it would copy — but a `mut` capture takes the
    // payload by move like any other, so it owns and drops.)
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "before" });
                match o {
                    Some(mut r) => {
                        r.tag = "mutated";
                        print(i"leg {r.tag}");
                    }
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg mutated\ndrop mutated\nafter\n",
    );
}

#[test]
fn b62_two_captures_in_one_leg_destroy_in_reverse_order() {
    // Drop timing and order (`docs/spec/memory.md`): still-owned resources drop
    // in REVERSE declaration order, and a leg's captures are declared left to
    // right, so the second payload dies first — the same order a scope's `let`s
    // get from `walk_scope_body`'s nested tries.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            [resource] enum Both {
                Pair(Res, Res),
                Nothing,
            }
            fun main() {
                let both = Both::Pair(Res { tag = "first" }, Res { tag = "second" });
                match both {
                    Both::Pair(let x, let y) => print(i"leg {x.tag} {y.tag}"),
                    Both::Nothing => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg first second\ndrop second\ndrop first\nafter\n",
    );
}

#[test]
fn b62_a_guarded_leg_capture_is_destroyed() {
    // A guarded leg binds nothing — B53 records its captures as ACCESSORS into
    // the subject and substitutes them at every reference — so the teardown
    // destroys through the accessor. The subject was consumed by the match, so
    // that slot has exactly one owner.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "guarded" });
                match o {
                    Some(let r) if r.tag == "guarded" => print(i"leg {r.tag}"),
                    Some(let other) => print(i"other {other.tag}"),
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg guarded\ndrop guarded\nafter\n",
    );
}

#[test]
fn b62_a_rejected_guard_destroys_nothing_and_the_next_leg_owns() {
    // B59's ordering decision, read for resources: a guard is a decision
    // procedure and a rejected leg must leave no trace. The teardown wraps the
    // leg BODY, which a rejected guard never enters, so the payload survives
    // into the next leg — which takes it and destroys it exactly once.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "kept" });
                match o {
                    Some(let a) if a.tag == "nope" => print(i"first {a.tag}"),
                    Some(let b) => print(i"second {b.tag}"),
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "second kept\ndrop kept\nafter\n",
    );
}

#[test]
fn b62_a_capture_moved_onward_is_destroyed_once_at_its_destination() {
    // The capture leaves the leg as the match's value, so it is not owned at
    // the leg's end and does not drop there; the `let` it lands in owns it and
    // drops it at ITS scope end. Exactly one destruction, after `after`.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "moved" });
                let out = match o {
                    Some(let r) => r,
                    None => Res { tag = "default" },
                };
                print(i"got {out.tag}");
                print("after");
            }
            "#,
        ),
        "got moved\ndrop moved\nafter\n",
    );
}

#[test]
fn b62_a_capture_passed_by_own_is_destroyed_once_in_the_callee() {
    // `own` moves, so the leg no longer owns it — the callee's own scope-end
    // teardown is the single destruction, and it runs before `after`.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "sunk" });
                match o {
                    Some(let r) => sink(r),
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "sink sunk\ndrop sunk\nafter\n",
    );
}

#[test]
fn b62_a_capture_stored_in_a_struct_is_destroyed_with_the_struct() {
    // A struct literal moves resources in (R5): the leg hands ownership to the
    // aggregate, which is itself a resource by containment and drops the
    // payload at the binding's scope end.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            struct Holder {
                item: Res,
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "stored" });
                let holder = match o {
                    Some(let r) => Holder { item = r },
                    None => Holder { item = Res { tag = "default" } },
                };
                print(i"held {holder.item.tag}");
                print("after");
            }
            "#,
        ),
        "held stored\ndrop stored\nafter\n",
    );
}

#[test]
fn b62_a_capture_returned_out_of_the_function_is_destroyed_by_the_caller() {
    // R4: returns move out, including through a match tail. The leg drops
    // nothing and the caller's binding is the owner.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun unwrap_or_default(own o: Option<Res>): Res {
                match o {
                    Some(let r) => r,
                    None => Res { tag = "default" },
                }
            }
            fun main() {
                let got = unwrap_or_default(Some(Res { tag = "returned" }));
                print(i"got {got.tag}");
                print("after");
            }
            "#,
        ),
        "got returned\ndrop returned\nafter\n",
    );
}

#[test]
fn b62_a_leg_that_does_not_run_destroys_nothing() {
    // The other arm is taken: the payload never existed, and the teardown lives
    // inside the leg body, so nothing runs. (The `None` subject owns nothing.)
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = None;
                match o {
                    Some(let r) => print(i"leg {r.tag}"),
                    None => print("none-arm"),
                }
                print("after");
            }
            "#,
        ),
        "none-arm\nafter\n",
    );
}

#[test]
fn b62_an_early_return_out_of_a_leg_still_destroys_the_capture() {
    // Every exit runs drops (`docs/spec/memory.md`, drop timing): the leg's
    // teardown is a `finally`, so `ret` leaves through it.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun pick(own o: Option<Res>): i32 {
                match o {
                    Some(let r) => {
                        print(i"leg {r.tag}");
                        ret 1;
                    }
                    None => { ret 0; }
                }
                2
            }
            fun main() {
                let got = pick(Some(Res { tag = "early" }));
                print(i"got {got}");
                print("after");
            }
            "#,
        ),
        "leg early\ndrop early\ngot 1\nafter\n",
    );
}

#[test]
fn b62_a_leg_capture_inside_a_loop_is_destroyed_each_iteration() {
    // The capture is declared inside the repeatable interior, so its teardown
    // is per-iteration — the same treatment a resource `let` in a loop body
    // gets, and the reason R8 only polices bindings declared OUTSIDE the loop.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun make(n: i32): Option<Res> {
                Some(Res { tag = i"loop{n}" })
            }
            fun main() {
                for n in [0, 1] {
                    match make(n) {
                        Some(let r) => print(i"leg {r.tag}"),
                        None => print("none"),
                    }
                }
                print("after");
            }
            "#,
        ),
        "leg loop0\ndrop loop0\nleg loop1\ndrop loop1\nafter\n",
    );
}

#[test]
fn b62_the_conditional_teardown_idiom_still_destroys_exactly_once() {
    // The shape `docs/spec/memory.md` names as R7's answer. `drop(c)` moves the
    // capture into the sink, so the leg does not also destroy it — the guard
    // against the obvious over-enrollment.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                mut o: Option<Res> = Some(Res { tag = "taken" });
                match o.take() {
                    Some(let c) => drop(c),
                    None => {}
                }
                print("after");
            }
            "#,
        ),
        "drop taken\nafter\n",
    );
}

#[test]
fn b62_an_is_capture_does_not_enroll_and_is_destroyed_once_by_its_subject() {
    // The ownership split's negative half. `x is Some(let r)` is a TEST, not a
    // consuming match (`is_some`'s body is exactly this, and B60 left it free
    // on a resource), so the subject is loaned and stays the owner. Enrolling
    // the capture here would destroy the payload twice.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "tested" });
                if o is Some(let r) {
                    print(i"is {r.tag}");
                }
                print("after");
            }
            "#,
        ),
        "is tested\ndrop tested\nafter\n",
    );
}

#[test]
fn b62_a_loaned_match_subject_capture_does_not_enroll() {
    // R6's second sentence: matching a loan (`match &x`) inspects without
    // consuming, so the subject keeps ownership and its own scope-end teardown
    // is the single destruction.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "loaned" });
                match &o {
                    Some(let r) => print(i"leg {r.tag}"),
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg loaned\nafter\ndrop loaned\n",
    );
}

#[test]
fn b62_a_destructure_capture_is_destroyed_at_its_scope_end() {
    // The same root cause in the `let`-pattern position, which the drop
    // planner's `Destructure` arm recorded as a known leak. `let (r, n) = pair`
    // consumes `pair`, so the capture is the payload's only owner and drops at
    // the enclosing scope's end like any `let`.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let pair = (Res { tag = "destructured" }, 3);
                let (r, n) = pair;
                print("after");
                print(i"pair {r.tag} {n}");
            }
            "#,
        ),
        "after\npair destructured 3\ndrop destructured\n",
    );
}

#[test]
fn b62_a_loaned_destructure_capture_does_not_enroll() {
    // `let (r, n) = &pair` loans: `pair` is never consumed, so it stays the
    // owner and the captures must not double-enroll.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let pair = (Res { tag = "borrowed" }, 3);
                let (r, n) = &pair;
                print(i"pair {r.tag} {n}");
                print("after");
            }
            "#,
        ),
        "pair borrowed 3\nafter\ndrop borrowed\n",
    );
}

#[test]
fn b62_a_data_capture_is_untouched_by_the_enrollment() {
    // Data captures are completely unaffected: the program below owns one
    // resource (so drop planning is switched on) and matches a DATA option
    // beside it. Exactly one `try` is emitted — the resource `let`'s — and the
    // data leg gets no teardown at all.
    let js = compile(&b62_program(
        r#"
        fun main() {
            let kept = Res { tag = "kept" };
            let o: Option<i32> = Some(5);
            match o {
                Some(let n) => print(i"leg {n}"),
                None => print("none"),
            }
            print(i"kept {kept.tag}");
        }
        "#,
    ))
    .expect("expected a clean compile");
    assert_eq!(
        js.matches("try").count(),
        1,
        "unexpected teardown in:\n{js}"
    );
}

#[test]
fn b62_an_overwritten_mut_capture_destroys_both_values_once_each() {
    // R2 through a capture: assigning onto a `mut` capture that still owns its
    // payload drops the OLD value at the assignment, and the leg's teardown
    // destroys the new one. Two values, one destruction each.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "old" });
                match o {
                    Some(mut r) => {
                        r = Res { tag = "new" };
                        print(i"leg {r.tag}");
                    }
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "drop old\nleg new\ndrop new\nafter\n",
    );
}

#[test]
fn b62_a_leg_capture_and_a_leg_local_drop_in_reverse_declaration_order() {
    // The capture is declared before the leg's own statements, so its teardown
    // wraps theirs: the local dies first, the capture last — the same nesting
    // `walk_scope_body` gives two consecutive resource `let`s.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun main() {
                let o: Option<Res> = Some(Res { tag = "capture" });
                match o {
                    Some(let r) => {
                        let local = Res { tag = "local" };
                        print(i"leg {r.tag} {local.tag}");
                    }
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "leg capture local\ndrop local\ndrop capture\nafter\n",
    );
}

#[test]
fn b62_a_capture_consumed_by_a_nested_match_is_destroyed_once() {
    // The outer capture is the inner match's subject, so the inner match
    // consumes it and the outer leg drops nothing; the inner capture is the
    // payload's last owner. One destruction, at the inner leg's end.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            [resource] enum Wrap {
                Inner(Res),
                Nothing,
            }
            fun main() {
                let w: Option<Wrap> = Some(Wrap::Inner(Res { tag = "deep" }));
                match w {
                    Some(let inner) => match inner {
                        Wrap::Inner(let r) => print(i"deep {r.tag}"),
                        Wrap::Nothing => print("nothing"),
                    },
                    None => print("none"),
                }
                print("after");
            }
            "#,
        ),
        "deep deep\ndrop deep\nafter\n",
    );
}

#[test]
fn b62_a_conditionally_moved_capture_is_an_r7_error() {
    // R7 already governed captures — the affine scan seeds them
    // (`seed_pattern_bindings`) so a leg-local move is compared across the
    // branch — and the drop planner's enrollment must not open an escape hatch
    // from it: a capture moved on one path and destroyed on another is exactly
    // the runtime drop flag R7 exists to rule out. This pin guards that the
    // rejection survives the enrollment.
    assert_fails_with(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let flag = true;
                let o: Option<Res> = Some(Res { tag = "conditional" });
                match o {
                    Some(let r) => {
                        if flag {
                            sink(r);
                        }
                    }
                    None => print("none"),
                }
            }
            "#,
        ),
        "moved on one path through this branch but not another",
    );
}

// --- B62's residuals: found while pinning the split, each a DIFFERENT rule ----

#[test]
fn b62_an_is_capture_consumed_by_an_own_call_is_rejected() {
    // `is` loans its subject, so the capture is a view into a value the subject
    // still owns. `own`-passing it hands a second owner the payload while the
    // subject's scope-end teardown still fires: the program below printed
    // `sink ic / drop ic / after / drop ic` — one value, TWO destructions.
    //
    // This is B60's rule (a body may only consume what it owns) in the capture
    // position rather than the parameter position, with its own diagnostic and
    // steer ("match by value, or `take`"). CLOSED by B65; the ownership split
    // B62 pins is what makes it a bug: a loaned capture owns nothing, so it may
    // not be consumed.
    assert_fails(&b62_program(
        r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "ic" });
                if o is Some(let r) {
                    sink(r);
                }
                print("after");
            }
            "#,
    ));
}

#[test]
fn b62_a_loaned_match_capture_consumed_by_an_own_call_is_rejected() {
    // The same hole through `match &x`, which R6 defines as inspecting without
    // consuming. Printed `sink lc / drop lc / after / drop lc` before B65.
    assert_fails(&b62_program(
        r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "lc" });
                match &o {
                    Some(let r) => sink(r),
                    None => {}
                }
                print("after");
            }
            "#,
    ));
}

#[test]
fn b62_a_generic_capture_never_moved_out_is_rejected_at_a_resource_instantiation() {
    // R11 requires an `own T` parameter to be moved out on every path, because
    // a generic body is emitted once and cannot destroy a `T`. A pattern
    // capture of generic type is the same situation and was not checked: the
    // match consumes `o` (so the parameter passes the exactly-once test), the
    // capture `v` is never moved out, and the payload leaked — this printed
    // `some / after` with no destruction.
    //
    // CLOSED by B66, which widened `check_own_generic_exactly_once` from `own`
    // parameters to every value the body would have to destroy. Concrete
    // resource captures are unaffected: they are enrolled and destroyed (B62),
    // which is why this was a residual and not a hole in the enrollment.
    assert_fails(&b62_program(
        r#"
            fun peek<type T>(own o: Option<T>) {
                match o {
                    Some(let v) => print("some"),
                    None => print("none"),
                }
            }
            fun main() {
                peek(Some(Res { tag = "gc" }));
                print("after");
            }
            "#,
    ));
}

// === `Task<Task<T>>` assimilation (async-polymorphism.md Part B) =============
//
// A task of a task does not exist at runtime: `Task` is a host thenable, and
// the promise resolution procedure ADOPTS a thenable result instead of boxing
// it, recursively. The type used to sit one level deeper than the value —
// `await` on a nested handle typed `Task<i32>` over a runtime `7`. The handle's
// payload is now assimilated wherever a `Task<..>` is FORMED (the `async` seam
// and generic substitution), which makes `Task<..>` idempotent as a type
// constructor and `await`'s single unwrap exact.

/// The runtime truth this is all measured against: one `await` on a nested task
/// yields the INNERMOST value, not a handle.
#[test]
fn a_nested_task_awaits_to_the_inner_value() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun main() {
            let inner: Task<i32> = async { 7 };
            let outer = async { inner };
            print(await inner_value(outer));
        }

        fun inner_value(outer: Task<i32>): Task<i32> { outer }
        "#,
        "7\n",
    );
}

/// The construction seam: `async { <a task> }` adds no layer — the handle it
/// yields is a `Task<i32>`, and that is what the runtime holds.
#[test]
fn an_async_body_that_is_a_task_assimilates_at_construction() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun main() {
            let inner: Task<i32> = async { 7 };
            let outer: Task<i32> = async { inner };
            let value: i32 = await outer;
            print(value);
        }
        "#,
        "7\n",
    );
}

/// The typing this closes: `await` on a nested task is an `i32`, matching the
/// value it produces. Before assimilation this was `Task<i32>` — one layer
/// deeper than the runtime.
#[test]
fn awaiting_a_nested_task_types_as_the_inner_value() {
    assert_compiles(
        r#"
        import std::task::Task;

        fun main() {
            let inner: Task<i32> = async { 7 };
            let outer = async { inner };
            let value: i32 = await outer;
        }
        "#,
    );
}

/// The other half, and the user-visible change: the one-layer-deep type is now
/// REJECTED. Nothing produces a `Task<Task<i32>>`, so annotating one is an
/// error rather than a silent lie about the value.
#[test]
fn a_nested_task_no_longer_types_one_layer_deep() {
    assert_fails_with(
        r#"
        import std::task::Task;

        fun main() {
            let inner: Task<i32> = async { 7 };
            let outer = async { inner };
            let value: Task<i32> = await outer;
        }
        "#,
        "Expected Task<i32>, but got i32 instead.",
    );
}

/// No infinite regress, and no residue: a CHAIN of wrapping collapses to one
/// layer, because each construction assimilates as it is formed.
#[test]
fn a_chain_of_nested_tasks_collapses_to_one_layer() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun main() {
            let a: Task<i32> = async { 7 };
            let b: Task<i32> = async { a };
            let c: Task<i32> = async { b };
            let d: Task<i32> = async { c };
            let value: i32 = await d;
            print(value);
        }
        "#,
        "7\n",
    );
}

/// The same chain typed the old way is rejected at every depth — the pin that
/// the collapse is total, not a single-layer trim. The WRITTEN deep type
/// assimilates too since B559 (`Task<Task<i32>>` is `Task<i32>`), so the
/// refusal names the one layer the awaited value is not.
#[test]
fn a_chain_of_nested_tasks_rejects_the_deep_type() {
    assert_fails_with(
        r#"
        import std::task::Task;

        fun main() {
            let a: Task<i32> = async { 7 };
            let b = async { a };
            let c = async { b };
            let value: Task<Task<i32>> = await c;
        }
        "#,
        "Expected Task<i32>, but got i32 instead.",
    );
}

/// An `async` literal directly inside an `async` literal — the same seam with
/// no intervening binding, so the body type arrives already a handle.
#[test]
fn an_async_literal_body_assimilates() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun main() {
            let outer: Task<i32> = async { async { 7 } };
            let value: i32 = await outer;
            print(value);
        }
        "#,
        "7\n",
    );
}

/// THE SHARP EDGE: a generic `T` that happens to instantiate at a `Task`. The
/// declared return `Task<T>` would substitute to `Task<Task<i32>>` — the very
/// type the host cannot hold — so substitution assimilates too. Verified
/// against the runtime: the program prints the inner value.
#[test]
fn a_generic_wrapper_instantiated_at_a_task_assimilates() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun wrap<T>(t: T): Task<T> { async { t } }

        fun main() {
            let inner: Task<i32> = async { 7 };
            let wrapped: Task<i32> = wrap(inner);
            let value: i32 = await wrapped;
            print(value);
        }
        "#,
        "7\n",
    );
}

/// The generic edge's negative half: the pre-assimilation typing is rejected.
#[test]
fn a_generic_wrapper_at_a_task_rejects_the_deep_type() {
    assert_fails_with(
        r#"
        import std::task::Task;

        fun wrap<T>(t: T): Task<T> { async { t } }

        fun main() {
            let inner: Task<i32> = async { 7 };
            let value: Task<i32> = await wrap(inner);
        }
        "#,
        "Expected Task<i32>, but got i32 instead.",
    );
}

/// The combinators see the assimilated element type, so a join over
/// generically-wrapped tasks yields the values the host actually produces.
#[test]
fn settle_all_over_generically_wrapped_tasks_yields_values() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun wrap<T>(t: T): Task<T> { async { t } }

        fun main() {
            let a: Task<i32> = async { 1 };
            let b: Task<i32> = async { 2 };
            let results: List<i32> = Task::settle_all([wrap(a), wrap(b)]);
            print(results[0] + results[1]);
        }
        "#,
        "3\n",
    );
}

/// The precision guard on the generic seam: the SAME wrapper at a non-task
/// argument is untouched — `wrap(5)` is a `Task<i32>`, one layer, as always.
#[test]
fn a_generic_wrapper_at_a_non_task_is_unaffected() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun wrap<T>(t: T): Task<T> { async { t } }

        fun main() {
            let wrapped: Task<i32> = wrap(5);
            let value: i32 = await wrapped;
            print(value);
        }
        "#,
        "5\n",
    );
}

/// Assimilation is `Task`-specific: every other nesting type constructor keeps
/// its layers, including generic instantiation at its own type.
#[test]
fn non_task_nesting_is_untouched_by_assimilation() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::option::Option::{ self, Some, None };

        fun hold<T>(value: T): Option<T> { Some(value) }

        fun main() {
            let nested: Option<Option<i32>> = hold(Some(4));
            let lists: List<List<i32>> = [[1], [2]];
            match nested {
                Some(let inner) => match inner {
                    Some(let value) => print(value + lists[1][0]),
                    None => print("none"),
                },
                None => print("none"),
            }
        }
        "#,
        "6\n",
    );
}

/// A plain (non-async) function returning a handle is NOT a nesting site: it
/// hands back the task it built, and the type says so.
#[test]
fn a_plain_function_returning_a_task_still_yields_a_handle() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        fun make(): Task<i32> { async { 7 } }

        fun main() {
            let handle: Task<i32> = make();
            print(await handle);
        }
        "#,
        "7\n",
    );
}

/// B149: an `async fun` whose DECLARED return is itself a `Task`. Its calls are
/// implicitly awaited, so the host assimilates the returned handle and the call
/// site receives the inner `i32` — and the call now TYPES as that value, read
/// off the written `async` (`assimilated_task_payload` at the call). Until B149
/// the type still read `Task<i32>`, one layer deeper than the value. A function
/// async only by inference is decided after typing (`async_infer::infer`) and
/// keeps its declared type — that residual is not this shape.
#[test]
fn an_async_function_returning_a_task_types_as_the_value() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        async fun make(): Task<i32> { async { 7 } }
        async fun plain(): i32 { 3 }

        fun main() {
            let result = make();
            print(result);
            let value: i32 = make();
            print(value + 1);
            print(plain() + 1);
        }
        "#,
        "7\n8\n4\n",
    );
    // The handle spelling is refused now: the call is the value.
    assert_fails_with(
        r#"
        import std::task::Task;

        async fun make(): Task<i32> { async { 7 } }

        fun main() { let result: Task<i32> = make(); }
        "#,
        "Expected Task<i32>, but got i32",
    );
}

// --- B66: a generic body cannot destroy a `T`, so no delta-resource value may
// reach a scope-end drop (`proposal/affine-moves.md` §9.2) ---------------------

#[test]
fn b66_the_generic_capture_leak_names_the_capture_at_the_instantiation() {
    // C2 for the widened check: primary at the INSTANTIATION (A2 — user code
    // only, never inside the generic), note into the body at the capture.
    assert_fails_spanning(
        &b62_program(
            r#"
            fun peek<type T>(own o: Option<T>) {
                match o {
                    Some(let v) => print("some"),
                    None => print("none"),
                }
            }
            fun main() {
                peek(Some(Res { tag = "gc" }));
            }
            "#,
        ),
        "peek(Some(Res { tag = \"gc\" }))",
        "a resource-typed value still owns its payload where its scope ends",
    );
}

#[test]
fn b66_a_generic_capture_moved_on_is_clean() {
    // The load-bearing negative: the rule is about values the body would have to
    // DESTROY, not about captures. Move the capture onward — here into the
    // returned `Some` — and the same generic is accepted and runs, with the
    // caller destroying the payload exactly once.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun repack<type T>(own o: Option<T>): Option<T> {
                match o {
                    Some(let v) => Some(v),
                    None => None,
                }
            }
            fun main() {
                let back = repack(Some(Res { tag = "moved" }));
                print("after");
            }
            "#,
        ),
        "drop moved\nafter\n",
    );
}

#[test]
fn b66_a_concrete_capture_that_drops_at_its_scope_end_is_untouched() {
    // The regression guard the widening most needs: B62's enrollment is for
    // CONCRETE resource captures, which a monomorphic body destroys perfectly
    // well. This is the same program as the rejected generic, written at a
    // concrete type — it must still compile AND still print the drop. Only a
    // generic body is unable to destroy, so only a generic body is asked.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun peek(own o: Option<Res>) {
                match o {
                    Some(let v) => print(i"some {v.tag}"),
                    None => print("none"),
                }
            }
            fun main() {
                peek(Some(Res { tag = "concrete" }));
                print("after");
            }
            "#,
        ),
        "some concrete\ndrop concrete\nafter\n",
    );
}

#[test]
fn b66_a_generic_local_that_would_drop_at_its_scope_end_is_rejected() {
    // The widening is to `plan_scope`'s whole `dropped` set, not to captures
    // specially — the honest reading of "a generic body cannot destroy a `T`".
    // A `let` local of delta-resource type is the same leak with no pattern in
    // sight, and would have stayed open under a capture-only fix.
    let source = b62_program(
        r#"
            fun stash<type T>(own value: T) {
                let held = value;
            }
            fun main() {
                stash(Res { tag = "local" });
            }
            "#,
    );
    assert_fails_spanning(
        &source,
        "stash(Res { tag = \"local\" })",
        "a resource-typed value still owns its payload where its scope ends",
    );
    // The note names the offending binding and points into the generic body.
    let rejections = r11_rejections(&source);
    assert_eq!(rejections.len(), 1, "one rejection; got: {rejections:#?}");
    let (note_msg, _, _) = rejections[0].2.as_ref().expect("a note into the body");
    assert!(
        note_msg.contains("`held` still owns a value where its scope ends"),
        "the note names the local; got: {note_msg:?}"
    );
}

#[test]
fn b66_a_generic_overwrite_that_would_drop_the_old_value_is_rejected() {
    // The THIRD and last place the drop planner schedules a destruction: R2's
    // overwrite drop. `mut held = a; held = b;` must destroy `a` at the
    // assignment, which a generic body cannot do — before this, `swap` compiled
    // and printed only `drop second`, silently leaking `first`.
    //
    // Found while auditing whether the widening was complete, and closed here
    // rather than filed: the whole point of this arc is that a rule enforced at
    // one position and stated at all of them is how these holes are made.
    let source = r#"
        import std::io::print;
        import std::drop::{ Drop, drop };
        [resource] struct Db { tag: str }
        impl Db with Drop { fun drop(&mut self) { print(i"drop {self.tag}"); } }
        fun swap<T>(own a: T, own b: T): T {
            mut held = a;
            held = b;
            held
        }
        fun main() {
            let out = swap(Db { tag = "first" }, Db { tag = "second" });
            drop(out);
        }
        "#;
    assert_fails_spanning(
        source,
        "swap(Db { tag = \"first\" }, Db { tag = \"second\" })",
        "a resource-typed value is overwritten while it still owns a payload",
    );
    // The note lands on the ASSIGNMENT, not on the binding — that is the line
    // the user has to change, and R2 is named so the rule is findable.
    let rejections = r11_rejections(source);
    assert_eq!(rejections.len(), 1, "one rejection; got: {rejections:#?}");
    let (note_msg, note_range, _) = rejections[0].2.as_ref().expect("a note into the body");
    assert!(
        note_msg.contains("would have to destroy `held`'s previous value (R2)"),
        "the note names the overwritten binding and the rule; got: {note_msg:?}"
    );
    let assignment_at = source.find("held = b").unwrap();
    assert_eq!(
        *note_range,
        assignment_at..assignment_at + "held = b".len(),
        "the note spans the assignment"
    );
}

#[test]
fn b66_a_concrete_overwrite_still_drops_the_old_value() {
    // The guard: R2's overwrite drop is correct and stays correct at a concrete
    // type, where the body CAN destroy. Only a generic body is asked.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::drop::{ Drop, drop };
        [resource] struct Db { tag: str }
        impl Db with Drop { fun drop(&mut self) { print(i"drop {self.tag}"); } }
        fun main() {
            mut held = Db { tag = "first" };
            held = Db { tag = "second" };
            print("end");
        }
        "#,
        "drop first\ndrop second\nend\n",
    );
}

// --- B101: R2's overwrite through a place the generic body does not own ------
// B94 and B99 made a write THROUGH a `&mut` and a write OVER a component
// destroy what they replace. Both drops are per-type glue a generic body cannot
// emit, so at a resource instantiation the body owes a destruction it cannot
// run — and `check_own_generic_exactly_once` did not look: its `place_overwrites`
// was deliberately empty, with the reason recorded in the code. It looks now,
// at the per-instantiation DELTA place set, so a concrete resource written
// inside a generic body stays chunk 3's report. See proposal/destruction.md R11.

/// The B101 pin family's shared preamble.
fn b101_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::drop::{{ Drop, drop }};
        import std::option::Option::{{ self, Some, None }};
        [resource] struct Guard {{ label: str }}
        impl Guard with Drop {{ fun drop(&mut self) {{ print(i"dropped {{self.label}}"); }} }}
        {body}
        "#
    )
}

#[test]
fn b101_a_generic_write_through_a_mut_t_is_rejected() {
    // The filed shape. `slot = value` inside `&mut T` is B94's write: it
    // destroys the pointee's outgoing value, which at `T := Guard` is a `Guard`
    // the shared body cannot destroy. Before this it compiled and printed
    // "before\nafter\ndropped second" — "first" leaked outright.
    let source = b101_program(
        r#"
        fun set<T>(slot: &mut T, own value: T) { slot = value; }
        fun main() {
            mut g = Guard { label = "first" };
            set(&mut g, Guard { label = "second" });
        }
        "#,
    );
    assert_fails_spanning(
        &source,
        "set(&mut g, Guard { label = \"second\" })",
        "a resource-typed value is overwritten while it still owns a payload",
    );
    let rejections = r11_rejections(&source);
    assert_eq!(rejections.len(), 1, "one rejection; got: {rejections:#?}");
    let (note_msg, note_range, _) = rejections[0].2.as_ref().expect("a note into the body");
    assert!(
        note_msg.contains("would have to destroy `slot`'s previous value (R2)"),
        "the note names the written place and the rule; got: {note_msg:?}"
    );
    let assignment_at = source.find("slot = value").unwrap();
    assert_eq!(
        *note_range,
        assignment_at..assignment_at + "slot = value".len(),
        "the note spans the assignment"
    );
}

#[test]
fn b101_a_generic_write_through_a_reborrow_is_rejected() {
    // The same write under a second name. `binding_or_param_is_view` follows the
    // copy chain, so a local bound to a `&mut` of the parameter is a loan too —
    // which is what keeps the question at the place rather than at the
    // parameter list.
    let source = b101_program(
        r#"
        fun set<T>(slot: &mut T, own value: T) {
            let inner = &mut slot;
            inner = value;
        }
        fun main() {
            mut g = Guard { label = "first" };
            set(&mut g, Guard { label = "second" });
        }
        "#,
    );
    assert_fails_spanning(
        &source,
        "set(&mut g, Guard { label = \"second\" })",
        "a resource-typed value is overwritten while it still owns a payload",
    );
    let rejections = r11_rejections(&source);
    let (note_msg, _, _) = rejections[0].2.as_ref().expect("a note into the body");
    assert!(
        note_msg.contains("would have to destroy `inner`'s previous value (R2)"),
        "the note names the re-borrow; got: {note_msg:?}"
    );
}

#[test]
fn b101_a_generic_write_over_a_component_is_rejected() {
    // B99's arm inside a generic body: `holder.item = value` overwrites a
    // `T`-typed component, so the same drop is owed and the same body cannot
    // emit it. The note names the ROOT the component sits in, because the
    // component itself names no value of its own.
    let source = b101_program(
        r#"
        struct Wrap<type T> { item: T }
        fun set<T>(holder: &mut Wrap<T>, own value: T) { holder.item = value; }
        fun main() {
            mut w = Wrap { item = Guard { label = "first" } };
            set(&mut w, Guard { label = "second" });
        }
        "#,
    );
    assert_fails_spanning(
        &source,
        "set(&mut w, Guard { label = \"second\" })",
        "a resource-typed value is overwritten while it still owns a payload",
    );
    let rejections = r11_rejections(&source);
    assert_eq!(rejections.len(), 1, "one rejection; got: {rejections:#?}");
    let (note_msg, note_range, _) = rejections[0].2.as_ref().expect("a note into the body");
    assert!(
        note_msg.contains("would have to destroy the value it replaces inside `holder` (R2)"),
        "the note names the root place and the rule; got: {note_msg:?}"
    );
    let assignment_at = source.find("holder.item = value").unwrap();
    assert_eq!(
        *note_range,
        assignment_at..assignment_at + "holder.item = value".len(),
        "the note spans the assignment"
    );
}

#[test]
fn b101_a_generic_overwrite_with_no_own_parameter_is_rejected() {
    // The check used to return early unless the body took an `own T`, which was
    // its original scope surviving as a guard. `clear` declares none and owes
    // R2's drop anyway — before this it compiled and leaked the payload without
    // printing anything.
    let source = b101_program(
        r#"
        fun clear<T>(slot: &mut Option<T>) { slot = None; }
        fun main() {
            mut o = Some(Guard { label = "first" });
            clear(&mut o);
        }
        "#,
    );
    assert_fails_spanning(
        &source,
        "clear(&mut o)",
        "a resource-typed value is overwritten while it still owns a payload",
    );
}

#[test]
fn b101_a_generic_scope_end_drop_with_no_own_parameter_is_rejected() {
    // The same guard removal reaches B66's other half: `taken` is a
    // delta-resource local still owning where its scope ends, in a body that
    // takes no `own T` at all. One rule, asked wherever it applies.
    let source = b101_program(
        r#"
        fun stash<T>(slot: &mut Option<T>) { let taken = slot.take(); }
        fun main() {
            mut o = Some(Guard { label = "first" });
            stash(&mut o);
        }
        "#,
    );
    assert_fails_spanning(
        &source,
        "stash(&mut o)",
        "a resource-typed value still owns its payload where its scope ends",
    );
}

#[test]
fn b101_a_concrete_instantiation_of_the_same_body_is_accepted() {
    // The negative that keeps the rule about resources: `T := i32` is not a
    // resource instantiation, nothing is enqueued, and the same body compiles
    // and runs.
    assert_compiles_and_runs(
        &b101_program(
            r#"
        fun set<T>(slot: &mut T, own value: T) { slot = value; }
        fun main() {
            mut n = 1;
            set(&mut n, 2);
            print(n);
        }
        "#,
        ),
        "2\n",
    );
}

#[test]
fn b101_a_concrete_body_with_the_same_write_still_drops() {
    // The other negative, and the reason the rule is R11's rather than R2's: a
    // CONCRETE `&mut Guard` body knows the type, so B94's drop is emitted and
    // the write is correct. Only a shared generic body is asked.
    assert_compiles_and_runs(
        &b101_program(
            r#"
        fun set(slot: &mut Guard, own value: Guard) { slot = value; }
        fun main() {
            mut g = Guard { label = "first" };
            print("before");
            set(&mut g, Guard { label = "second" });
            print("after");
        }
        "#,
        ),
        "before\ndropped first\ndropped second\nafter\n",
    );
}

#[test]
fn b101_a_concrete_resource_written_inside_a_generic_body_is_not_r11s() {
    // Why the question is asked of the DELTA place set and not of concrete
    // resource-ness. `slot.held` is a `Guard` at every instantiation, so the
    // emitted body knows the type and B99's drop fires — this is chunk 3's
    // territory, and re-asking it here would reject a correct program once per
    // instantiation site. Runs, and destroys all three in order.
    assert_compiles_and_runs(
        &b101_program(
            r#"
        [resource] struct Slot { held: Guard }
        fun bump<T>(own value: T, slot: &mut Slot): T {
            slot.held = Guard { label = "fresh" };
            value
        }
        fun main() {
            mut s = Slot { held = Guard { label = "old" } };
            let g = bump(Guard { label = "passed" }, &mut s);
            drop(g);
            print("end");
        }
        "#,
        ),
        "dropped old\ndropped passed\ndropped fresh\nend\n",
    );
}

#[test]
fn b101_a_read_only_generic_view_body_is_accepted() {
    // A `&T` body that never writes owes nothing, so the widened check must not
    // reach it — the predicate is the WRITE, not the loan.
    assert_compiles_and_runs(
        &b101_program(
            r#"
        fun peek<T>(slot: &Option<T>): bool { slot.is_some() }
        fun main() {
            let o = Some(Guard { label = "first" });
            print(peek(&o));
        }
        "#,
        ),
        "true\ndropped first\n",
    );
}

#[test]
fn b101_the_option_surface_still_instantiates_at_a_resource() {
    // The std sweep, as a pin: `Option` is the sanctioned resource container
    // (R10), and its generic surface must stay clean under the widening.
    // `take`, `replace`, `unwrap`, `is_some`/`is_none` and the `drop` sink are
    // every generic a resource can reach in std today.
    assert_compiles_and_runs(
        &b101_program(
            r#"
        fun main() {
            mut slot = Some(Guard { label = "a" });
            print(slot.is_some());
            match slot.take() {
                Some(let g) => drop(g),
                None => {},
            }
            print(slot.is_none());
            mut refilled = Some(Guard { label = "b" });
            match refilled.replace(Guard { label = "c" }) {
                Some(let g) => drop(g),
                None => {},
            }
            drop(refilled.unwrap());
        }
        "#,
        ),
        "true\ndropped a\ntrue\ndropped b\ndropped c\n",
    );
}

#[test]
fn b66_a_body_that_already_failed_the_move_scan_reports_once() {
    // B5 — one diagnostic per root cause. The drop plan assumes an affine-valid
    // body; when the move scan already reported, the leftover ownership is a
    // CONSEQUENCE of that failure, not a second problem. `keep` still owns only
    // because `x` was used twice, which is already the error.
    let source = r#"
        [resource] struct Db { handle: i32 }
        fun use_twice<T>(own x: T): T {
            let keep = x;
            x
        }
        fun sink(own d: Db) {}
        fun main() {
            let db = Db { handle = 1 };
            let out = use_twice(db);
            sink(out);
        }
        "#;
    let rejections = r11_rejections(source);
    assert_eq!(
        rejections.len(),
        1,
        "the double use is the one root cause; got: {rejections:#?}"
    );
    assert!(
        rejections[0].0.contains("used more than once"),
        "and it is the move violation, not the drop-plan consequence; got: {rejections:#?}"
    );
}

// --- B65: a capture of a LOANED subject is a loan, and may not be consumed
// (`proposal/affine-moves.md` §9.1) -------------------------------------------

#[test]
fn b65_the_is_capture_diagnostic_names_the_subject_and_the_by_value_steer() {
    // C2: the diagnostic class carries its span + message pin. The steer is
    // deliberately NOT `LoanConsumed`'s "declare it `own x`" — a capture has no
    // convention to redeclare, so the fix is to consume the SUBJECT. It also
    // offers no copy: vilan has no user-facing copy spelling, and R1 forbids
    // copying a resource at all, so "clone the payload" would name an
    // impossible fix (diagnostics-standard B4).
    assert_fails_spanning_nth(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "ic" });
                if o is Some(let held) {
                    sink(held);
                }
            }
            "#,
        ),
        // Occurrence 0 binds the capture; the diagnostic anchors the CONSUMING
        // use (A1 — the narrowest span that identifies the problem).
        "held",
        1,
        "cannot move the resource `held` out of this pattern: it captures from `o`, \
         which is matched by loan",
    );
}

#[test]
fn b65_the_loaned_match_capture_diagnostic_steers_to_the_by_value_match() {
    // The `match &o` form reaches the same rule through the same subject name:
    // `pattern_subject_name` looks through the `&`, so the steer says `match o`,
    // the spelling that actually fixes it.
    assert_fails_spanning_nth(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "lc" });
                match &o {
                    Some(let held) => sink(held),
                    None => {}
                }
            }
            "#,
        ),
        "held",
        1,
        "match `o` by value to move the payload into the capture, or restructure \
         with `Option` + `take`",
    );
}

#[test]
fn b65_a_loaned_capture_that_is_only_read_stays_legal() {
    // The load-bearing half: B65 rejects CONSUMING a loaned capture, never
    // reading one. `is`-testing and reading the payload through the capture is
    // the idiom `is_some_and` / `inspect` are built on (B63 §8.3), and the
    // subject keeps ownership and drops exactly once at its own scope end.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun peek(r: &Res) {
                print(i"peek {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "read" });
                if o is Some(let r) {
                    print(i"is {r.tag}");
                    peek(&r);
                }
                match &o {
                    Some(let r) => print(i"leg {r.tag}"),
                    None => {}
                }
                print("after");
            }
            "#,
        ),
        "is read\npeek read\nleg read\nafter\ndrop read\n",
    );
}

#[test]
fn b65_the_consuming_match_form_still_moves_its_capture_onward() {
    // The steer's own target must keep working: `match o` by value consumes the
    // subject, so the capture OWNS the payload (B62) and `own`-passing it is a
    // legal move, not a second owner. One `sink`, one `drop`, and no teardown
    // of `o` — this is what B65 steers users toward, so it is pinned beside it.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let o: Option<Res> = Some(Res { tag = "owned" });
                match o {
                    Some(let r) => sink(r),
                    None => {}
                }
                print("after");
            }
            "#,
        ),
        "sink owned\ndrop owned\nafter\n",
    );
}

#[test]
fn b65_a_loaned_destructure_capture_consumed_is_rejected() {
    // The third loan form in §7.2's table, and the twin B62 fixed on the
    // enrollment side: `let (a, b) = &pair` loans, so its captures own nothing.
    // Pinned because a fix aimed only at `match`/`is` would leave it open.
    assert_fails_spanning_nth(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let pair = (Res { tag = "d0" }, 1);
                let (held, n) = &pair;
                sink(held);
            }
            "#,
        ),
        "held",
        1,
        "cannot move the resource `held` out of this pattern: it captures from \
         `pair`, which is matched by loan",
    );
}

#[test]
fn b65_a_consuming_destructure_capture_is_still_movable() {
    // The consuming twin of the above — `let (r, n) = pair` consumes `pair`, so
    // `r` owns and may be moved on. Guards the destructure half against an
    // over-wide fix that treated every destructure capture as a loan.
    assert_compiles_and_runs(
        &b62_program(
            r#"
            fun sink(own r: Res) {
                print(i"sink {r.tag}");
            }
            fun main() {
                let pair = (Res { tag = "d1" }, 1);
                let (r, n) = pair;
                sink(r);
                print("after");
            }
            "#,
        ),
        "sink d1\ndrop d1\nafter\n",
    );
}

#[test]
fn b65_a_loaned_capture_consumed_inside_a_generic_reports_at_the_instantiation() {
    // B65 rides R11's per-instantiation scan unchanged, like every other rule in
    // `scan_move` — the same predicate, the same `MoveScan`, no new plumbing.
    // The report lands at the INSTANTIATION site (A2: user code only), with the
    // note pointing into the generic body.
    //
    // `keep` is what makes the consuming use real: a closure-valued callee loans
    // every argument (`callee_conventions` answers `None`), so only a resolvable
    // `own` callee consumes. `steal` returns `o`, so R11's exactly-once check is
    // satisfied and this is the ONE diagnostic.
    assert_fails_spanning(
        &b62_program(
            r#"
            fun keep<type T>(own v: T): T {
                v
            }
            fun steal<type T>(own o: Option<T>): Option<T> {
                if o is Some(let held) {
                    keep(held);
                }
                o
            }
            fun main() {
                let kept = steal(Some(Res { tag = "gi" }));
            }
            "#,
        ),
        "steal(Some(Res { tag = \"gi\" }))",
        "a capture of a loaned resource-typed subject is moved out",
    );
}

// --- B57: method-resolution precedence (proposal/method-resolution.md) -------

/// The rule itself: an inherent member outranks a trait's, whatever order the
/// impl blocks are written in. The TRAIT block comes first here, so the old
/// first-registration-wins scan answered `TRAIT`.
#[test]
fn b57_an_inherent_method_outranks_a_trait_method() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait Iter<T> { fun pick(self): str; }
        impl Bag with Iter<i32> { fun pick(self): str { "TRAIT" } }
        impl Bag { fun pick(self): str { "INHERENT" } }
        fun main() { print(Bag { x = 1 }.pick()); }
        "#,
        "INHERENT\n",
    );
}

/// …and the same answer with the blocks swapped. Precedence is a property of
/// the program, not of where its text happens to sit (§3(c)'s whole argument
/// against blessing declaration order).
#[test]
fn b57_inherent_precedence_does_not_depend_on_impl_order() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait Iter<T> { fun pick(self): str; }
        impl Bag { fun pick(self): str { "INHERENT" } }
        impl Bag with Iter<i32> { fun pick(self): str { "TRAIT" } }
        fun main() { print(Bag { x = 1 }.pick()); }
        "#,
        "INHERENT\n",
    );
}

/// A trait member with no inherent competitor still resolves — the tiering
/// ranks, it does not hide.
#[test]
fn b57_a_trait_method_still_resolves_without_an_inherent_one() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait Iter<T> { fun pick(self): str; }
        impl Bag with Iter<i32> { fun pick(self): str { "TRAIT" } }
        fun main() { print(Bag { x = 1 }.pick()); }
        "#,
        "TRAIT\n",
    );
}

/// The precedence carries through a generic subject: `impl Bag<type T>`'s own
/// method wins over the trait impl for the same subject, and the body still
/// monomorphizes against the receiver.
#[test]
fn b57_inherent_precedence_holds_for_a_generic_subject() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag<T> { x: T }
        trait Iter<T> { fun pick(self): T; }
        impl Bag<type T> with Iter<T> { fun pick(self): T { print("TRAIT"); self.x } }
        impl Bag<type T> { fun pick(self): T { print("INHERENT"); self.x } }
        fun main() { print(Bag { x = 7 }.pick()); }
        "#,
        "INHERENT\n7\n",
    );
}

/// Two inherent declarations of one name for one subject: a definition-site
/// error, anchored at the SECOND, with a note at the first (§4). This is the
/// shape the survey found live in the corpus (`vilan/test/gap-b.vl`'s dead
/// `unzip`, shadowed by std's).
#[test]
fn b57_two_inherent_declarations_of_one_name_are_an_error() {
    assert_fails_spanning_nth(
        r#"
        struct Bag { x: i32 }
        impl Bag { fun pick(self): str { "one" } }
        impl Bag { fun pick(self): str { "two" } }
        fun main() { let bag = Bag { x = 1 }; }
        "#,
        // The SECOND declaration's name is the anchor (A1/A3).
        "pick",
        1,
        "is already defined for 'Bag'",
    );
}

/// …and the note points at the first declaration, so "already defined" says
/// where (C3).
#[test]
fn b57_the_duplicate_inherent_error_notes_the_first_declaration() {
    assert_fails_noting(
        r#"
        struct Bag { x: i32 }
        impl Bag { fun first_here(self): str { "one" } }
        impl Bag { fun first_here(self): str { "two" } }
        fun main() { let bag = Bag { x = 1 }; }
        "#,
        "is already defined for 'Bag'",
        "first_here",
        "is already defined here",
    );
}

/// The duplicate rule is about the type's OWN members, so a `with`-clause block
/// declaring a name its traits do not declare is inherent too — and collides
/// with a plain inherent block's same name.
#[test]
fn b57_an_extra_method_in_a_trait_impl_block_counts_as_inherent() {
    assert_fails_spanning_nth(
        r#"
        struct Bag { x: i32 }
        trait Iter<T> { fun step(self): str; }
        impl Bag with Iter<i32> {
            fun step(self): str { "step" }
            fun extra(self): str { "in the with-block" }
        }
        impl Bag { fun extra(self): str { "inherent" } }
        fun main() { let bag = Bag { x = 1 }; }
        "#,
        "extra",
        1,
        "is already defined for 'Bag'",
    );
}

/// Two impls of DIFFERENT subjects sharing a method name are not duplicates —
/// the rule is per subject, not per name.
#[test]
fn b57_the_same_method_name_on_two_types_is_not_a_duplicate() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        struct Box { y: i32 }
        impl Bag { fun pick(self): str { "bag" } }
        impl Box { fun pick(self): str { "box" } }
        fun main() { print(Bag { x = 1 }.pick()); print(Box { y = 2 }.pick()); }
        "#,
        "bag\nbox\n",
    );
}

/// Two traits providing one name, with no inherent member above them: an
/// ambiguity error that names both homes and both disambiguating spellings,
/// built from the call's own receiver (§4).
#[test]
fn b57_two_traits_providing_one_name_are_ambiguous() {
    assert_fails_spanning_nth(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun pick(self): str; }
        trait B { fun pick(self): str; }
        impl Bag with A { fun pick(self): str { "A" } }
        impl Bag with B { fun pick(self): str { "B" } }
        fun main() { let bag = Bag { x = 1 }; print(bag.pick()); }
        "#,
        "pick",
        4,
        "'pick' is ambiguous on 'Bag': both 'A' and 'B' provide it; \
         call 'A::pick(bag)' or 'B::pick(bag)' to pick one",
    );
}

/// The same rule one tier down: two traits whose DEFAULTS share a name are as
/// ambiguous as two that declare it (§3, S2's third scan).
#[test]
fn b57_two_inherited_defaults_of_one_name_are_ambiguous() {
    assert_fails_spanning_nth(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun tag(self): str; fun pick(self): str { "from-A" } }
        trait B { fun mark(self): str; fun pick(self): str { "from-B" } }
        impl Bag with A { fun tag(self): str { "t" } }
        impl Bag with B { fun mark(self): str { "m" } }
        fun main() { let bag = Bag { x = 1 }; print(bag.pick()); }
        "#,
        "pick",
        2,
        "'pick' is ambiguous on 'Bag': both 'A' and 'B' provide it",
    );
}

/// A supertrait offering a member through two routes is ONE candidate, not an
/// ambiguity: `Ord with Eq` must not double-count `eq`.
#[test]
fn b57_a_supertrait_reached_twice_is_not_ambiguous() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait Base { fun tag(self): str { "base" } }
        trait Left with Base { fun l(self): str; }
        trait Right with Base { fun r(self): str; }
        impl Bag with Left { fun l(self): str { "l" } }
        impl Bag with Right { fun r(self): str { "r" } }
        fun main() { print(Bag { x = 1 }.tag()); }
        "#,
        "base\n",
    );
}

/// And the third scan: a `T: A + B` bound list whose two arms both supply the
/// name — the same disease in a third location (§8(e)), now the same error.
#[test]
fn b57_a_bound_list_supplying_one_name_twice_is_ambiguous() {
    assert_fails_spanning_nth(
        r#"
        import std::io::print;
        trait A { fun pick(self): str; }
        trait B { fun pick(self): str; }
        fun through<T: A + B>(value: T): str { value.pick() }
        struct Bag { x: i32 }
        impl Bag with A { fun pick(self): str { "A" } }
        impl Bag with B { fun pick(self): str { "B" } }
        fun main() { print(through(Bag { x = 1 })); }
        "#,
        "pick",
        2,
        "'pick' is ambiguous on 'T': both 'A' and 'B' provide it; \
         call 'A::pick(value)' or 'B::pick(value)' to pick one",
    );
}

/// A bound list whose arms reach the SAME declaration (`T: Sub + Super`) is one
/// candidate, not an ambiguity.
#[test]
fn b57_a_bound_list_reaching_one_declaration_twice_is_not_ambiguous() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait Base { fun tag(self): str; }
        trait Extra with Base { fun more(self): str; }
        fun show<T: Base + Extra>(value: T): str { value.tag() }
        struct Bag { x: i32 }
        impl Bag with Extra { fun tag(self): str { "t" } fun more(self): str { "m" } }
        fun main() { print(show(Bag { x = 1 })); }
        "#,
        "t\n",
    );
}

/// The disambiguator, on an AMBIGUOUS receiver: naming the trait picks that
/// trait's version, and the two spellings give different answers.
#[test]
fn b57_trait_qualified_calls_disambiguate_two_traits() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun pick(self): str; }
        trait B { fun pick(self): str; }
        impl Bag with A { fun pick(self): str { "A" } }
        impl Bag with B { fun pick(self): str { "B" } }
        fun main() { let bag = Bag { x = 1 }; print(A::pick(bag)); print(B::pick(bag)); }
        "#,
        "A\nB\n",
    );
}

/// The disambiguator, on an INHERENT-SHADOWED receiver: the trait's version is
/// reachable even though the inherent one outranks it at `bag.pick()`. Without
/// this the trait member would be unreachable, not merely outranked.
#[test]
fn b57_a_trait_qualified_call_reaches_past_an_inherent_method() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait Iter<T> { fun pick(self): str; }
        impl Bag with Iter<i32> { fun pick(self): str { "TRAIT" } }
        impl Bag { fun pick(self): str { "INHERENT" } }
        fun main() {
            let bag = Bag { x = 1 };
            print(bag.pick());
            print(Iter::pick(bag));
            print(Bag::pick(bag));
        }
        "#,
        "INHERENT\nTRAIT\nINHERENT\n",
    );
}

/// `ConcreteType::member(receiver)` means the type's OWN member or nothing
/// (§3.1(2)): it must not fall through to a trait's, which would leave a second
/// unreformed door into the ambiguity the rule closes.
#[test]
fn b57_a_type_qualified_call_does_not_fall_through_to_a_trait() {
    assert_fails_spanning(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun pick(self): str; }
        impl Bag with A { fun pick(self): str { "A" } }
        fun main() { print(Bag::pick(Bag { x = 1 })); }
        "#,
        "Bag::pick",
        "'pick' is not an inherent member of 'Bag': 'A' provides it; \
         call 'A::pick(..)' instead",
    );
    // The steered spelling, compiled and run: the claim the message makes is
    // the program that follows it.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun pick(self): str; }
        impl Bag with A { fun pick(self): str { "A" } }
        fun main() { print(A::pick(Bag { x = 1 })); }
        "#,
        "A\n",
    );
}

/// Audit run 7 (F5): the same refusal on an impl that takes the trait's DEFAULT
/// BODY. `method_member_candidates` scans what an impl DECLARES, so an impl
/// whose body is empty contributed no candidate and the steer fell silent —
/// the author got a bare "cannot find 'pick' in Bag" on the one shape where the
/// fix the steer names is exactly the same one. A default body is provision.
#[test]
fn b57_a_type_qualified_call_steers_when_the_provision_is_a_default_body() {
    assert_fails_spanning(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun tag(self): str; fun pick(self): str { "A" } }
        impl Bag with A { fun tag(self): str { "t" } }
        fun main() { print(Bag::pick(Bag { x = 1 })); }
        "#,
        "Bag::pick",
        "'pick' is not an inherent member of 'Bag': 'A' provides it; \
         call 'A::pick(..)' instead",
    );
    // And the spelling it blesses compiles and runs — B162's ruling that
    // `Trait::func` IS the default body, reached through the steer.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun tag(self): str; fun pick(self): str { "A" } }
        impl Bag with A { fun tag(self): str { "t" } }
        fun main() { print(A::pick(Bag { x = 1 })); }
        "#,
        "A\n",
    );
}

#[test]
fn b57_a_default_bodied_provision_names_every_providing_trait() {
    // Two traits, both providing by default body, neither declared in its impl:
    // the steer names both, the way it always did for declared provision.
    assert_fails_with(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun tag(self): str; fun pick(self): str { "from-A" } }
        trait B { fun mark(self): str; fun pick(self): str { "from-B" } }
        impl Bag with A { fun tag(self): str { "t" } }
        impl Bag with B { fun mark(self): str { "m" } }
        fun main() { print(Bag::pick(Bag { x = 1 })); }
        "#,
        "'pick' is not an inherent member of 'Bag': 'A' and 'B' provide it; \
         call 'A::pick(..)' or 'B::pick(..)' instead",
    );
}

#[test]
fn b57_a_trait_only_default_body_keeps_its_own_steer() {
    // The exclusion the new provision has to respect: a `[trait_only]` member
    // is not reached by `Trait::member(receiver)` either, so pointing at that
    // spelling would be the very defect F5 is about. Its own steer — reach it
    // through a bound — still stands.
    assert_fails_with(
        r#"
        import std::io::print;
        trait A { fun tag(self): str; [trait_only] fun pick(self): str { "from-A" } }
        struct Bag { x: i32 }
        impl Bag with A { fun tag(self): str { "t" } }
        fun main() { print(Bag::pick(Bag { x = 1 })); }
        "#,
        "it is `[trait_only]` on trait `A`",
    );
}

/// The disambiguator against an INHERITED DEFAULT: the impl declares nothing,
/// so the call re-dispatches on the named trait's surface — which is what keeps
/// two same-named defaults distinguishable.
#[test]
fn b57_a_trait_qualified_call_picks_between_inherited_defaults() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun tag(self): str; fun pick(self): str { "from-A" } }
        trait B { fun mark(self): str; fun pick(self): str { "from-B" } }
        impl Bag with A { fun tag(self): str { "t" } }
        impl Bag with B { fun mark(self): str { "m" } }
        fun main() { let bag = Bag { x = 1 }; print(A::pick(bag)); print(B::pick(bag)); }
        "#,
        "from-A\nfrom-B\n",
    );
}

/// The disambiguator on a GENERIC receiver: inside `fun f<T: A>` there is no
/// implementation to point at until the call monomorphizes, so it rides the
/// bound-dispatch channel — and still reaches the named trait's version.
#[test]
fn b57_a_trait_qualified_call_works_on_a_generic_receiver() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun pick(self): str; }
        trait B { fun pick(self): str; }
        impl Bag with A { fun pick(self): str { "A" } }
        impl Bag with B { fun pick(self): str { "B" } }
        fun left<T: A>(value: T): str { A::pick(value) }
        fun right<T: B>(value: T): str { B::pick(value) }
        fun main() { print(left(Bag { x = 1 })); print(right(Bag { x = 1 })); }
        "#,
        "A\nB\n",
    );
}

/// A trait-qualified call with arguments, nested inside another call and
/// chained off the result — the multi-parameter / nested / chained edge forms.
#[test]
fn b57_a_trait_qualified_call_takes_arguments_and_chains() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        trait A { fun join(self, left: str, right: str): str; }
        impl Bag with A { fun join(self, left: str, right: str): str { left + right } }
        impl Bag { fun join(self, left: str, right: str): str { "inherent" } }
        impl str { fun shout(self): str { self + "!" } }
        fun main() {
            let bag = Bag { x = 1 };
            print(A::join(bag, "a", "b").shout());
            print(A::join(bag, A::join(bag, "n", "e"), "sted"));
        }
        "#,
        "ab!\nnested\n",
    );
}

/// Naming a trait the receiver does not implement is an error that says so,
/// rather than resolving to the trait's abstract declaration and emitting an
/// empty function.
#[test]
fn b57_a_trait_qualified_call_rejects_an_unimplementing_receiver() {
    assert_fails_spanning(
        r#"
        import std::io::print;
        struct Bag { x: i32 }
        struct Box { y: i32 }
        trait A { fun pick(self): str; }
        impl Bag with A { fun pick(self): str { "A" } }
        fun main() { print(A::pick(Box { y = 2 })); }
        "#,
        "Box { y = 2 }",
        "does not implement 'A'",
    );
}

// --- B72 → B4 §12.2: a bare trait is refused at the DECLARATION
// --- (method-resolution.md §10, trait-objects.md §11–§12) -------------------
//
// `fun show(v: A)` called with a `Bag` that implements `A` failed with
// "Expected A, but got Bag instead" — which reads as though the impl were
// missing. It is not. A trait is a BOUND, not a type (`spec/types.md` §5.5,
// §5.11) and vilan has no trait objects, so the parameter can never accept a
// concrete value and the declaration is what has to change.
//
// B72 said so at the CALL, because a call was the one position that reconciled
// PARAMETER-FIRST and so the one position that ever asked
// `reconcile_type(Trait, Concrete)` — the direction with no arm. Every other
// position reconciled value-first, landed on the `(Struct|Enum, Trait)` arm and
// ACCEPTED: four of six positions took a bare trait silently, and those four
// acceptances were pinned below as the standing inconsistency they were, filed
// as B4's to settle.
//
// B4 settled it (`proposal/trait-objects.md`, trait objects DECLINED
// 2026-08-07; §11–§12 ship instead). The steer moved from the call to the
// DECLARATION, which is where the fix goes and where it fires whether or not
// anyone ever calls the thing — so the four acceptance pins are inverted here,
// which is the arc closing rather than a regression, and the steer's own pins
// now read at the declaration. What survives verbatim is the register: name the
// rule, then name the declaration that works.
//
// SUPERSEDED IN PART BY B186. The PARAMETER position, which is the position
// B72 was filed on, now takes the trait name and means `<T: A>` — the steer's
// own recommendation, made the spelling. What B72 established survives whole
// where it still applies: the rule is a DECLARATION-site one (it fires with no
// call in sight), it is one rule rather than a per-position message, and the
// steer has to name a program that compiles. The pins below carry that to the
// positions that still refuse, and the parameter's own acceptance is pinned in
// `traits.rs`'s B186 section.

#[test]
fn b186_a_bare_trait_parameter_is_the_generic_the_steer_asked_for() {
    // SUPERSEDED BY B186 (was `b72_a_bare_trait_parameter_steers_to_a_bound_generic`).
    // The filed shape, and now a running program: the declaration B72 refused
    // and steered to is what the declaration MEANS.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun show(v: A): str { v.name() }
        fun main() { print(show(Bag { n = 1 })); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b72_the_bare_trait_steer_names_the_position_that_works() {
    // The actionable half — without it the message diagnoses without directing.
    // Read at a NESTED return (B460 made the bare return a reading), and the
    // steer names all three spellings: the parameter (B186), `dyn A` for a
    // field or any other value position (A124 R3), and the written generic.
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun make(): Option<A> { Some(Bag { n = 1 }) }
        fun main() { }
        "#,
        "Write `fun f(x: A)` for a parameter, `dyn A` for a field or any other position \
         that holds a value",
    );
    // An ATTRIBUTED declaration takes the SAME steer. It used to lose the field
    // clause and gain a sentence, because B184's hidden parameter could not be
    // spelled by a generator; `dyn A` is a written type, so the carve-out is
    // gone and the ordinary steer is the whole answer (A124 R3).
    let attributed = r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        [derive(Wire)]
        struct Holder { v: A }
        fun main() { print(1); }
        main();
        "#;
    assert_fails_with(attributed, "`dyn A` for a field");
    assert_fails_without(attributed, "not on a declaration carrying an attribute");
}

#[test]
fn b72_the_bare_trait_refusal_notes_the_trait_declaration() {
    // B72 anchored at the call and needed a note to reach the parameter that
    // had to change. The refusal anchors at the annotation, so the note points
    // at the other thing the reader may not be able to see — the trait — and
    // carries its own source, so it renders when the trait lives in another
    // module (the B72 mechanism, pointed one hop further out).
    assert_fails_noting(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun subject(): Option<A> { Some(Bag { n = 1 }) }
        fun main() { }
        "#,
        "'A' is a trait, not a type",
        "A",
        "is declared here, as a trait",
    );
}

#[test]
fn b186_a_bare_trait_parameter_on_a_static_is_the_generic_too() {
    // SUPERSEDED BY B186 (was `b72_a_bare_trait_parameter_on_a_static_steers_too`).
    // The second surface B72 had to reach separately — an associated function
    // called as `Type::member(..)` — needs no separate reach now, in the other
    // direction: both are the same written parameter, and both are the implicit
    // generic.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        struct Holder { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        impl Holder { fun make(v: A): str { v.name() } }
        fun main() { print(Holder::make(Bag { n = 1 })); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b72_the_refusal_does_not_wait_for_an_argument() {
    // B72's steer was conditional on the argument implementing the trait: at a
    // call, a non-implementing value made the missing impl the likelier
    // mistake, so the plain mismatch stayed the better report. A definition-site
    // rule has no such branch and needs none — a trait in a value position is
    // wrong on its own terms, before any value exists. That is what makes it
    // one rule rather than a message.
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        struct Other { m: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun show(): Option<A> { Some(Other { m = 1 }) }
        fun main() { let s = show(); }
        "#,
        "'A' is a trait, not a type",
    );
}

#[test]
fn b72_an_unused_bare_trait_declaration_is_still_refused() {
    // The half a use-site steer structurally could not reach: a declaration
    // nobody uses. B72 was silent here; the rule is not. Read at a RETURN since
    // B184 — the field this was written on is the hidden parameter now, and the
    // return is the value position with no binding source to ground one from.
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun make(): Option<A> { Some(Bag { n = 1 }) }
        fun main() { }
        "#,
        "'A' is a trait, not a type",
    );
}

#[test]
fn b72_the_bound_generic_form_is_what_works() {
    // The steer has to point at something that compiles AND runs — otherwise it
    // is advice, not a fix. This is the program the message asks for.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun show<T: A>(v: T): str { v.name() }
        fun main() { print(show(Bag { n = 1 })); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b72_a_generic_parameter_is_untouched_by_the_steer() {
    // The steer must not reach a GENERIC parameter whose constraint resolves to
    // a trait — `Type::Generic(c)` where `c` is the bound's type id is the
    // normal, working case, and it is one arm away in `reconcile_type`.
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        struct Other { m: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun show<T: A>(v: T): str { v.name() }
        fun main() { let s = show(Other { m = 1 }); }
        "#,
        "does not implement trait 'A'",
    );
}

// The four positions that used to ACCEPT a bare trait, inverted. Each
// reconciled value-first and landed on `reconcile_type`'s `(Struct|Enum, Trait)`
// arm, which returns the CONCRETE side — so the trait was absorbed at the check
// and then reasserted by the annotation, which is how a value ended up carrying
// a type it had no implementation for. They are refused at the annotation now,
// by one rule rather than four checks (`trait-objects.md` §11's table). std's
// own dependency on the return case — `iterator.vl`'s
// `fun iter(self): Iterator<T>` — was answered first, by spelling those five
// declarations `Self`, which is what they always meant (§1.5).

#[test]
fn b161_a_trait_let_annotation_is_a_checked_constraint_not_a_refusal() {
    // SUPERSEDED BY B161 (was `b72_a_bare_trait_let_annotation_is_refused`).
    // The refusal is NARROWED at this one position, not repealed: a trait in a
    // `let` annotation is a CONSTRAINT on the binding's inferred type. `x` is
    // a `Bag`, the annotation only checks `Bag` implements `A`, and the four
    // §12.2 holes stay shut because nothing was widened — see the three
    // still-refused positions below, and `traits.rs` for the rule's own pins.
    assert_compiles(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun main() { let x: A = Bag { n = 1 }; }
        "#,
    );
    // A type that does NOT implement it is still refused — by the constraint,
    // naming the missing impl rather than the annotation's spelling.
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        struct Other { m: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun main() { let x: A = Other { m = 1 }; }
        "#,
        "does not implement trait 'A'",
    );
}

#[test]
fn b161_a_trait_annotated_binding_dispatches_on_its_own_type() {
    // SUPERSEDED BY B161 (was `b72_a_bare_trait_value_still_cannot_be_used`).
    // There is no bare-trait VALUE here to be unusable: the binding's type is
    // `Bag`, so the call is `Bag`'s own — statically, with no dispatch at all.
    // `MethodLookup::BareTraitValue` still guards every position where a value
    // really does carry a trait type; this position no longer produces one.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun main() { let x: A = Bag { n = 1 }; print(x.name()); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b186_a_bare_trait_method_parameter_is_the_generic_too() {
    // SUPERSEDED BY B186 (was `b72_a_bare_trait_method_parameter_is_refused`).
    // A METHOD's bare-trait parameter reconciled value-first, so it accepted
    // where the free function refused — an asymmetry B72 closed by refusing
    // both. Both are written parameters and the rule is still on the writing;
    // what the writing MEANS is now the implicit generic, on both.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        struct Holder { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        impl Holder { fun take(self, v: A): str { v.name() } }
        fun main() { let h = Holder { n = 0 }; print(h.take(Bag { n = 1 })); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b72_a_bare_trait_return_is_the_callees_one_type() {
    // The position std itself used, refused since B72 (B253 kept it refused).
    // B460 (RULED 2026-09-29, door (i)) reverses that for a free fun: the
    // callee picks ONE concrete type — the body's — and the caller sees it.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun make(): A { Bag { n = 1 } }
        fun main() { let v = make(); print(v.name()); }
        "#,
        "bag\n",
    );
}

#[test]
fn b184_a_bare_trait_field_is_refused_and_the_dyn_it_steers_to_runs() {
    // WITHDRAWN AT THIS POSITION by A124 R3 (2026-09-22), **breaking**: the
    // fifth position — the one §2.2's resource leak rode in on — read as B184's
    // hidden type parameter for two orders and now takes the OBJECT. The steer
    // names it, and the steered program is the second half of the pin, because
    // advice that does not compile is not advice. The leak stays shut either
    // way (`b184_a_trait_typed_field_cannot_swallow_a_resources_destructor_either`).
    assert_fails_with(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        struct Holder { item: A }
        fun main() { let h = Holder { item = Bag { n = 1 } }; print(h.item.name()); }
        main();
        "#,
        "`dyn A` for a field",
    );
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        struct Holder { item: dyn A }
        fun main() { let h = Holder { item = Bag { n = 1 } }; print(h.item.name()); }
        main();
        "#,
        "bag\n",
    );
    // The NESTED spelling at a field is not the sugar and stays refused: the
    // inner type id was never an annotation id (B161's rule, B186's rule).
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        struct Holder { item: List<A> }
        fun main() { let h = Holder { item = [] }; }
        "#,
        "'A' is a trait, not a type",
    );
}

#[test]
fn b72_a_bare_trait_generic_argument_is_refused() {
    // §2.3: `List<A>` type-checked, and then narrowed to `List<Bag>` at the
    // first element because the `(Struct|Enum, Trait)` arm returns the concrete
    // side — so a genuinely heterogeneous list built by `push` compiled and ran.
    // B461 (2026-09-29) reads the nested trait as an EXISTENTIAL: ONE type that
    // implements `A`, grounded by what the list holds — so a homogeneous list
    // compiles, and the heterogeneous one §2.3 was about is refused at the
    // second type (the steer names `dyn A`).
    assert_compiles(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun main() { mut xs: List<A> = []; xs.push(Bag { n = 1 }); }
        "#,
    );
    assert_fails(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        struct Box2 { n: i32 }
        impl Box2 with A { fun name(self): str { "box" } }
        fun main() { mut xs: List<A> = []; xs.push(Bag { n = 1 }); xs.push(Box2 { n = 2 }); }
        "#,
    );
}

// The three routes to B55's internal error (§2.1). The B4 amendment recorded
// one; the paper's P7 found three, byte-identical, and they are exactly the
// accepting positions of the table above meeting a bounded generic. Each used
// to abort the build from the TRANSFORMER with "please report this program",
// with the caret on the trait's own `fun show(self): str;` — inside std, for a
// std trait — while the message said "at this call". Each is an ordinary
// declaration error now, at the annotation the author wrote.

#[test]
fn b161_the_internal_error_route_through_a_binding_is_now_an_ordinary_program() {
    // SUPERSEDED BY B161 (was
    // `b4_the_internal_error_route_through_a_binding_is_a_clean_refusal`).
    // B55's internal error came from a value CARRYING a trait type into a
    // bounded generic, where monomorphization had no concrete type to reach.
    // B161 removes the carrier rather than the call: `x` is a `Bag`, so the
    // bounded call has exactly the concrete type it always needed. The two
    // sibling routes — a field and a return — still refuse, because those
    // positions still need a real type.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun use_it<T: A>(v: T): str { v.name() }
        fun main() { let x: A = Bag { n = 1 }; print(use_it(x)); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b184_the_internal_error_route_through_a_field_is_now_an_ordinary_program() {
    // B55's internal error came from a value CARRYING a trait type into a
    // bounded generic, where monomorphization had no concrete type to reach.
    // B184 removed the carrier by making the field a hidden parameter; A124 R3
    // withdrew that and the OBJECT removes it the other way — `h.item` is a
    // `dyn A`, which satisfies `T: A` and dispatches through its own table, so
    // `use_it` has something to emit at every instantiation. Either way the
    // guard is unreachable, which is what this pins.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        struct Holder { item: dyn A }
        fun use_it<T: A>(v: T): str { v.name() }
        fun main() { let h = Holder { item = Bag { n = 1 } }; print(use_it(h.item)); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b4_the_internal_error_route_through_a_return_is_a_clean_refusal() {
    assert_fails_with(
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun make(): Option<A> { Some(Bag { n = 1 }) }
        fun use_it<T: A>(v: T): str { v.name() }
        fun main() { let s = use_it(make().unwrap()); }
        "#,
        "'A' is a trait, not a type",
    );
}

#[test]
fn b4_no_route_to_the_internal_error_survives() {
    // The half that makes the ones above a closure rather than separate fixes:
    // whatever else the programs report, none of them reaches the transformer's
    // B55 guard. "internal:" in a diagnostic is the string that must not
    // appear, because it is the one that asks the user to file a bug for their
    // own mistake.
    //
    // The BINDING route left this list with B161 and the FIELD route with B184 —
    // both are clean, running programs now, not diagnostics (see
    // `b161_the_internal_error_route_through_a_binding_is_now_an_ordinary_program`
    // and `b184_the_internal_error_route_through_a_field_is_now_an_ordinary_program`),
    // and a program that compiles reaches no guard at all. The RETURN is the
    // route that is left, plus the nested spelling that never was a reading.
    for source in [
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        struct Holder { item: List<A> }
        fun use_it<T: A>(v: T): str { v.name() }
        fun main() { let h = Holder { item = [] }; let s = use_it(h.item); }
        "#,
        r#"
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun make(): Option<A> { Some(Bag { n = 1 }) }
        fun use_it<T: A>(v: T): str { v.name() }
        fun main() { let s = use_it(make().unwrap()); }
        "#,
    ] {
        let diagnostics = compile(source).expect_err("expected a compile error");
        assert!(
            !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.contains("internal:")),
            "an internal error survived: {diagnostics:#?}"
        );
    }
}

// The positions where a trait is the LEGITIMATE spelling, pinned so the
// tightening cannot creep into them. Each is a place the trait names a bound or
// a namespace rather than a value's type, and each is load-bearing today.

#[test]
fn b4_a_trait_stays_legal_as_a_generic_bound() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun show<T: A>(v: T): str { v.name() }
        fun main() { print(show(Bag { n = 1 })); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b4_a_trait_stays_legal_as_a_supertrait() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        trait B with A { fun louder(self): str { self.name() } }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        impl Bag with B { }
        fun main() { print(Bag { n = 1 }.louder()); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b4_a_trait_stays_legal_as_an_impl_subject() {
    // std's own `impl Iterator<type T> with Iterable<T>` shape — a blanket impl
    // over a bound, where the subject IS a trait. The `Iterable` surface has to
    // keep compiling exactly as it did.
    assert_compiles(
        r#"
        import std::option::Option::{ self, Some, None };
        trait Walk<T> { fun step(self): Option<T>; }
        trait AsWalk<T> { fun as_walk(self): Self; }
        impl Walk<type T> with AsWalk<T> { fun as_walk(self): Self { self } }
        fun main() {}
        "#,
    );
}

#[test]
fn b4_a_trait_stays_legal_as_a_qualified_call_head() {
    // B57's trait-qualified call and B83's trait-provided static both write the
    // trait's name at the head of a path. A path head selects a namespace; it
    // is not a value position.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait A { fun name(self): str; }
        struct Bag { n: i32 }
        impl Bag with A { fun name(self): str { "bag" } }
        fun main() { print(A::name(Bag { n = 1 })); }
        main();
        "#,
        "bag\n",
    );
}

#[test]
fn b4_a_self_defaulted_parameter_stays_legal() {
    // `trait Add<B = Self>` makes the NAME `B` resolve to the very same
    // `Type::Trait` that `Self` does — std's operator traits are all written
    // this way. The refusal keys on the entity the name resolves to, not on the
    // type it produces, so a generic parameter is never mistaken for the trait.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait Combine<B = Self> { fun combine(self, other: B): str; }
        struct Bag { n: i32 }
        impl Bag with Combine { fun combine(self, other: Bag): str { "combined" } }
        fun main() { print(Bag { n = 1 }.combine(Bag { n = 2 })); }
        main();
        "#,
        "combined\n",
    );
}

// --- B98 (B4 §2.4): two impls of one trait for one subject ------------------
//
// `trait-objects.md` §2.4 (probe P11) found the gap between two shipped checks:
// B57 hard-errors on duplicate INHERENT members and on a trait-vs-trait
// ambiguity, and B74 closed duplicate statics, but the same trait implemented
// twice for the same type fell between them and resolved by DECLARATION ORDER.
// The second impl was emitted nowhere and was silently dead, at a direct call
// and through a bounded generic alike, and which one died depended on the order
// the modules happened to load in.
//
// Both of those checks exempt a trait-provided NAME on purpose, so that two
// impls of one trait stay legal — `method-resolution.md` §9(6)'s platform twins
// and the std `Into` blanket. B98 is the rule that owns the other side of that
// exemption: the members stay exempt, the impl PAIR does not.
//
// The pair key is `(trait, trait arguments, subject)`, compared for SAMENESS
// rather than compatibility: a generic position matches only another generic
// position bound the same way. That is what keeps the three carve-outs below
// working, each by the rule rather than by exemption.

#[test]
fn b98_duplicate_trait_impls_are_refused_at_both_call_paths() {
    // P11, exactly — the program whose two calls both used to print `first`.
    assert_fails_with(
        r#"
        import std::io::print;
        trait Show { fun show(self): str; }
        struct Bag { n: i32 }
        impl Bag with Show { fun show(self): str { "first" } }
        impl Bag with Show { fun show(self): str { "second" } }
        fun via<T: Show>(v: T): str { v.show() }
        fun main() { let b = Bag { n = 1 }; print(b.show()); print(via(b)); }
        main();
        "#,
        "is already implemented for 'Bag'",
    );
}

#[test]
fn b4_two_impls_of_one_trait_for_one_type_are_an_error() {
    // The end state §2.4 asked for, in B57/B74's register: a definition-site
    // error at the second impl, noting the first.
    assert_fails_with(
        r#"
        trait Show { fun show(self): str; }
        struct Bag { n: i32 }
        impl Bag with Show { fun show(self): str { "first" } }
        impl Bag with Show { fun show(self): str { "second" } }
        fun main() { let b = Bag { n = 1 }; }
        "#,
        "is already implemented for 'Bag'",
    );
}

#[test]
fn b98_a_duplicate_of_a_std_impl_names_the_module_it_came_from() {
    // The gap-b shape one family over (`method-resolution.md` §2.1): a user file
    // re-declaring an impl std already has. The report is B57's cross-file one —
    // the note renders std's own line, and the one-line form says which module.
    assert_fails_with(
        r#"
        import std::option::Option;
        import std::operators::Lift;
        impl Option<type T> with Lift {}
        fun main() { }
        "#,
        "is already implemented for 'Option<T>' by module 'option'",
    );
}

#[test]
fn b98_one_with_clause_naming_a_trait_twice_is_the_same_pair() {
    // `impl Bag with Show + Show` — a pair inside one clause. B84's block rule
    // cannot see it (it reads declared MEMBERS, and there is one `show`), and it
    // is a duplicate by exactly the same argument as two blocks.
    assert_fails_with(
        r#"
        trait Show { fun show(self): str; }
        struct Bag { n: i32 }
        impl Bag with Show + Show { fun show(self): str { "x" } }
        fun main() { }
        "#,
        "is already implemented for 'Bag'",
    );
}

#[test]
fn b98_a_trait_subject_gets_the_same_rule() {
    // The subject may itself BE a trait — std's blanket-over-a-bound shape
    // (`impl Iterator<type T> with Iterable<T>`), so the `Trait` arm of the
    // sameness walk carries real weight.
    assert_fails_with(
        r#"
        trait Walk { fun step(self): i32; }
        trait Marker { fun mark(self): i32; }
        impl Walk with Marker { fun mark(self): i32 { 1 } }
        impl Walk with Marker { fun mark(self): i32 { 2 } }
        fun main() { }
        "#,
        "is already implemented for 'Walk'",
    );
}

#[test]
fn b98_two_generic_impls_differing_only_in_binder_name_are_one_impl() {
    // `impl Pair<type T>` and `impl Pair<type U>` are the same impl written
    // twice, and the second is dead exactly as P11's is. The subject TYPE IDS
    // differ here even though the types are equal — types are not interned — so
    // the rule cannot be identity on the id.
    assert_fails_with(
        r#"
        trait Show { fun show(self): str; }
        struct Pair<T> { value: T }
        impl Pair<type T> with Show { fun show(self): str { "a" } }
        impl Pair<type U> with Show { fun show(self): str { "b" } }
        fun main() { }
        "#,
        "is already implemented for",
    );
}

#[test]
fn b98_an_elided_self_default_does_not_disguise_a_duplicate() {
    // `trait Combine<B = Self>`: the `with` clause records the arguments it
    // WROTE, so `with Combine` records none and `with Combine<Bag>` records one.
    // They are the same instantiation, and the rule compares the effective
    // arguments — the written ones padded with the trait's declared defaults,
    // `= Self` meaning the subject.
    assert_fails_with(
        r#"
        trait Combine<B = Self> { fun combine(self, other: B): str; }
        struct Bag { n: i32 }
        impl Bag with Combine { fun combine(self, other: Bag): str { "x" } }
        impl Bag with Combine<Bag> { fun combine(self, other: Bag): str { "y" } }
        fun main() { }
        "#,
        "is already implemented for 'Bag'",
    );
}

#[test]
fn b98_the_same_trait_at_different_arguments_is_two_impls() {
    // The reason trait ARGUMENTS are in the pair key: `Into<Bar>` and
    // `Into<Baz>` are two implementations, not one written twice, and refusing
    // them would make a parameterized trait implementable once per type.
    assert_compiles(
        r#"
        trait Tag<A> { fun tag(self): A; }
        struct Bag { n: i32 }
        struct Cup { n: i32 }
        impl Bag with Tag<Cup> { fun tag(self): Cup { Cup { n = 1 } } }
        impl Bag with Tag<Bag> { fun tag(self): Bag { Bag { n = 2 } } }
        fun main() { }
        "#,
    );
}

#[test]
fn b98_a_user_reflexive_into_impl_is_legal_and_not_a_duplicate() {
    // Originally the carve-out that would have taken std down: a rule built on
    // `compare_type` would have called std's `impl type T with Into<T>` a
    // duplicate of every user `Into` impl. That blanket is deleted (B127,
    // method-resolution.md §14), and this program — unchanged — is now the
    // migration path's legality pin: a USER-written reflexive impl
    // (`impl Fahrenheit with Into<Fahrenheit>`) is an ordinary impl, legal
    // beside a converting `Into<Fahrenheit>` on another subject, because the
    // pair key is `(trait, arguments, subject)` and the subjects differ.
    assert_compiles(
        r#"
        import std::into::Into;
        struct Celsius { degrees: i32 }
        struct Fahrenheit { degrees: i32 }
        impl Celsius with Into<Fahrenheit> {
            fun into(self): Fahrenheit { Fahrenheit { degrees = self.degrees * 2 } }
        }
        impl Fahrenheit with Into<Fahrenheit> {
            fun into(self): Fahrenheit { self }
        }
        fun main() { }
        "#,
    );
}

#[test]
fn b98_two_bounded_impls_differing_only_in_binder_name_are_one_impl() {
    // The other direction of the bounds rule, and the case that needs it: an
    // UNBOUNDED impl binder inherits the subject type's own constraint id (B77),
    // so two of them are already the same id, while a bound mints a fresh one.
    // `Pair<type T: Show>` and `Pair<type U: Show>` are therefore two different
    // ids for one position, and only comparing what they are BOUND by sees it.
    assert_fails_with(
        r#"
        trait Show { fun show(self): str; }
        trait Label { fun label(self): str; }
        struct Pair<T> { value: T }
        impl Pair<type T: Show> with Label { fun label(self): str { "a" } }
        impl Pair<type U: Show> with Label { fun label(self): str { "b" } }
        fun main() { }
        "#,
        "is already implemented for",
    );
}

#[test]
fn b98_two_conditional_impls_with_different_bounds_are_two_impls() {
    // B73 one level in: two generic positions are the same position only when
    // they carry the same BOUNDS. `Pair<T: Show>` and `Pair<U: Marker>` overlap
    // wherever a type is both, which is a specificity question and not a repeat.
    assert_compiles(
        r#"
        trait Show { fun show(self): str; }
        trait Marker { fun mark(self): i32; }
        trait Label { fun label(self): str; }
        struct Pair<T> { value: T }
        impl Pair<type T: Show> with Label { fun label(self): str { "shown" } }
        impl Pair<type U: Marker> with Label { fun label(self): str { "marked" } }
        fun main() { }
        "#,
    );
}

#[test]
fn b98_one_trait_for_two_subjects_and_two_traits_for_one_subject_stay_legal() {
    // The family's guard rail: the pair is (trait, subject), so neither half
    // repeating on its own is a duplicate.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        trait Show { fun show(self): str; }
        trait Label { fun label(self): str; }
        struct Bag { n: i32 }
        struct Cup { n: i32 }
        impl Bag with Show { fun show(self): str { "bag" } }
        impl Cup with Show { fun show(self): str { "cup" } }
        impl Bag with Label { fun label(self): str { "labelled" } }
        fun main() { print(Bag { n = 1 }.show()); print(Cup { n = 2 }.show()); print(Bag { n = 3 }.label()); }
        main();
        "#,
        "bag\ncup\nlabelled\n",
    );
}

#[test]
fn b98_a_third_impl_is_reported_against_the_first() {
    // B57's counting rule: each later impl is reported against the FIRST it
    // repeats, so three copies produce two errors rather than one or three.
    let errors = compile(
        r#"
        trait Show { fun show(self): str; }
        struct Bag { n: i32 }
        impl Bag with Show { fun show(self): str { "a" } }
        impl Bag with Show { fun show(self): str { "b" } }
        impl Bag with Show { fun show(self): str { "c" } }
        fun main() { }
        "#,
    )
    .expect_err("expected the duplicate impls to be refused");
    assert_eq!(
        errors
            .iter()
            .filter(|error| error.contains("is already implemented for 'Bag'"))
            .count(),
        2,
        "{errors:#?}"
    );
}

#[test]
fn b98_the_platform_twins_are_not_a_duplicate_on_either_leg() {
    // The carve-out the rule must not break, pinned in BOTH directions:
    // `browser/ui.vl` and `process/ui.vl` each write `impl View with Slot`,
    // `impl str with Slot`, `impl SignalCell<str> with AttrValue` and three more —
    // the twin MECHANISM (`method-resolution.md` §9(6)). Module resolution is
    // layered, so exactly one `ui` loads per build and the pairs never meet;
    // nothing special-cases them, and this is the measurement that says so.
    // (std's own impls are frozen in a scoped run, so the full-scan half of the
    // proof lives in `check_scope_differential.rs`, which force-loads every std
    // module on both legs with the skip disabled.)
    let source = r#"
        import std::web::ui::{ View, view };
        fun main() { let root: View = view("div"); }
        "#;
    assert_compiles_browser(source);
    assert_compiles(source);
}

/// M107: the duplicate-impl check compares an impl only with the earlier impls
/// of its own trait and subject head, so impls of one trait over distinct
/// types are never paired — the check is linear in them, where the pairwise
/// scan was quadratic (×6.1 per doubling of a generated package of `derive`s).
/// Measured by the comparison counter at two sizes in one process: 120 more
/// impls of `Tag` over 120 more structs add no comparison at all. The reports
/// are the pairwise scan's (the B98 pins above are the proof).
#[test]
fn m107_impls_of_one_trait_over_distinct_types_are_never_compared() {
    fn comparisons(impls: usize) -> (usize, bool) {
        let mut source = String::from("trait Tag { fun tag(self): i32; }\n");
        for index in 0..impls {
            source.push_str(&format!(
                "struct Tagged{index} {{ size: i32 }}\n\
                 impl Tagged{index} with Tag {{ fun tag(self): i32 {{ {index} }} }}\n"
            ));
        }
        source.push_str("fun main() { print(Tagged0 { size = 1 }.tag()); }\nmain();\n");
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || {
                // The program borrows its source for `'static`.
                let source: &'static str = Box::leak(source.into_boxed_str());
                vilan_core::analyzer::reset_duplicate_impl_comparisons();
                let (program, errors) = analyze_source(
                    source,
                    &std_spec(),
                    Path::new("."),
                    Path::new("test.vl"),
                    Some(Platform::default()),
                    &Workspace::default(),
                );
                let messages: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
                assert!(
                    messages.is_empty(),
                    "expected a clean analysis, got: {messages:#?}"
                );
                assert!(program.is_some(), "analysis should produce a program");
                (
                    vilan_core::analyzer::duplicate_impl_comparisons(),
                    vilan_core::analyzer::served_from_base_cache(),
                )
            })
            .expect("spawn worker")
            .join()
            .expect("worker panicked")
    }
    // Both measured analyses are served std's world from the base cache, so
    // each counts the same std share; a miss (a concurrent test evicting the
    // world under plain `cargo test`) is measured again.
    let served = |impls: usize| {
        (0..4)
            .map(|_| comparisons(impls))
            .find(|(_, served)| *served)
            .map(|(count, _)| count)
            .expect("the base cache serves a repeated analysis of the same world")
    };
    let small = served(120);
    let large = served(240);
    assert_eq!(
        large, small,
        "120 more impls of `Tag` over 120 more types took the duplicate-impl \
         check from {small} comparisons to {large}: an impl must be compared only with \
         the earlier impls of its own trait and subject head (M107)"
    );
}

/// M107: the member and trait lookups read only the impls whose subject head
/// can admit the receiver — a package of N types with derived impls costs each
/// `==` the impls of ITS type and the blankets, not every derived `eq` in the
/// program. Before, every lookup scanned the member's (or trait's, or every)
/// impl row, so the rows examined grew with the square of the package: the
/// margin of a doubling reads x2.00 here, and x3.47 with the head index
/// planted out (8,374 / 23,104 / 74,164 rows at 30 / 60 / 120). Measured by the row
/// counter at two sizes in one process; the generated plain package of
/// `performance-gates.md` §6.2 (24k -> 49k lines) went from x2.80 to x1.94 in
/// instructions with this and the other M107 indices.
///
/// N182: the binary's analyses build over the persisted std prefix (P5), and
/// the pin counts them as it counts the canonical world's base-cache hits — a
/// world loaded from the prefix FILE examines the same rows as one the base
/// cache stored (pinned below). What the first analysis of a process pays on
/// top is not the world's: its `[derive(PartialEq, Debug)]` expands through
/// the derive macros' own WORLDS, nested analyses on this thread whose lookups
/// the thread's counter sees too (962 rows on the 30-type program, once per
/// process — every later expansion is served). The canonical world's first
/// analysis was a base-cache MISS, which `served` discards, so it absorbed
/// them; over a loaded prefix the first analysis is already served, so the
/// pin warms the expansion first, with one analysis it does not count.
#[test]
fn m107_impl_lookups_examine_rows_linear_in_the_package() {
    fn rows(types: usize) -> (usize, bool) {
        // `performance-gates.md` §6.2's plain module, one per type, in one
        // file: derived `PartialEq` and `Debug`, a list built and walked, an
        // `Option` matched — the lookups (`push`, the iterator protocol,
        // `==`) whose candidate rows every derived impl used to join.
        let mut source =
            String::from("import std::compare::PartialEq;\nimport std::range::Range;\n");
        for index in 0..types {
            source.push_str(&format!(
                "[derive(PartialEq, Debug)]\n\
                 struct Row{index} {{ id: i32, weight: i32 }}\n\
                 fun pick{index}(rows: List<Row{index}>, wanted: i32): Option<i32> {{\n\
                 \tmut found = None;\n\
                 \tfor row in rows {{ if row.id == wanted {{ found = Some(row.weight); }} }}\n\
                 \tfound\n}}\n\
                 fun score{index}(n: i32): i32 {{\n\
                 \tmut rows: List<Row{index}> = [];\n\
                 \tfor i in Range::new(0, n) {{ rows.push(Row{index} {{ id = i, weight = i * 2 }}); }}\n\
                 \tmatch pick{index}(rows, n / 2) {{ Some(let w) => w + 1, None => 0 }}\n}}\n"
            ));
        }
        source.push_str("fun main() { print(score0(3)); }\nmain();\n");
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || {
                let source: &'static str = Box::leak(source.into_boxed_str());
                vilan_core::analyzer::reset_impl_rows_examined();
                let (program, errors) = analyze_source(
                    source,
                    &std_spec(),
                    Path::new("."),
                    Path::new("test.vl"),
                    Some(Platform::default()),
                    &Workspace::default(),
                );
                let messages: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
                assert!(
                    messages.is_empty(),
                    "expected a clean analysis, got: {messages:#?}"
                );
                assert!(program.is_some(), "analysis should produce a program");
                (
                    vilan_core::analyzer::impl_rows_examined(),
                    vilan_core::analyzer::served_from_base_cache(),
                )
            })
            .expect("spawn worker")
            .join()
            .expect("worker panicked")
    }
    // Both measured analyses are served std's world from the base cache, so
    // each counts the same std share (`m107_impls_of_one_trait_…`'s reason).
    let served = |types: usize| {
        (0..4)
            .map(|_| rows(types))
            .find(|(_, served)| *served)
            .map(|(count, _)| count)
            .expect("the base cache serves a repeated analysis of the same world")
    };
    // N182: the derive expansion's macro worlds, once per process, uncounted.
    rows(30);
    // N182: a world LOADED from the persisted prefix examines the rows a
    // STORED one does — the first analysis after the in-memory cache is
    // cleared is served the file again (when the binary builds over one), the
    // next the base cache's copy of it.
    let loads_before = vilan_core::analyzer::prefix_file_counts().0;
    vilan_core::analyzer::base_cache_clear();
    vilan_core::analyzer::prefix_files_forget();
    let (reloaded, reloaded_served) = rows(30);
    let loaded_from_the_file = vilan_core::analyzer::prefix_file_counts().0 > loads_before;
    let stored = served(30);
    if loaded_from_the_file {
        assert!(
            reloaded_served,
            "a world loaded from the prefix file is served"
        );
        assert_eq!(
            reloaded, stored,
            "an analysis served a world loaded from the prefix file examined {reloaded} impl \
             rows where one served the stored world examined {stored} (N182)"
        );
    }
    // The MARGINAL rows of each doubling, so std's own share (every lookup
    // reads std's impls of the member too) cancels: linear growth doubles the
    // margin per doubling, quadratic growth quadruples it.
    let (quarter, half, whole) = (served(30), served(60), served(120));
    let first = half.saturating_sub(quarter) as f64;
    let second = whole.saturating_sub(half) as f64;
    let ratio = second / first.max(1.0);
    assert!(
        ratio < 2.6,
        "doubling the package's types and derived impls grew the impl lookups' rows examined \
         by {second} where the doubling before grew them by {first} (x{ratio:.2}; {quarter}, \
         {half}, {whole}): a lookup is scanning impls whose subject head cannot admit its \
         receiver, which is quadratic in the package (M107)"
    );
}

/// M106's first slice: per-declaration cost attribution in WORK COUNTS. With
/// attribution on, every constraint the fixpoint attempts charges its work —
/// attempts, inferences, slots, impl rows — to the function whose body its
/// anchor sits in, and the program ranks the declarations costliest first.
/// The ranking is a count, so it is the same on every run; a function whose
/// body asks the solver for a long chain of generic calls outranks one that
/// asks for nothing. (The attribution switch is process-wide, which is safe
/// here: it only adds the table, and no other pin reads it.)
#[test]
fn m106_cost_attribution_ranks_declarations_by_solver_work_and_repeats_exactly() {
    vilan_core::counters::set_cost_attribution(20);
    let source = r#"
        import std::io::print;
        fun wrap<T>(value: T): Option<T> { Some(value) }
        fun heavy(): i32 {
            let a = wrap(wrap(wrap(wrap(wrap(1)))));
            let b = wrap(wrap(wrap(wrap(wrap("x")))));
            let c = [wrap(1), wrap(2), wrap(3), wrap(4), wrap(5), wrap(6)];
            let d = c.map(|item| item.unwrap_or(0)).fold(0, |sum, value| sum + value);
            match a { Some(_) => d, None => 0 }
        }
        fun light(): i32 { 1 }
        fun main() { print(heavy() + light()); }
    "#;
    let costs = || {
        let source = source.to_string();
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(move || {
                let source: &'static str = Box::leak(source.into_boxed_str());
                let (program, errors) = analyze_source(
                    source,
                    &std_spec(),
                    Path::new("."),
                    Path::new("test.vl"),
                    Some(Platform::default()),
                    &Workspace::default(),
                );
                let messages: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
                assert!(
                    messages.is_empty(),
                    "expected a clean analysis, got: {messages:#?}"
                );
                program
                    .expect("analysis should produce a program")
                    .item_costs
                    .into_iter()
                    .filter(|cost| ["heavy", "light", "main"].contains(&cost.name.as_str()))
                    .map(|cost| (cost.name, cost.work))
                    .collect::<Vec<_>>()
            })
            .expect("spawn worker")
            .join()
            .expect("worker panicked")
    };
    let first = costs();
    let names: Vec<&str> = first.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names.first(),
        Some(&"heavy"),
        "the function that asks the solver for the most work must rank first: {first:#?}"
    );
    let heavy = first[0].1;
    assert!(
        heavy.attempts > 0 && heavy.inferences > 0,
        "`heavy`'s constraints were charged no attempts or inferences: {heavy:?}"
    );
    if let Some((_, light)) = first.iter().find(|(name, _)| name == "light") {
        assert!(
            light.total() < heavy.total(),
            "`light` outranks or ties `heavy`: {first:#?}"
        );
    }
    assert_eq!(
        costs(),
        first,
        "the same program must cost the same work, declaration by declaration"
    );
}

/// One analysis of `source` with attribution on, on a worker thread: the
/// declarations' work counts by name, and — when `emit` — the selections the
/// emission charged to each declaration (M118).
fn m118_costs(
    source: String,
    emit: bool,
) -> (
    Vec<(String, vilan_core::counters::WorkCounts)>,
    Vec<(String, u64)>,
) {
    vilan_core::counters::set_cost_attribution(20);
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let source: &'static str = String::leak(source);
            let (program, errors) = analyze_source(
                source,
                &std_spec(),
                Path::new("."),
                Path::new("test.vl"),
                Some(Platform::default()),
                &Workspace::default(),
            );
            let messages: Vec<String> = errors.into_iter().map(|error| error.msg).collect();
            assert!(
                messages.is_empty(),
                "expected a clean analysis, got: {messages:#?}"
            );
            let program = program.expect("analysis should produce a program");
            let mut selections = Vec::new();
            if emit {
                vilan_core::impl_select::take_selection_costs();
                transform(&program, &BuildOptions::default()).expect("the program emits");
                let charged = vilan_core::impl_select::take_selection_costs();
                for cost in &program.item_costs {
                    if let Some(count) = charged.get(&cost.owner) {
                        selections.push((cost.name.clone(), *count));
                    }
                }
            }
            let work = program
                .item_costs
                .iter()
                .map(|cost| (cost.name.clone(), cost.work))
                .collect();
            (work, selections)
        })
        .expect("spawn worker")
        .join()
        .expect("worker panicked")
}

/// M118: a `.derive` on a `dyn Flow` cost ~11k type slots PER ATTEMPT. Asked
/// which arguments the object provides `Flow` at (the blanket's `F: Flow<type
/// T>`), the solver reconciled the object against every implementor of
/// `Flow` through the erasure arm, re-proving each one's instantiation, to
/// arrive at the object's own arguments; and a closure whose parameter was
/// not written re-queued the call until its types settled, paying it again
/// each time. kolt's `Channel::find` was 44k work units where its siblings
/// were 1k. An object answers for its own trait now, so the unannotated form
/// costs what the annotated one does, and both cost what a concrete stage
/// would.
#[test]
fn m118_a_derive_on_a_trait_object_costs_what_its_annotated_form_does() {
    let program = |parameter: &str| {
        format!(
            r#"
            import std::reactive::{{ Flow, MemoCell, Source, SignalCell }};

            enum St<T> {{
                Pending,
                Ready(T),
                Failed(str, Option<T>),
                Absent,
            }}

            fun upstream(): dyn Flow<St<Option<i32>>> {{
                let state: dyn Flow<St<Option<i32>>> = Source::constant(St::Pending);
                state
            }}

            fun find(client: SignalCell<Option<i32>>): MemoCell<Option<St<i32>>> {{
                client.switch_some(|id| upstream().derive(|{parameter}| match x {{
                    St::Pending => St::Pending,
                    St::Ready(Some(let v)) => St::Ready(v),
                    St::Ready(None) => St::Absent,
                    St::Failed(let e, let v) => St::Failed(e, v.flatten()),
                    St::Absent => St::Absent,
                }})).memo()
            }}

            fun main() {{
                let state = find(SignalCell::new(Some(1)));
            }}
            "#
        )
    };
    let slots_of_find = |source: String| {
        let (work, _) = m118_costs(source, false);
        work.iter()
            .find(|(name, _)| name == "find")
            .map(|(_, work)| work.slots)
            .expect("`find` is charged work")
    };
    let unannotated = slots_of_find(program("x"));
    let annotated = slots_of_find(program("x: St<Option<i32>>"));
    assert!(
        annotated < 3_000,
        "the annotated `find` minted {annotated} type slots: the object's `Flow` arguments \
         were re-derived from every implementor (M118)"
    );
    assert!(
        unannotated <= annotated * 2,
        "the unannotated `find` minted {unannotated} type slots against the annotated form's \
         {annotated}: an unwritten closure parameter re-paid the provider question per \
         attempt (M118)"
    );
}

/// M124: a `.derive` on a `dyn Source<X>` asks what the object provides
/// `Flow` at — `Flow` is `Source`'s SUPERTRAIT, not the object's own trait, so
/// M118's fast path did not answer, and the provider scan reconciled the object
/// against every `Flow` implementor through the erasure arm (~4.4k type slots
/// per attempt, each nominal implementor minting its instantiation). The rule
/// (`object_trait_arguments`): an object provides its trait's supertraits at
/// the arguments the `with` clauses thread from its own, and any other trait
/// only through a blanket — a nominal implementor is never selected for an
/// object, so it is no evidence and is not asked.
#[test]
fn m124_a_derive_on_a_subtrait_object_reads_the_supertrait_from_the_object() {
    let source = r#"
        import std::reactive::{ Flow, MemoCell, Source, SignalCell };

        enum St<T> {
            Pending,
            Ready(T),
            Failed(str, Option<T>),
            Absent,
        }

        fun upstream(): dyn Source<St<Option<i32>>> {
            let state: dyn Source<St<Option<i32>>> = Source::constant(St::Pending);
            state
        }

        fun probe(): MemoCell<i32> {
            upstream().derive(|x: St<Option<i32>>| 1).memo()
        }

        fun main() {
            let m = probe();
        }
    "#;
    let (work, _) = m118_costs(source.to_string(), false);
    let slots = work
        .iter()
        .find(|(name, _)| name == "probe")
        .map(|(_, work)| work.slots)
        .expect("`probe` is charged work");
    assert!(
        slots < 1_000,
        "`probe` minted {slots} type slots: the object's supertrait arguments were re-derived \
         from every `Flow` implementor (M124)"
    );
}

#[test]
fn m124_a_subtrait_objects_derive_runs_at_the_threaded_arguments() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::reactive::{ Flow, Signal, SignalCell, Source, comp };

        fun main() {
            let cell: SignalCell<i32> = Signal::new(2);
            let object: dyn Source<i32> = cell;
            let (doubled, scope) = comp(|| object.derive(|x: i32| x * 2).memo());
            print(doubled.get());
            cell.set(5);
            print(doubled.get());
            scope.dispose();
        }
        "#,
        "4\n10\n",
    );
}

/// M118's second half: `--explain-cost`'s `selections` column read 0 for every
/// declaration, because the solver's per-constraint attribution ends at the
/// fixpoint and implementation selection happens after it. The emission walk
/// now charges each selection it computes to the declaration whose body it is
/// emitting.
#[test]
fn m118_emission_charges_its_selections_to_the_declaration_that_asked() {
    let source = r#"
        import std::io::print;
        trait Describe<T> { fun describe(self): T; }
        struct Badge { size: i32 }
        impl Badge with Describe<i32> { fun describe(self): i32 { self.size } }
        fun tell<V: Describe<i32>>(value: V) { print(i"{value.describe()}"); }
        fun main() { tell(Badge { size = 1 }); }
    "#;
    let (_, selections) = m118_costs(source.to_string(), true);
    assert!(
        selections
            .iter()
            .any(|(name, count)| name == "tell" && *count > 0),
        "`tell`'s bound-directed call computed a selection at emission and it was charged to \
         no declaration: {selections:?}"
    );
}

// --- B4 §2.2: a bare trait annotation must not launder a resource -----------
//
// `proposal/trait-objects.md` §2.2 (probes P8/P9): the resource analysis
// classifies `Type::Trait` as "never a resource by containment", and marks that
// verdict COMPLETE — correct for the `Self` meaning of `Type::Trait`, a lie for
// the "a user annotated a value with a trait" meaning. So annotating a
// resource-carrying value with a bare trait type silently deletes its
// destructor call and silently licenses a second owner: containment inference
// (`spec/memory.md` §341-346) cannot see through the trait type, so R1, R2 and
// R10 never fire and scope-end destruction never happens. This is `spec/
// memory.md` R12's laundering hazard through a sink R12 does not name, and
// unlike `any` it does not even produce a diagnostic. Live data loss, in
// shipped code, with no trait objects anywhere.
//
// Each leak case is paired with its CONCRETE control, which passes today and
// must keep passing: the controls are what make the pins non-vacuous — they
// prove the destructor machinery is live and that only the trait annotation
// suppresses it.
//
// The fix is the §12.2 tightening (a trait in value position is an error at
// the annotation), so the closed shape of each leak is a REFUSAL, not a
// destructor that runs: the resource never gets behind the trait in the first
// place. Closed by construction rather than by a check per position — which is
// the argument §2.2 makes for the tightening over any narrower patch.

#[test]
fn a_resource_binding_runs_its_destructor() {
    // P8's control arm, concrete annotation: `drop` runs at scope end.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::drop::Drop;
        [resource] struct Handle { id: i32 }
        impl Handle with Drop { fun drop(&mut self): void { print("closing"); } }
        trait Named { fun name(self): str; }
        impl Handle with Named { fun name(self): str { "h" } }
        fun main() {
            let handle: Handle = Handle { id = 1 };
            print("ok");
        }
        main();
        "#,
        "closing\nok\n",
    );
}

#[test]
fn a_trait_annotated_binding_cannot_swallow_a_resources_destructor() {
    // P8 row 2, and the pin's CLAIM is unchanged — only the mechanism that
    // keeps it true. The bug: this compiled, ran, printed `ok` and NEVER
    // printed `closing`, because one changed word in the annotation gave the
    // binding a trait type and the destructor had no concrete type to reach.
    // B72 shut it by refusing the annotation; B161 reopens the annotation as a
    // CONSTRAINT and shuts the hole at its root instead — `handle` is a
    // `Handle`, so it is a resource, and its scope end destroys it. That is
    // the stronger form: the program the author wrote now works, rather than
    // being refused for a reason that was never about them.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::drop::Drop;
        [resource] struct Handle { id: i32 }
        impl Handle with Drop { fun drop(&mut self): void { print("closing"); } }
        trait Named { fun name(self): str; }
        impl Handle with Named { fun name(self): str { "h" } }
        fun main() {
            let handle: Named = Handle { id = 1 };
            print("ok");
        }
        main();
        "#,
        "closing\nok\n",
    );
}

#[test]
fn a_resource_field_runs_its_destructor() {
    // P8's control arm, by containment: an aggregate holding a resource behind
    // a CONCRETE field is a resource, and its scope end destroys it.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::drop::Drop;
        [resource] struct Handle { id: i32 }
        impl Handle with Drop { fun drop(&mut self): void { print("closing"); } }
        trait Named { fun name(self): str; }
        impl Handle with Named { fun name(self): str { "h" } }
        struct Holder { item: Handle }
        fun main() {
            let holder = Holder { item = Handle { id = 1 } };
            print("ok");
        }
        main();
        "#,
        "closing\nok\n",
    );
}

#[test]
fn b184_a_trait_typed_field_cannot_swallow_a_resources_destructor_either() {
    // P8 row 4 was the field route, and the leak it named — a resource
    // reachable, owned, and invisible to containment inference — stays shut
    // under A124 R3's withdrawal, by the REFUSAL this time: the bare trait at
    // the field is refused, so no value is carried anywhere.
    const LEAK: &str = r#"
        import std::io::print;
        import std::drop::Drop;
        [resource] struct Handle { id: i32 }
        impl Handle with Drop { fun drop(&mut self): void { print("closing"); } }
        trait Named { fun name(self): str; }
        impl Handle with Named { fun name(self): str { "h" } }
        struct Holder { item: __FIELD__ }
        fun main() {
            let holder = Holder { item = Handle { id = 1 } };
            print("ok");
        }
        main();
        "#;
    assert_fails_with(
        &LEAK.replace("__FIELD__", "Named"),
        "is a trait, not a type",
    );
    // And the steered spelling does not reopen it: Q5 refuses a resource AT
    // the coercion, which is the last point the destructor is still known.
    // Without that refusal this program would print `ok` alone — the original
    // P8 row 4, wearing a keyword.
    assert_fails_with(
        &LEAK.replace("__FIELD__", "dyn Named"),
        "is a resource, so it cannot become a `dyn Named`",
    );
}

#[test]
fn a_resource_field_keeps_its_single_owner() {
    // P9's control arm: through a concrete field, the affine checker sees the
    // resource and refuses the second owner.
    assert_fails_with(
        r#"
        import std::io::print;
        import std::drop::Drop;
        [resource] struct Handle { id: i32 }
        impl Handle with Drop { fun drop(&mut self): void { print("closing"); } }
        trait Named { fun name(self): str; }
        impl Handle with Named { fun name(self): str { "h" } }
        struct Holder { item: Handle }
        fun main() {
            let holder = Holder { item = Handle { id = 1 } };
            let first = holder;
            let second = holder;
            print("ok");
        }
        main();
        "#,
        "use of `holder` after it was moved",
    );
}

#[test]
fn a_bare_trait_field_cannot_launder_the_single_owner_rule() {
    // P9. Today this compiles, runs, prints `ok`, and emits
    // `const holder = [ [ 1 ] ];` — one resource, two live owners, no drop.
    assert_fails(
        r#"
        import std::io::print;
        import std::drop::Drop;
        [resource] struct Handle { id: i32 }
        impl Handle with Drop { fun drop(&mut self): void { print("closing"); } }
        trait Named { fun name(self): str; }
        impl Handle with Named { fun name(self): str { "h" } }
        struct Holder { item: Named }
        fun main() {
            let holder = Holder { item = Handle { id = 1 } };
            let first = holder;
            let second = holder;
            print("ok");
        }
        main();
        "#,
    );
}

// --- B74: the duplicate check reaches statics (method-resolution.md §9) -----
//
// B57's duplicate-inherent check filtered `is_self_method`, per its own scope,
// so two impls declaring the same `fun new()` for one subject stayed a silent
// pick — the same dead-declaration hazard one receiver position away. An impl's
// `declarations` is ONE map keyed by name, so receiver position was never part
// of a member's identity; the filter was doing double duty as "methods only"
// and "same namespace only", and only the first was meant. The sweep that ran
// before this landed found ZERO live collisions across std, the corpus, every
// example and every compiled docs fence — the entire blast radius is the shapes
// pinned here.

#[test]
fn b74_two_static_declarations_of_one_name_are_an_error() {
    // The filed shape. Before this, `Bag::new()` silently took the first.
    assert_fails_spanning_nth(
        r#"
        struct Bag { n: i32 }
        impl Bag { fun new(): Bag { Bag { n = 1 } } }
        impl Bag { fun new(): Bag { Bag { n = 2 } } }
        fun main() { let bag = Bag::new(); }
        "#,
        "new",
        1,
        "is already defined for 'Bag'",
    );
}

#[test]
fn b74_the_duplicate_static_error_notes_the_first_declaration() {
    // The same cross-file-capable note B57 ships for methods (§9(4)): the
    // second declaration is the anchor, the first gets the note.
    assert_fails_noting(
        r#"
        struct Bag { n: i32 }
        impl Bag { fun spawn_here(): Bag { Bag { n = 1 } } }
        impl Bag { fun spawn_here(): Bag { Bag { n = 2 } } }
        fun main() { let bag = Bag::spawn_here(); }
        "#,
        "is already defined for 'Bag'",
        "spawn_here",
        "is already defined here",
    );
}

#[test]
fn b74_a_static_and_a_method_of_one_name_collide() {
    // The truth about namespaces, pinned: there is only ONE. `declarations` is
    // keyed by name alone, and the static is the declaration that dies —
    // `Bag::tag()` resolves the inherent METHOD first and then fails on arity
    // ("`tag` expects 1 argument, but got 0 instead"), a report of a
    // declaration that was never reachable by either call form. So they
    // collide, and the error lands where the fix does.
    assert_fails_spanning_nth(
        r#"
        struct Bag { n: i32 }
        impl Bag { fun tag(): str { "static" } }
        impl Bag { fun tag(self): str { "method" } }
        fun main() { let bag = Bag { n = 1 }; }
        "#,
        "tag",
        1,
        "is already defined for 'Bag'",
    );
}

#[test]
fn b74_an_extra_static_in_a_trait_impl_block_counts_as_inherent() {
    // §9(2): "inherent" is a property of the MEMBER. A static written inside a
    // `with`-clause block that the trait does not declare is the type's own,
    // and collides with a plain inherent block's same name — the static twin of
    // `b57_an_extra_method_in_a_trait_impl_block_counts_as_inherent`.
    assert_fails_spanning_nth(
        r#"
        struct Bag { n: i32 }
        trait Marker { fun mark(self): str; }
        impl Bag with Marker {
            fun mark(self): str { "m" }
            fun make(): Bag { Bag { n = 1 } }
        }
        impl Bag { fun make(): Bag { Bag { n = 2 } } }
        fun main() { let bag = Bag::make(); }
        "#,
        "make",
        1,
        "is already defined for 'Bag'",
    );
}

#[test]
fn b74_a_trait_provided_static_does_not_collide_with_an_inherent_one() {
    // The load-bearing negative, and the reason the widening is a filter change
    // rather than a filter deletion. A trait's STATIC is homed by its trait, so
    // it never enters the inherent tier: one inherent declaration is left, and
    // one does not collide. `member_home_trait` reads the trait's declaration
    // map directly with no receiver filter, which is what makes it home a
    // static as readily as a method.
    //
    // Proven load-bearing against the tree, not by argument: with the homing
    // guard removed, `vilan/std/src/time.vl`'s inherent `Duration::describe`
    // collides with the `Wire` trait's `describe` and the corpus goes red.
    //
    // The note this pin carried — that `Bag::default()` here resolved to the
    // TRAIT's static (7) rather than the inherent one, because the static
    // accessor path never got B57's tiering — is now B83, fixed: it resolves
    // to the inherent `1`, and the value is pinned so the two facts stay
    // together. The trait's declaration is still not a DUPLICATE of the
    // inherent one, which is what B74 claims; it is outranked by it, which is
    // what B57 claims. Both at once, on one program.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::default::Default;

        struct Bag { n: i32 }

        impl Bag with Default {
            fun default(): Bag { Bag { n = 7 } }
        }

        impl Bag {
            fun default(): Bag { Bag { n = 1 } }
        }

        fun main() {
            print(Bag::default().n);
        }
        "#,
        "1\n",
    );
}

#[test]
fn b74_the_same_static_name_on_two_types_is_not_a_duplicate() {
    // Subject compatibility still gates the pair: `new` on two distinct types
    // is two declarations, not a duplicate.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { n: i32 }
        struct Box { n: i32 }
        impl Bag { fun new(): Bag { Bag { n = 1 } } }
        impl Box { fun new(): Box { Box { n = 2 } } }
        fun main() { print(Bag::new().n); print(Box::new().n); }
        main();
        "#,
        "1\n2\n",
    );
}

#[test]
fn b74_a_duplicate_static_on_a_generic_subject_is_an_error() {
    // Subjects are compared with `compare_type`, so an impl with `type` binders
    // collides with its twin exactly as a concrete one does.
    assert_fails_spanning_nth(
        r#"
        struct Cell<T> { value: T }
        impl Cell<type T> { fun of(value: T): Cell<T> { Cell { value = value } } }
        impl Cell<type T> { fun of(value: T): Cell<T> { Cell { value = value } } }
        fun main() { let cell = Cell::of(1); }
        "#,
        "of",
        1,
        "is already defined for",
    );
}

#[test]
fn b74_three_static_declarations_produce_two_errors() {
    // Each later declaration reports against the FIRST compatible one before
    // it, so the count follows the declarations, not the pairs.
    let source = r#"
        struct Bag { n: i32 }
        impl Bag { fun new(): Bag { Bag { n = 1 } } }
        impl Bag { fun new(): Bag { Bag { n = 2 } } }
        impl Bag { fun new(): Bag { Bag { n = 3 } } }
        fun main() { let bag = Bag::new(); }
        "#;
    match compile(source) {
        Ok(_) => panic!("expected two duplicate-static errors, but it compiled"),
        Err(errors) => {
            let duplicates = errors
                .iter()
                .filter(|error| error.contains("is already defined for 'Bag'"))
                .count();
            assert_eq!(duplicates, 2, "expected two duplicates; got: {errors:#?}");
        }
    }
}

#[test]
fn b74_a_static_still_resolves_when_it_is_the_only_one() {
    // The check must not disturb the ordinary path: one static, one home.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct Bag { n: i32 }
        impl Bag {
            fun new(n: i32): Bag { Bag { n = n } }
            fun tag(self): str { "bag" }
        }
        fun main() { let bag = Bag::new(4); print(bag.n); print(bag.tag()); }
        main();
        "#,
        "4\nbag\n",
    );
}

// --- B178: the entry takes no parameters, and `process::args()` is the door --
//
// RULED 2026-09-01. A parameter list declares what values a function accepts,
// and the entry accepts none — the shell owns what is passed to a program, so
// nothing in the language can call `main` with arguments. Before the ruling
// `fun main(condition: bool)` COMPILED and the emitted program read a free
// `condition` (the transformer inlines `main`'s body as the top-level
// statements), dying with `ReferenceError: condition is not defined`.
//
// The refusal steers to `std::process::args()`, whose result type is always
// right where a hand-written parameter list is a guess.

#[test]
fn b178_a_parameterized_main_is_refused() {
    assert_fails_with(
        r#"
        import std::io::print;
        fun main(condition: bool) {
            if condition { print("yes"); } else { print("no"); }
        }
        "#,
        "`main` takes no parameters",
    );
}

#[test]
fn b178_the_refusal_steers_to_process_args() {
    // The message is the whole point of the ruling: refusing without naming the
    // argument door leaves the author with no way forward at all.
    //
    // Audit run 7 (F2/F3): naming `std::process::args()` was not naming the
    // door. That spelling is a NAMESPACE path, refused in an expression, and
    // the bare `process::args()` under it is refused too until the module is
    // imported — so the steer led into a second refusal whichever way the
    // author read it. The working spelling is two lines, and the message names
    // both; the two pins below hold the refusals it used to walk into.
    //
    // A steer is a claim, so the claim is checked and then COMPILED: the
    // program the refusal draws, with the message's own spelling applied.
    assert_fails_with(
        r#"
        fun main(first: str, second: str) { }
        "#,
        "read them with `import std::process;` at the top and `process::args()` in the body",
    );
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::process;
        fun main() {
            let arguments = process::args();
            print(arguments.len());
        }
        "#,
        "0\n",
    );
}

#[test]
fn b178_the_inline_namespace_path_is_not_the_steer() {
    // F3's first refusal, and the reason the message no longer spells the call
    // `std::process::args()`: a namespace root is not a binding, so a
    // fully-qualified path is not an expression the language has. That is B52's
    // rule holding (`path::name` addresses what a NAMESPACE declares, and `std`
    // declares modules, not values) and it is unchanged here — only the steer
    // moved. The resolution rule's own diagnostic is what an author who writes
    // it meets.
    assert_fails_with(
        r#"
        import std::io::print;
        fun main() { print(std::process::args().len()); }
        "#,
        "`std` is a namespace, not a value",
    );
}

#[test]
fn b178_process_args_without_the_import_is_refused() {
    // F3's second refusal: dropping to the bare `process::args()` — the form
    // the errors appendix and `vilan help run` used to show with the import
    // left unnamed — refuses too, because `process` is a module name only once
    // something imports it. Which is why the steer names BOTH lines.
    assert_fails_with(
        r#"
        import std::io::print;
        fun main() { print(process::args().len()); }
        "#,
        "cannot find type 'process'",
    );
}

#[test]
fn b178_a_parameterless_main_is_untouched() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() { print("entry"); }
        "#,
        "entry\n",
    );
}

#[test]
fn b178_a_function_named_main_that_is_not_the_entry_may_take_parameters() {
    // The check keys on the GLOBAL scope's `main`, which is the same lookup the
    // transformer's entry discovery makes. A method named `main` is nobody's
    // entry and keeps its parameters.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        struct App { }
        impl App {
            fun main(self, label: str): str { label }
        }
        fun main() { print(App { }.main("run")); }
        "#,
        "run\n",
    );
}

#[test]
fn b178_process_args_runs_and_yields_the_argument_tail() {
    // The argument door itself: `process::args()` is a `List<str>` of the tail
    // past the runtime and the script path, so a program invoked with none
    // reads an empty list rather than a `null` or a panic.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::process;
        fun main() {
            let tail = process::args();
            print(tail.len());
            for argument in tail { print(argument); }
        }
        "#,
        "0\n",
    );
}

#[test]
fn b178_a_local_named_arguments_survives_strict_mode() {
    // `arguments` (and `eval`) cannot be BOUND in strict mode, and an ES module
    // is always strict — so emitting `const arguments = …` is a `SyntaxError`
    // at load, before a line runs. They are not reserved WORDS, which is how
    // they escaped the emitter's list; `let arguments = args()` is the obvious
    // spelling of the very call B178 steers to, which is where this surfaced.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::process;
        fun main() {
            let arguments = process::args();
            let eval = arguments.len();
            print(eval);
        }
        "#,
        "0\n",
    );
}

#[test]
fn b178_process_args_is_refused_on_the_browser_leg() {
    // Platform coloring holds it like every other process-only name — the
    // browser has no argv, and `args()` is declared in std's `process` layer.
    assert_fails_browser_with(
        r#"
        import std::io::print;
        import std::process;
        fun main() { print(process::args().len()); }
        "#,
        "requires the `@process` platform its file declares and cannot run on `browser`",
    );
}

// --- A82: `std::wire`'s `Result` and the sized numeric family ---------------

/// `Result<T, E>` crosses, and it crosses in `Option`'s vocabulary: an
/// externally-tagged `Ok`/`Err` object over JSON, a `begin_variant` tag over
/// the binary codec. The tags are the variant NAMES, so the encoding is
/// hash-stable — no declaration order, no discriminant a later edit could
/// renumber — which is what lets a client and a server built from different
/// checkouts agree.
///
/// Before A82 `std::wire` had no `Result` impl at all and every app that
/// wanted a fallible reply wrote forty lines of this itself (kolt's
/// `store.vl:27` is the exhibit these impls were taken from).
#[test]
fn a_result_round_trips_through_both_codecs_in_options_vocabulary() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::binary::{ decode_binary, encode_binary };
        import std::json::{ decode_json, encode_json };
        import std::result::Result::{ self, Err, Ok };
        fun show(outcome: Result<Result<i53, str>, str>): str {
            match outcome {
                Ok(let inner) => match inner {
                    Ok(let value) => i"ok:{value}",
                    Err(let reason) => i"err:{reason}",
                },
                Err(let reason) => i"failed:{reason}",
            }
        }
        fun main() {
            let good: Result<i53, str> = Ok(7i53);
            let bad: Result<i53, str> = Err("nope");
            print(encode_json(good));
            print(encode_json(bad));
            print(show(decode_json<Result<i53, str>>(encode_json(good))));
            print(show(decode_json<Result<i53, str>>(encode_json(bad))));
            print(show(decode_binary<Result<i53, str>>(encode_binary(good))));
            print(show(decode_binary<Result<i53, str>>(encode_binary(bad))));
        }
        "#,
        "{\"Ok\":7}\n{\"Err\":\"nope\"}\nok:7\nerr:nope\nok:7\nerr:nope\n",
    );
}

/// An unrecognized tag is a STRUCTURAL failure and not a panic: `rebuild` fails
/// the deserializer, which poisons every later read, so the `Err` payload it
/// then hands back is a zero value nothing looks at and `decode` reports the
/// reason instead. A decode is fallible by design — a malformed frame off a
/// socket must not be able to abort the process.
#[test]
fn an_unknown_result_tag_is_a_sticky_decode_failure_not_a_panic() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::decode_json;
        import std::result::Result::{ self, Err, Ok };
        fun main() {
            match decode_json<Result<i53, str>>("{\"Nope\":1}") {
                Ok(let _decoded) => print("decoded-garbage"),
                Err(let reason) => print(i"sticky:{reason}"),
            }
        }
        "#,
        "sticky:unknown result variant 'Nope'\n",
    );
}

/// A104 — the DIRECT `Json`/`FromJson` pair for `Result<T, E>`, which the
/// module carried for `Option` from the start and for `Result` not at all. It
/// is deliberately not a third encoding: the text is externally tagged by
/// VARIANT NAME, which is both what `[derive(Json)]` gives a one-payload
/// variant and what the wire codec's `Result` impl writes, so `to_json` and
/// `encode_json` are byte-identical and either side reads the other's document.
/// (kolt's `shared.vl:65/80` hand-wrote the pair as a `[kind, value]` array
/// with integer kinds — the exhibit, and an encoding nothing else spoke.)
#[test]
fn a104_result_carries_the_direct_json_pair_in_the_codecs_own_spelling() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::{ decode_json, encode_json, FromJson, Json };
        import std::result::Result::{ self, Err, Ok };
        fun show(outcome: Result<Result<i53, str>, str>): str {
            match outcome {
                Ok(let inner) => match inner {
                    Ok(let value) => i"ok:{value}",
                    Err(let reason) => i"err:{reason}",
                },
                Err(let reason) => i"failed:{reason}",
            }
        }
        fun main() {
            let good: Result<i53, str> = Ok(7i53);
            let bad: Result<i53, str> = Err("nope");
            print(good.to_json());                 // {"Ok":7}
            print(bad.to_json());                  // {"Err":"nope"}
            // The visitor writes the same bytes the direct impl does.
            print(i"same:{encode_json(good) == good.to_json()}");
            print(i"same:{encode_json(bad) == bad.to_json()}");
            // Both directions of the direct pair.
            print(show(Result::from_json(good.to_json())));
            print(show(Result::from_json(bad.to_json())));
            // And across the two: the visitor reads what the direct impl wrote.
            print(show(decode_json<Result<i53, str>>(good.to_json())));
            print(show(Result::from_json(encode_json(bad))));
        }
        "#,
        "{\"Ok\":7}\n{\"Err\":\"nope\"}\nsame:true\nsame:true\nok:7\nerr:nope\nok:7\nerr:nope\n",
    );
}

/// A104 — the pair nests, because each side delegates to its payload's own
/// impl: a container, an `Option` (whose `None` is a bare `null` inside the
/// tag) and a `[derive(Json)]` struct all cross on either leg.
#[test]
fn a104_the_result_json_pair_nests_through_containers_and_a_derive() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::{ FromJson, Json };
        import std::result::Result::{ self, Err, Ok };
        [derive(Json)]
        struct Row {
            id: i32,
            name: str,
        }
        fun main() {
            let list: Result<List<i32>, str> = Ok([1, 2]);
            print(list.to_json());
            let absent: Result<Option<i32>, str> = Ok(None);
            print(absent.to_json());
            let row: Result<Row, str> = Ok(Row { id = 1, name = "Ada" });
            print(row.to_json());
            let read: Result<Result<Row, str>, str> = Result::from_json(row.to_json());
            match read {
                Ok(let inner) => match inner {
                    Ok(let value) => print(i"row {value.id} {value.name}"),
                    Err(let reason) => print(i"inner-err {reason}"),
                },
                Err(let reason) => print(i"failed {reason}"),
            }
            // The Err leg carries its own payload type just as well.
            let failed: Result<i32, Row> = Err(Row { id = 9, name = "boom" });
            print(failed.to_json());
        }
        "#,
        "{\"Ok\":[1,2]}\n{\"Ok\":null}\n{\"Ok\":{\"id\":1,\"name\":\"Ada\"}}\nrow 1 Ada\n\
         {\"Err\":{\"id\":9,\"name\":\"boom\"}}\n",
    );
}

/// A104 — decoding is fallible and NEVER crashes (the rule `FromJson`'s own
/// doc states). The SHAPE is checked before the tag is read, deliberately: a
/// tag read is `Object.keys` over the value, and a JSON `null` has no keys, so
/// reading the tag first would throw rather than report. A wrong shape, an
/// unknown tag, and text that is not JSON at all are three decode errors.
#[test]
fn a104_a_malformed_result_document_is_a_decode_error_and_never_a_crash() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::FromJson;
        import std::result::Result::{ self, Err, Ok };
        fun show(outcome: Result<Result<i53, str>, str>): str {
            match outcome {
                Ok(let _decoded) => "decoded-garbage",
                Err(let reason) => i"refused:{reason}",
            }
        }
        fun main() {
            print(show(Result::from_json("null")));          // no keys to read
            print(show(Result::from_json("7")));             // a number is not a variant
            print(show(Result::from_json("[0,7]")));         // kolt's old array shape
            print(show(Result::from_json("{\"Nope\":1}")));  // a tag nothing declares
            print(show(Result::from_json("not json")));      // not a document at all
        }
        "#,
        "refused:expected an object\nrefused:expected an object\nrefused:expected an object\n\
         refused:unknown variant in JSON for enum Result\nrefused:not valid JSON\n",
    );
}

// --- A116: `[derive(Json)]` on an ENUM never crashes on a non-object ---------
//
// A104 gave `std::result::Result` a hand-written shape guard AHEAD of the tag
// read; a DERIVED enum has no such guard and read the tag first, so
// `__json_tag` reached `Object.keys(null)` and threw a `TypeError` out of a
// decode that `FromJson`'s own doc promises can only return `Err` (json.vl,
// "Decoding is fallible and NEVER crashes"). The fix is in the helper rather
// than in the derive: `__json_tag` answers `""` for everything that is not a
// tagged enum, which no variant can be spelled with, so the generated `_` arm
// reports the decode error it was always there to report.
//
// One pin per document shape, because each reaches the helper differently:
// `null` threw, a number reached `Object.keys(3)` (empty) and answered
// `undefined`, an array answered its first INDEX (`"0"`, a tag by accident),
// and `{}` answered `undefined` too. The control below proves the two real
// spellings still decode, so a helper that answered `""` unconditionally would
// not pass this set.

/// The shared fixture: a plain two-variant derived enum and a reporter that
/// prints the decode outcome. `Shape` carries a payload on one variant so the
/// object form is a real `{"Square":…}` document and not only a bare tag.
const A116_DERIVED_ENUM: &str = r#"
        import std::io::print;
        import std::json::{ FromJson, Json };
        [derive(Json)]
        enum Shape {
            Circle,
            Square(i32),
        }
        fun show(text: str): str {
            match Shape::from_json(text) {
                Ok(let shape) => i"decoded:{shape.to_json()}",
                Err(let reason) => i"refused:{reason}",
            }
        }
    "#;

/// A116 — JSON `null` is the crashing case the item was filed for.
#[test]
fn a116_a_derived_enum_refuses_a_null_document_instead_of_throwing() {
    assert_compiles_and_runs(
        &format!("{A116_DERIVED_ENUM}\nfun main() {{ print(show(\"null\")); }}\n"),
        "refused:unknown variant in JSON for enum Shape\n",
    );
}

/// A116 — a NUMBER has no keys at all, so the tag read answered `undefined`.
#[test]
fn a116_a_derived_enum_refuses_a_number_document() {
    assert_compiles_and_runs(
        &format!("{A116_DERIVED_ENUM}\nfun main() {{ print(show(\"7\")); }}\n"),
        "refused:unknown variant in JSON for enum Shape\n",
    );
}

/// A116 — an ARRAY answered its first INDEX as the tag, which is a tag by
/// accident: `["Circle"]` would have decoded through a key that is not a name.
#[test]
fn a116_a_derived_enum_refuses_an_array_document() {
    assert_compiles_and_runs(
        &format!("{A116_DERIVED_ENUM}\nfun main() {{ print(show(\"[\\\"Circle\\\"]\")); }}\n"),
        "refused:unknown variant in JSON for enum Shape\n",
    );
}

/// A116 — an EMPTY object is an object with no tag in it.
#[test]
fn a116_a_derived_enum_refuses_an_empty_object_document() {
    assert_compiles_and_runs(
        &format!("{A116_DERIVED_ENUM}\nfun main() {{ print(show(\"{{}}\")); }}\n"),
        "refused:unknown variant in JSON for enum Shape\n",
    );
}

/// A116's control — both tagged spellings still decode, so the four refusals
/// above are about the shapes and not about the helper having stopped working.
#[test]
fn a116_a_derived_enum_still_decodes_a_bare_tag_and_a_single_key_object() {
    assert_compiles_and_runs(
        &format!(
            "{A116_DERIVED_ENUM}\nfun main() {{ print(show(\"\\\"Circle\\\"\")); \
             print(show(\"{{\\\"Square\\\":3}}\")); }}\n"
        ),
        "decoded:\"Circle\"\ndecoded:{\"Square\":3}\n",
    );
}

/// The sized numeric family (numeric-types.md §5) is Wire, each width riding
/// the visitor lane that holds it exactly — `i8`/`i16` on `i32`, `u8`/`u16` on
/// `u32`, `u53` on `i53`, `f32` on `f64` — so the round trip is exact at both
/// ends of every range. `std::json` has carried the same family for as long as
/// the types existed; `std::wire`'s row stopped at `i53`/`f64`, which is why an
/// unsigned id could not cross (kolt's `store.vl:143` is the report).
#[test]
fn the_sized_numeric_family_round_trips_at_both_ends_of_every_range() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::binary::{ decode_binary, encode_binary };
        import std::json::{ decode_json, encode_json };
        import std::result::Result::{ self, Err, Ok };
        fun main() {
            print(i"i8:{decode_binary<i8>(encode_binary(-128i8)).unwrap_or(0i8)}");
            print(i"u8:{decode_json<u8>(encode_json(255u8)).unwrap_or(0u8)}");
            print(i"i16:{decode_binary<i16>(encode_binary(-32768i16)).unwrap_or(0i16)}");
            print(i"u16:{decode_json<u16>(encode_json(65535u16)).unwrap_or(0u16)}");
            print(i"i53:{decode_json<i53>(encode_json(-9007199254740992i53)).unwrap_or(0i53)}");
            print(i"u53:{decode_binary<u53>(encode_binary(9007199254740992u53)).unwrap_or(0u53)}");
            print(i"f32:{decode_binary<f32>(encode_binary(2.5f32)).unwrap_or(0.0f32)}");
            print(i"f64:{decode_json<f64>(encode_json(0.5)).unwrap_or(0.0)}");
        }
        "#,
        "i8:-128\nu8:255\ni16:-32768\nu16:65535\ni53:-9007199254740992\nu53:9007199254740992\nf32:2.5\nf64:0.5\n",
    );
}

/// And the analyzer's half of the same change: the Wire boundary admits every
/// member of the family, which is what makes the impls above reachable from an
/// `[rpc]` signature. The two lists move together or a payload is admitted with
/// no `describe` to call (or refused with one sitting right there).
#[test]
fn the_wire_boundary_admits_every_sized_scalar_in_an_rpc_signature() {
    assert_compiles(
        r#"
        import std::io::print;
        import std::result::Result::{ self, Err, Ok };
        [service(SizedClient)]
        struct Sized { name: str }
        impl Sized {
            [rpc]
            fun tiny(self, value: i8): u8 { 1u8 }

            [rpc]
            fun narrow(self, value: i16): u16 { 1u16 }

            [rpc]
            fun wide(self, value: i53): u53 { 1u53 }

            [rpc]
            fun real(self, value: f32): f64 { 1.0 }

            [rpc]
            fun fallible(self, id: u53): Result<i53, str> { Err("missing") }
        }
        fun main() { print("sized"); }
        main();
        "#,
    );
}

/// A92: std's `Memo<K: Hashable, V>` — a per-key cache of values made on first
/// ask, and the app's composition tool for "one handle per id".
///
/// Three claims in one run, because they are one behaviour seen from three
/// sides. The MAKER runs once per key and never again while the entry is held
/// (`makes` moves on the first ask and not the second), which is the whole
/// point — memoizing a remote handle is what keeps two views of one row from
/// leasing two mirrors. `forget` puts a key back to unmade, so a value that
/// turned out wrong can be retried without a second mechanism. And the maker
/// is a CLOSURE evaluated at the call site rather than a value passed in, so a
/// maker that reads its caller's ambient scope — the rpc client, an owner —
/// reads the right one; `held_after_forget:false` is the passive `get`
/// agreeing with `len`.
#[test]
fn a_memo_makes_a_value_once_per_key_and_forgets_one_on_request() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::memo::Memo;
        import std::shared::Shared;

        let makes: Shared<i32> = Shared::new(0);
        let widths: Memo<str, usize> = Memo::new();

        fun width_of(word: str): usize {
            makes.write() = makes.read() + 1;
            word.len()
        }

        fun main() {
            print(i"first:{widths.get_or_insert("alpha", || width_of("alpha"))}");
            print(i"again:{widths.get_or_insert("alpha", || width_of("alpha"))}");
            print(i"other:{widths.get_or_insert("be", || width_of("be"))}");
            print(i"makes:{makes.read()} len:{widths.len()}");
            print(i"held:{widths.get("alpha").is_some()}");
            widths.forget("alpha");
            print(i"held_after_forget:{widths.get("alpha").is_some()} len:{widths.len()}");
            print(i"remade:{widths.get_or_insert("alpha", || width_of("alpha"))} makes:{makes.read()}");
            widths.clear();
            print(i"cleared:{widths.len()}");
        }
        main();
        "#,
        "first:5\nagain:5\nother:2\nmakes:2 len:2\nheld:true\nheld_after_forget:false len:1\nremade:5 makes:3\ncleared:0\n",
    );
}

/// B296's own exhibit, in the vocabulary it was found in: a `[service]` struct
/// with TWO exposed `KeyedCell<str, Task>` fields, both `KeyedCell::new([])`.
/// It stopped the build with
/// `internal: a call resolved to 'Keyed's requirement 'key', which has no body`
/// — a `please report this program` over a program that is simply two fields.
/// Neither `[service]` nor `KeyedCell` was load-bearing (a plain struct with
/// two such fields did the same), but this is the spelling the item carries and
/// the one an app writes.
#[test]
fn b296_two_exposed_keyed_cells_seeded_empty_both_compile() {
    assert_compiles(
        r#"
        import std::io::print;
        import std::rpc::KeyedCell;
        import std::wire::Keyed;
        [derive(Wire, PartialEq, Debug)]
        struct Task { id: str, label: str }
        impl Task with Keyed<str> {
            fun key(self): str { self.id }
        }
        [service(StoreClient)]
        struct Store {
            [expose(keyed)] active: KeyedCell<str, Task>,
            [expose(keyed)] done: KeyedCell<str, Task>,
        }
        fun main() {
            let store = Store {
                active = KeyedCell::new([]),
                done = KeyedCell::new([]),
            };
            print("store");
        }
        main();
        "#,
    );
}

/// B296's mixed face, named in the item: `[expose(keyed)]` beside a plain
/// `[expose]`, both cells built empty.
#[test]
fn b296_a_keyed_and_a_plain_exposed_cell_seeded_empty_both_compile() {
    assert_compiles(
        r#"
        import std::io::print;
        import std::reactive::{ Signal, SignalCell };
        import std::rpc::KeyedCell;
        import std::wire::Keyed;
        [derive(Wire, PartialEq, Debug)]
        struct Task { id: str, label: str }
        impl Task with Keyed<str> {
            fun key(self): str { self.id }
        }
        [service(StoreClient)]
        struct Store {
            [expose(keyed)] active: KeyedCell<str, Task>,
            [expose] labels: SignalCell<List<str>>,
        }
        fun main() {
            let store = Store {
                active = KeyedCell::new([]),
                labels = Signal::new([]),
            };
            print("store");
        }
        main();
        "#,
    );
}

/// M66: `Shared::identity` is the language's one answer to "are these two
/// bindings the same cell", and it is LAZY — the number is stamped on the cell
/// the first time anything asks.
///
/// Four claims in one run, because they are one sentence: a second handle to
/// one cell answers the same number (a copied `Shared` is a copied HANDLE, and
/// `identity` is what lets a program say so); two cells built from equal values
/// answer different numbers (it is not derived from the contents); asking twice
/// answers the same number (the stamp is kept, not re-minted); and a cell that
/// is never asked about is never stamped, which is the whole point — every
/// `SignalCell` in the program used to mint one at construction for the rpc
/// runtime's dedup, whether or not anything exposed it.
///
/// The last claim is the one this program cannot see and the CORPUS can: the
/// eleven goldens A92 moved are back at their pre-A92 shape, with no
/// `fresh_id()` in a `SignalCell` constructor and no `__shared_identity` in any
/// program that asks for none.
#[test]
fn shared_identity_is_the_cell_and_is_stamped_on_the_first_ask() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::shared::Shared;

        fun main() {
            let cell: Shared<i32> = Shared::new(7);
            let same = cell;
            let handle = cell.clone();
            let other: Shared<i32> = Shared::new(7);
            print(i"same:{cell.identity() == same.identity()}");
            print(i"clone:{cell.identity() == handle.identity()}");
            print(i"other:{cell.identity() == other.identity()}");
            print(i"stable:{cell.identity() == cell.identity()}");
        }
        main();
        "#,
        "same:true\nclone:true\nother:false\nstable:true\n",
    );
}

/// M66: the identity of a `SignalCell` is its VALUE cell's, and copying the
/// struct copies neither of the two `Shared`s it is made of — so the rpc
/// runtime's dedup (A92) reads the same number for two bindings of one signal
/// and a different one for a second signal holding the same value.
///
/// This is the shape `expose_dynamic` dedups on: a getter two views call
/// answers one cell, and minting a second channel for it would cost a second
/// capability, a second forward and a second copy of every update.
#[test]
fn a_signal_cells_identity_is_its_value_cells_and_survives_a_copy() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::reactive::{ Signal, SignalCell };

        struct Holder { source: SignalCell<i32> }

        fun main() {
            let signal: SignalCell<i32> = Signal::new(1);
            let held = Holder { source = signal };
            let twin: SignalCell<i32> = Signal::new(1);
            print(i"held:{signal.value.identity() == held.source.value.identity()}");
            print(i"twin:{signal.value.identity() == twin.value.identity()}");
        }
        main();
        "#,
        "held:true\ntwin:false\n",
    );
}

// --- I4: `Default` reaches the containers -----------------------------------
//
// `Default`'s implementors were the numeric family (`number.vl`), `str` and
// `bool` (`default.vl`) and `Option<T>` (`option.vl`) — no container at all, so
// a `T: Default` bound could not be met by a `List`, a `Map` or a `Set` and a
// `[derive(Default)]` over a struct holding one had nothing to call. kolt wrote
// `impl Map<type K, type V> with Default` itself (`prefs.vl:100`, under a
// `// FIXME: Implement with std.`). Each impl lives in its own type's module,
// which is the rule `default.vl`'s own comment states and the placement
// `Option`'s follows.

/// The three empty containers answer `default()`, and the value is a real fresh
/// container rather than a shared one: inserting into the map does not change
/// what the next `default()` hands back.
#[test]
fn i4_the_containers_have_a_default_and_it_is_the_empty_one() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::default::Default;
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;
        fun make<T: Default>(): T {
            T::default()
        }
        fun main() {
            let list: List<i32> = make();
            mut map: HashMap<str, i32> = make();
            mut set: HashSet<i32> = make();
            print(i"{list.len()} {map.len()} {set.len()}");
            map.insert("a", 1);
            set.insert(3);
            print(i"{map.len()} {set.len()}");
            let fresh_map: HashMap<str, i32> = make();
            let fresh_set: HashSet<i32> = make();
            print(i"{fresh_map.len()} {fresh_set.len()}");
        }
        "#,
        "0 0 0\n1 1\n0 0\n",
    );
}

/// The other three the item asked to verify were already there, and the pin
/// says so rather than leaving it to a reader: `str` is `""`, `bool` is
/// `false`, `Option<T>` is `None`, and the numeric family is zero.
#[test]
fn i4_the_scalars_and_option_already_had_one() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::default::Default;
        fun make<T: Default>(): T {
            T::default()
        }
        fun main() {
            let text: str = make();
            let flag: bool = make();
            let slot: Option<i32> = make();
            let whole: i32 = make();
            let real: f64 = make();
            print(i"'{text}' {flag} {slot.is_none()} {whole} {real}");
        }
        "#,
        "'' false true 0 0\n",
    );
}

/// The point of the batch: `[derive(Default)]` builds its literal out of
/// `Field::default()` per field, so a struct holding a container was refused at
/// the DERIVE before this — the shape kolt's `prefs.vl` is.
#[test]
fn i4_a_derived_default_admits_a_struct_holding_containers() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash_map::HashMap;
        import std::hash_set::HashSet;
        [derive(Default)]
        struct Prefs {
            names: List<str>,
            seen: HashSet<i32>,
            widths: HashMap<str, i32>,
            label: str,
            collapsed: bool,
            width: i32,
            last: Option<i32>,
        }
        fun main() {
            let prefs = Prefs::default();
            print(i"{prefs.names.len()} {prefs.seen.len()} {prefs.widths.len()}");
            print(i"'{prefs.label}' {prefs.collapsed} {prefs.width} {prefs.last.is_none()}");
        }
        "#,
        "0 0 0\n'' false 0 true\n",
    );
}

/// A `Map`'s and a `Set`'s binder carries the `Hashable` its TYPE declares, so
/// the impls do not widen what either container admits: a key that is not
/// hashable is refused exactly where it was before, at the type.
#[test]
fn i4_the_container_defaults_do_not_widen_what_a_map_key_may_be() {
    assert_fails_with(
        r#"
        import std::io::print;
        import std::default::Default;
        import std::hash_map::HashMap;
        struct Key { id: i32 }
        fun make<T: Default>(): T {
            T::default()
        }
        fun main() {
            let map: HashMap<Key, i32> = make();
            print(map.len());
        }
        "#,
        "Hashable",
    );
}

// --- A118: `std::random::range` is HALF-OPEN ---------------------------------
//
// `docs/std/numbers.md` has said `[low, high)` since the module landed and the
// integer helper implemented `[low, high]` — `Math.floor(rand * (high - low +
// 1)) + low` — so `random::range(1, 7)` answered 7 about one run in eight. R7
// at Order 39's GO: the DOC is the contract, fix the implementation.
//
// The draws below are the pin's instrument. A distribution cannot be asserted
// from one sample, so each case draws over a range small enough that the claim
// is decided by ~2^-N rather than by luck: 400 draws of a two-value range that
// must never answer its bound is red at probability 1 - 2^-400 under the old
// helper, which is a certainty in every sense that matters to a suite. Output
// is a verdict rather than the draws, so the pins are deterministic even
// though the program is not.

/// A118 — the bound itself is NOT in the range. The case the item was filed
/// for, at the tightest range where "inclusive" and "half-open" differ:
/// `[0, 1)` holds exactly one value.
#[test]
fn a118_an_integer_range_never_answers_its_upper_bound() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::random;
        fun main() {
            mut draws = 0;
            mut outside = 0;
            for draws < 400 {
                if random::range(0, 1) != 0 {
                    outside += 1;
                }
                draws += 1;
            }
            print(i"outside:{outside}");
        }
        "#,
        "outside:0\n",
    );
}

/// A118 — and every value BELOW the bound still is, so the fix is not "answer
/// `low`". `[0, 3)` is three values; 400 draws miss one at 3 * (2/3)^400.
#[test]
fn a118_an_integer_range_still_answers_every_value_below_its_bound() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::random;
        fun main() {
            mut seen = [false, false, false];
            mut outside = 0;
            mut draws = 0;
            for draws < 400 {
                let value = random::range(0, 3);
                if value < 0 || value > 2 {
                    outside += 1;
                } else {
                    seen[value.as_usize()] = true;
                }
                draws += 1;
            }
            print(i"outside:{outside} zero:{seen[0]} one:{seen[1]} two:{seen[2]}");
        }
        "#,
        "outside:0 zero:true one:true two:true\n",
    );
}

/// A118 — a DEGENERATE range answers `low`. `[4, 4)` holds nothing, and `low`
/// is the only value there is to answer; the doc says so rather than leaving a
/// reader to find out.
#[test]
fn a118_a_degenerate_integer_range_answers_its_low_bound() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::random;
        fun main() {
            mut draws = 0;
            mut other = 0;
            for draws < 100 {
                if random::range(4, 4) != 4 {
                    other += 1;
                }
                draws += 1;
            }
            print(i"other:{other}");
        }
        "#,
        "other:0\n",
    );
}

/// A118 — the FLOAT arm was already half-open (`Math.random()` is `[0, 1)`), so
/// this is the guard that the two arms now say the same thing about their
/// bounds and keep saying it.
#[test]
fn a118_a_float_range_is_half_open_too() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::random;
        fun main() {
            mut draws = 0;
            mut outside = 0;
            for draws < 400 {
                let value = random::range(0.0, 1.0);
                if value < 0.0 || value >= 1.0 {
                    outside += 1;
                }
                draws += 1;
            }
            print(i"outside:{outside}");
        }
        "#,
        "outside:0\n",
    );
}

// --- FIND (papers-39): the JSON reader enforces the type it is asked to read -
//
// `JsonReader`'s typed reads went straight through the host coercion
// (`Number(x)`, `String(x)`, `Boolean(x)`) over whatever happened to be on the
// value stack, and NEVER poisoned: a JSON string read as an `i32` answered
// `NaN`, `null` answered `0`, `true` answered `1`, `1.5` answered `1.5` typed
// `i32`, and a list SHORTER than what the caller read answered the enclosing
// OBJECT as a number. `failed()` kept answering `None` through all of it, so
// every gate written on it — the `[rpc]` route's `decode_failed`, which does
// consult it — passed, and a malformed frame routed as a well-formed call.
//
// One pin per row of the find's own table, because each reaches the gate
// differently, plus the arity check and a control. The wire does not move:
// only malformed input changes behaviour, which is what the frame-level
// suites (`service_layer`, `reactive_channels`, `rpc_http`) hold.

/// Two `i32`s read out of one JSON list — the find's own shape, with `rpc`
/// taken out of it. Answers either what it read or the first decode failure.
const JSON_READER_TWO: &str = r#"
        import std::io::print;
        import std::json::json_codec;
        import std::wire::{ Frame, Wire };
        fun read_two(text: str): str {
            let codec = json_codec();
            mut deserializer = (codec.reader)(Frame::Text(text));
            (deserializer.begin_struct)();
            (deserializer.field)("args");
            let _arity = (deserializer.begin_list)();
            let left: i32 = i32::rebuild(&mut deserializer);
            let right: i32 = i32::rebuild(&mut deserializer);
            match (deserializer.failed)() {
                Some(let reason) => i"refused:{reason}",
                None => i"read:{left},{right}",
            }
        }
    "#;

/// The control, and it comes first: a well-formed document still reads.
#[test]
fn the_json_reader_still_reads_a_well_formed_list() {
    assert_compiles_and_runs(
        &format!(
            "{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[1,2]}}\")); }}\n"
        ),
        "read:1,2\n",
    );
}

/// A SHORT list: the second read runs past the list into the request object,
/// which used to answer `NaN` unpoisoned. This is the row the find opened on.
#[test]
fn the_json_reader_refuses_a_list_shorter_than_the_reads() {
    assert_compiles_and_runs(
        &format!(
            "{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[1]}}\")); }}\n"
        ),
        "refused:expected a number, found an object\n",
    );
}

/// An EMPTY list — the `args: []` an arbitrary HTTP caller sends.
#[test]
fn the_json_reader_refuses_an_empty_list_where_a_value_is_read() {
    assert_compiles_and_runs(
        &format!("{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[]}}\")); }}\n"),
        "refused:expected a number, found an object\n",
    );
}

/// A STRING where a number is read: `Number("x")` is `NaN`.
#[test]
fn the_json_reader_refuses_a_string_where_a_number_is_read() {
    assert_compiles_and_runs(
        &format!(
            "{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[\\\"x\\\",2]}}\")); }}\n"
        ),
        "refused:expected a number, found a string\n",
    );
}

/// `null` where a number is read: `Number(null)` is `0`, which is a value the
/// caller never sent.
#[test]
fn the_json_reader_refuses_a_null_where_a_number_is_read() {
    assert_compiles_and_runs(
        &format!(
            "{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[null,2]}}\")); }}\n"
        ),
        "refused:expected a number, found null\n",
    );
}

/// `true` where a number is read: `Number(true)` is `1`.
#[test]
fn the_json_reader_refuses_a_boolean_where_a_number_is_read() {
    assert_compiles_and_runs(
        &format!(
            "{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[true,2]}}\")); }}\n"
        ),
        "refused:expected a number, found a boolean\n",
    );
}

/// A FRACTION where an integer is read — the wrong kind wearing the right one:
/// `1.5` is a JSON number, and `1.5` typed `i32` is a value outside its type.
#[test]
fn the_json_reader_refuses_a_fraction_where_an_integer_is_read() {
    assert_compiles_and_runs(
        &format!(
            "{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":[1.5,2]}}\")); }}\n"
        ),
        "refused:expected a whole number, found 1.5\n",
    );
}

/// And the same rule on the unsigned lane, where the value out of its type is
/// a negative one.
#[test]
fn the_json_reader_refuses_a_negative_number_where_an_unsigned_is_read() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::json_codec;
        import std::wire::{ Frame, Wire };
        fun main() {
            let codec = json_codec();
            mut deserializer = (codec.reader)(Frame::Text("{\"args\":[-1]}"));
            (deserializer.begin_struct)();
            (deserializer.field)("args");
            let _arity = (deserializer.begin_list)();
            let only: u32 = u32::rebuild(&mut deserializer);
            match (deserializer.failed)() {
                Some(let reason) => print(i"refused:{reason}"),
                None => print(i"read:{only}"),
            }
        }
        "#,
        "refused:expected a non-negative number, found -1\n",
    );
}

/// The OPENERS take the same gate. A document whose `args` is not a list at
/// all used to walk into `elements()` on a non-array and read indices off it.
#[test]
fn the_json_reader_refuses_a_non_list_where_a_list_is_opened() {
    assert_compiles_and_runs(
        &format!("{JSON_READER_TWO}\nfun main() {{ print(read_two(\"{{\\\"args\\\":7}}\")); }}\n"),
        "refused:expected an array, found a number\n",
    );
}

/// And a struct read of a document that is not an object at all. This one was
/// not merely wrong: `has_json_field` is `Object.hasOwn`, which THROWS on
/// `null`, so a `null` frame took the process rather than reporting — against
/// the same never-crash contract A116 closed on the derive side.
#[test]
fn the_json_reader_refuses_a_null_document_where_a_field_is_read() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::json_codec;
        import std::wire::{ Frame, Wire };
        fun main() {
            let codec = json_codec();
            mut deserializer = (codec.reader)(Frame::Text("null"));
            (deserializer.begin_struct)();
            (deserializer.field)("args");
            match (deserializer.failed)() {
                Some(let reason) => print(i"refused:{reason}"),
                None => print("read"),
            }
        }
        "#,
        "refused:expected an object, found null\n",
    );
}

/// The ARITY check: a list LONGER than what the caller reads used to leave its
/// tail on the value stack, where whatever read next took an element of it
/// instead of the value it asked for. `end_list` is where that is caught — a
/// caller that never closes its list (`std::rpc::open_request` leaves the
/// argument list open for the route to pull from) simply never reaches it.
#[test]
fn the_json_reader_refuses_a_list_longer_than_the_reads_at_its_close() {
    let program = |document: &str| {
        format!(
            r#"
        import std::io::print;
        import std::json::json_codec;
        import std::wire::{{ Frame, Wire }};
        fun main() {{
            let codec = json_codec();
            mut deserializer = (codec.reader)(Frame::Text("{document}"));
            (deserializer.begin_struct)();
            (deserializer.field)("args");
            let _arity = (deserializer.begin_list)();
            let only: i32 = i32::rebuild(&mut deserializer);
            (deserializer.end_list)();
            match (deserializer.failed)() {{
                Some(let reason) => print(i"refused:{{reason}}"),
                None => print(i"read:{{only}}"),
            }}
        }}
        "#
        )
    };
    assert_compiles_and_runs(&program("{\\\"args\\\":[1]}"), "read:1\n");
    assert_compiles_and_runs(
        &program("{\\\"args\\\":[1,2]}"),
        "refused:a list had 1 element(s) left unread\n",
    );
}

// --- B373: the scalar `FromJson` impls take the integer lanes' value check ---
//
// 2321790e gave the typed READER a whole-number rule and a non-negative rule
// (`JsonReader::expect_integer`), and the scalar `from_json`/`from_json_value`
// entry points went on parsing the document and handing the number through:
// `i32::from_json("1.5")` answered `Ok(1.5)` — a value typed `i32` that is not
// an integer — and `u32::from_json("-1")` answered `Ok(-1)`. One lane read two
// ways, which is the shape of every hole in this file's history; the two now
// share one predicate (`integer_lane_failure`).
//
// The derives ride on this: a `[derive(Json)]` field of type `i32` decodes
// through `i32::from_json_value`, so a struct field is gated by the same rule.

/// A fraction where an `i32` is asked for.
#[test]
fn b373_the_scalar_i32_from_json_refuses_a_fraction() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::FromJson;
        fun main() {
            match i32::from_json("1.5") {
                Ok(let value) => print(i"read:{value}"),
                Err(let reason) => print(i"refused:{reason}"),
            }
        }
        "#,
        "refused:expected a whole number, found 1.5\n",
    );
}

/// A negative where a `u32` is asked for.
#[test]
fn b373_the_scalar_u32_from_json_refuses_a_negative() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::FromJson;
        fun main() {
            match u32::from_json("-1") {
                Ok(let value) => print(i"read:{value}"),
                Err(let reason) => print(i"refused:{reason}"),
            }
        }
        "#,
        "refused:expected a non-negative number, found -1\n",
    );
}

/// The kind gate that was already there still fires, and still says what it
/// said: the lane check is an addition, not a replacement.
#[test]
fn b373_the_scalar_i32_from_json_still_refuses_a_string_by_kind() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::FromJson;
        fun main() {
            match i32::from_json("\"x\"") {
                Ok(let value) => print(i"read:{value}"),
                Err(let reason) => print(i"refused:{reason}"),
            }
        }
        "#,
        "refused:expected a number\n",
    );
}

/// A DERIVED type's field takes the same rule, because the derive decodes each
/// field through its type's `from_json_value` — which is the reason this is
/// worth closing rather than a curiosity about a scalar entry point.
#[test]
fn b373_a_derived_json_field_refuses_a_fraction_in_an_integer_lane() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::{ FromJson, Json };
        [derive(Json)]
        struct Row {
            count: i32,
        }
        fun main() {
            match Row::from_json("{\"count\":1.5}") {
                Ok(let row) => print(i"read:{row.count}"),
                Err(let reason) => print(i"refused:{reason}"),
            }
        }
        "#,
        "refused:expected a whole number, found 1.5\n",
    );
}

/// The controls, and they come last so a passing run proves the lanes still
/// READ rather than that they stopped: a whole number, a negative one in the
/// signed lane, and a fraction in the float lane, which has no such rule.
#[test]
fn b373_the_scalar_lanes_still_read_what_they_are_for() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::json::FromJson;
        fun main() {
            print(i"i32:{i32::from_json(\"42\").unwrap_or(0)}");
            print(i"i32:{i32::from_json(\"-7\").unwrap_or(0)}");
            print(i"u32:{u32::from_json(\"9\").unwrap_or(0u32)}");
            print(i"f64:{f64::from_json(\"1.5\").unwrap_or(0.0)}");
        }
        "#,
        "i32:42\ni32:-7\nu32:9\nf64:1.5\n",
    );
}

// --- N117: the BINARY reader's kind-mismatch audit ---------------------------
//
// 2321790e closed the class on the JSON reader — a typed read that never
// poisoned on the wrong kind or a short list. The binary codec is the other
// codec, and the audit is the same one. Most of its shapes were already held:
// the format is schema-ORDERED, so there is no kind on the wire to mismatch,
// `expect(count)` refuses a read past the buffer, `read_length` refuses a
// prefix longer than the frame (which is what bounds a hostile list COUNT — a
// list cannot be read past its declared count, because the count is what the
// generated rebuild loops on), and an unknown variant tag is poisoned by the
// derive's own fallback arm, shared with JSON.
//
// Three were not, and each is a byte the writer never emits being read as
// something the schema says is there: an `Option` marker that is neither 0 nor
// 1 (any non-zero read as "present", so the value was taken one byte on — a
// shifted read of whatever followed), a `bool` byte that is neither (read as
// `true`), and a frame LONGER than the value it declares (a prefix read as the
// whole, so a caller got a value that was never sent). Each answers a reason
// naming both sides, as the JSON reader's do.

/// The fixture: a two-field Wire type whose bytes are `[marker][i32][bool]`,
/// with one byte of the encoding replaced. `at` is an index into the frame.
fn binary_reader_program(mutation: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::binary::{{ decode_binary, encode_binary }};
        import std::bytes::Bytes;
        [derive(Wire)]
        struct Flagged {{
            tag: Option<i32>,
            on: bool,
        }}
        fun show(bytes: Bytes): str {{
            let back: Result<Flagged, str> = decode_binary(bytes);
            match back {{
                Ok(let value) => i"read:{{value.tag.is_some()}},{{value.on}}",
                Err(let reason) => i"refused:{{reason}}",
            }}
        }}
        fun with_byte(bytes: Bytes, at: usize, value: i32): Bytes {{
            let copy = Bytes::alloc(bytes.len());
            copy.copy_into(bytes, 0);
            copy.set(at, value);
            copy
        }}
        fun main() {{
            let good = encode_binary(Flagged {{ tag = Some(7), on = true }});
            {mutation}
        }}
        "#
    )
}

/// The control, first: a well-formed frame still round-trips.
#[test]
fn n117_the_binary_reader_still_reads_a_well_formed_frame() {
    assert_compiles_and_runs(
        &binary_reader_program("print(show(good));"),
        "read:true,true\n",
    );
}

/// An `Option` marker byte that is neither 0 nor 1.
#[test]
fn n117_the_binary_reader_refuses_an_option_marker_that_is_neither_zero_nor_one() {
    assert_compiles_and_runs(
        &binary_reader_program("print(show(with_byte(good, 0, 7)));"),
        "refused:expected an Option marker (0 or 1), found 7\n",
    );
}

/// A `bool` byte that is neither 0 nor 1 — the last byte of this encoding.
#[test]
fn n117_the_binary_reader_refuses_a_boolean_byte_that_is_neither_zero_nor_one() {
    assert_compiles_and_runs(
        &binary_reader_program("print(show(with_byte(good, good.len() - 1, 5)));"),
        "refused:expected a boolean (0 or 1), found 5\n",
    );
}

/// A frame LONGER than the value it declares: the binary twin of the JSON
/// reader's unread-element check.
#[test]
fn n117_the_binary_reader_refuses_a_frame_with_bytes_left_unread() {
    assert_compiles_and_runs(
        &binary_reader_program(
            "let longer = Bytes::alloc(good.len() + 2);\n\
             longer.copy_into(good, 0);\n\
             print(show(longer));",
        ),
        "refused:frame has 2 byte(s) left unread\n",
    );
}

/// And the shape that was already held, pinned so the audit's own claim is
/// checked rather than asserted: a truncated frame is a decode failure.
#[test]
fn n117_the_binary_reader_refuses_a_truncated_frame() {
    assert_compiles_and_runs(
        &binary_reader_program("print(show(good.slice(0, good.len() - 1)));"),
        "refused:unexpected end of frame\n",
    );
}

/// A string whose length prefix claims more than the frame holds — the other
/// shape the audit names, over a type whose encoding is a length-prefixed
/// string. The prefix is the first four bytes, little-endian.
#[test]
fn n117_the_binary_reader_refuses_a_string_length_past_the_frame() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::binary::{ decode_binary, encode_binary };
        import std::bytes::Bytes;
        fun main() {
            let good = encode_binary("ada");
            let copy = Bytes::alloc(good.len());
            copy.copy_into(good, 0);
            copy.set(0, 200);
            let back: Result<str, str> = decode_binary(copy);
            match back {
                Ok(let value) => print(i"read:{value}"),
                Err(let reason) => print(i"refused:{reason}"),
            }
        }
        "#,
        "refused:length prefix exceeds frame\n",
    );
}

#[test]
fn a_fractional_list_index_is_refused_at_the_subscript() {
    // The reported program, whole: it checked clean and died at
    // `found.len()` with `Cannot read properties of undefined`.
    assert_fails_with(
        r#"
        import std::io::print;

        fun main() {
            let xs: List<str> = ["a", "b"];
            let at: f64 = 1.5;
            let found: str = xs[at];
            print(i"{found.len()}");
        }
        "#,
        "an index must be a `usize`, and this one is `f64`",
    );
}

#[test]
fn a_str_list_index_is_refused_at_the_subscript() {
    assert_fails_with(
        r#"
        import std::io::print;

        fun main() {
            let xs: List<str> = ["a", "b"];
            print(xs["a"]);
        }
        "#,
        "an index must be a `usize`, and this one is `str`",
    );
}

#[test]
fn a_bool_list_index_is_refused_at_the_subscript() {
    assert_fails_with(
        r#"
        import std::io::print;

        fun main() {
            let xs: List<str> = ["a", "b"];
            print(xs[true]);
        }
        "#,
        "an index must be a `usize`, and this one is `bool`",
    );
}

#[test]
fn the_subscript_write_form_checks_its_index_too() {
    // `xs[k] = v` is the same `Expr::Index`, and it was accepted as readily.
    assert_fails_with(
        r#"
        fun main() {
            mut xs: List<str> = ["a", "b"];
            xs["k"] = "v";
        }
        "#,
        "an index must be a `usize`, and this one is `str`",
    );
}

#[test]
fn a_fixed_array_index_is_checked_at_the_same_position() {
    assert_fails_with(
        r#"
        import std::io::print;

        fun main() {
            let xs: [i32; 3] = [1, 2, 3];
            let at: f64 = 0.5;
            print(xs[at]);
        }
        "#,
        "an index must be a `usize`, and this one is `f64`",
    );
}

#[test]
fn an_i32_index_still_reads_a_list_an_array_and_a_write() {
    // The control, and the reason the check is exactly `usize`: every spelling
    // that worked goes on working — a literal, a `usize` binding, a loop
    // counter, a fixed array, and the write form.
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        fun main() {
            mut xs: List<str> = ["a", "b", "c"];
            let at: usize = 1;
            print(xs[0]);
            print(xs[at]);
            xs[2] = "z";
            print(xs[2]);
            let fixed: [i32; 3] = [4, 5, 6];
            print(fixed[at]);
            mut total = 0;
            mut index = 0;
            for _slot in fixed {
                total += fixed[index];
                index += 1;
            }
            print(total);
        }
        "#,
        "a\nb\nz\n5\n15\n",
    );
}

// --- A126: `Display` on the sized numeric family ------------------------------
//
// `display.vl` implemented `Display` for `str`, `i32`, `f64`, `bool`, `u32` and
// `BigInt` only, so a `T: Display` bound refused every sized width while
// interpolation of the same value worked (index-type.md §12 F-f). One pin per
// width, each THROUGH the bound — interpolation alone never asked the trait.
// The item named `i64`/`u64`, which are not types (renamed to `i53`/`u53`,
// numeric-types.md §3); the width it missed is `f32`.

#[track_caller]
fn assert_displays_through_a_bound(type_name: &str, literal: &str, expected: &str) {
    let source = format!(
        r#"
        import std::{{ io::print, display::{{ Display, format }} }};

        fun show<T: Display>(value: T): str {{
            value.to_string()
        }}

        fun main() {{
            let value: {type_name} = {literal};
            print(show(value));
            print(format(value));
            let values: List<{type_name}> = [value, value];
            print(values.join("|"));
        }}
        "#
    );
    assert_compiles_and_runs(
        &source,
        &format!("{expected}\n{expected}\n{expected}|{expected}\n"),
    );
}

#[test]
fn a126_i8_displays_through_a_bound() {
    assert_displays_through_a_bound("i8", "-5i8", "-5");
}

#[test]
fn a126_u8_displays_through_a_bound() {
    assert_displays_through_a_bound("u8", "200u8", "200");
}

#[test]
fn a126_i16_displays_through_a_bound() {
    assert_displays_through_a_bound("i16", "-300i16", "-300");
}

#[test]
fn a126_u16_displays_through_a_bound() {
    assert_displays_through_a_bound("u16", "65535u16", "65535");
}

#[test]
fn a126_i53_displays_through_a_bound() {
    assert_displays_through_a_bound("i53", "-9007199254740992i53", "-9007199254740992");
}

#[test]
fn a126_u53_displays_through_a_bound() {
    assert_displays_through_a_bound("u53", "9007199254740992u53", "9007199254740992");
}

#[test]
fn a126_f32_displays_through_a_bound() {
    assert_displays_through_a_bound("f32", "1.5f32", "1.5");
}

/// I7: `Memo::get_or` is `get_or_insert` now, and the old name stays one
/// release as a `[deprecated]` alias (E224's rule for functions) — it still
/// answers, and it warns at the name with the steer.
#[test]
fn i7_memo_get_or_is_a_deprecated_alias_of_get_or_insert() {
    assert_warns_spanning(
        r#"
        import std::memo::Memo;

        let widths: Memo<str, usize> = Memo::new();

        fun main() {
            let held = widths.get_or("alpha", || 5usize);
        }
        "#,
        "get_or",
        "`get_or` is deprecated; use get_or_insert(key, make)",
    );
}

/// I8: `Shared<Option<T>>::get_or_insert(make)` — a miss makes once and
/// stores, a hit makes nothing, and what the cell holds afterwards is what was
/// answered.
#[test]
fn i8_an_optional_cell_is_filled_once_by_get_or_insert() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::shared::Shared;

        let makes: Shared<i32> = Shared::new(0);
        let slot: Shared<Option<str>> = Shared::new(None);

        fun make(): str {
            makes.write() += 1;
            i"made-{makes.read()}"
        }

        fun main() {
            print(i"miss:{slot.get_or_insert(|| make())}");
            print(i"hit:{slot.get_or_insert(|| make())}");
            print(i"held:{slot.read().unwrap_or("-")} makes:{makes.read()}");
            slot.write() = Some("preset");
            print(i"preset:{slot.get_or_insert(|| make())} makes:{makes.read()}");
        }
        main();
        "#,
        "miss:made-1\nhit:made-1\nheld:made-1 makes:1\npreset:preset makes:1\n",
    );
}

// --- B416: `[derive(Wire)]`'s locals are hygienic ------------------------------
//
// The rebuild bound each field to a local spelled like the FIELD, so a field
// named `deserializer` (or any name the expansion itself uses) shadowed the
// parameter every later read went through: five errors inside code the author
// never wrote. The locals take the `__` prefix the expansions reserve.

#[test]
fn b416_a_field_named_like_the_expansions_own_bindings_round_trips() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "import std::wire::Wire;\n",
            "import std::binary::{ encode_binary, decode_binary };\n",
            "[derive(Wire)]\n",
            "struct Tricky {\n",
            "\tdeserializer: i32,\n",
            "\tserializer: str,\n",
            "\trebuilt: i32,\n",
            "\tvalue: List<i32>,\n",
            "}\n",
            "fun main() {\n",
            "\tlet t = Tricky { deserializer = 1, serializer = \"s\", rebuilt = 2, value = [3, 4] };\n",
            "\tmatch decode_binary<Tricky>(encode_binary(t)) {\n",
            "\t\tOk(let back) => print(i\"{back.deserializer} {back.serializer} {back.rebuilt} {back.value.len()}\"),\n",
            "\t\tErr(let error) => print(error),\n",
            "\t}\n",
            "}\n",
        ),
        "1 s 2 2\n",
    );
}

// --- A150: `TransientState::map`, `and_then`, `zip` -----------------------------
//
// Every consumer of a transient re-matched its five arms to change the value it
// carries (kolt wrote a `map_state` of its own). The three combinators keep the
// arm and move the value; each arm is pinned.

const A150_SHOW: &str = concat!(
    "import std::io::print;\n",
    "import std::reactive::transient::TransientState;\n",
    "\n",
    "fun show(state: TransientState<i32, str>): str {\n",
    "\tmatch state {\n",
    "\t\tTransientState::Pending => \"Pending\",\n",
    "\t\tTransientState::Ready(let v) => i\"Ready({v})\",\n",
    "\t\tTransientState::Refreshing(let v) => i\"Refreshing({v})\",\n",
    "\t\tTransientState::Failed(let e, let stale) => match stale {\n",
    "\t\t\tSome(let v) => i\"Failed({e}, {v})\",\n",
    "\t\t\tNone => i\"Failed({e})\",\n",
    "\t\t},\n",
    "\t\tTransientState::Absent => \"Absent\",\n",
    "\t}\n",
    "}\n",
    "\n",
);

/// `map` transforms every value the state holds — a `Refreshing`'s and a
/// `Failed`'s stale one included — and keeps the arm.
#[test]
fn a150_transient_state_map_keeps_the_arm_and_moves_every_value() {
    let source = format!(
        "{A150_SHOW}{}",
        concat!(
            "fun main() {\n",
            "\tlet states: List<TransientState<i32, str>> = [\n",
            "\t\tTransientState::Pending,\n",
            "\t\tTransientState::Ready(1),\n",
            "\t\tTransientState::Refreshing(2),\n",
            "\t\tTransientState::Failed(\"x\", Some(3)),\n",
            "\t\tTransientState::Failed(\"y\", None),\n",
            "\t\tTransientState::Absent,\n",
            "\t];\n",
            "\tfor state in states {\n",
            "\t\tprint(show(state.map(|v| v * 10)));\n",
            "\t}\n",
            "}\n",
        )
    );
    assert_compiles_and_runs(
        &source,
        "Pending\nReady(10)\nRefreshing(20)\nFailed(x, 30)\nFailed(y)\nAbsent\n",
    );
}

/// `and_then` lets the value decide the state: the transient-of-a-maybe read as
/// a transient that can be absent (kolt's `Channel::find`), with a refresh's
/// `Ready`/`Absent` read as `Refreshing`/`Pending`, a failure's stale value
/// passed through `next`, and an inner failure standing.
#[test]
fn a150_transient_state_and_then_lets_the_value_decide_the_state() {
    let source = format!(
        "{A150_SHOW}{}",
        concat!(
            "fun found(maybe: Option<i32>): TransientState<i32, str> {\n",
            "\tmatch maybe {\n",
            "\t\tSome(let v) => if v < 0 { TransientState::Failed(\"neg\", None) } else { TransientState::Ready(v) },\n",
            "\t\tNone => TransientState::Absent,\n",
            "\t}\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet states: List<TransientState<Option<i32>, str>> = [\n",
            "\t\tTransientState::Pending,\n",
            "\t\tTransientState::Ready(Some(1)),\n",
            "\t\tTransientState::Ready(None),\n",
            "\t\tTransientState::Refreshing(Some(2)),\n",
            "\t\tTransientState::Refreshing(None),\n",
            "\t\tTransientState::Refreshing(Some(-1)),\n",
            "\t\tTransientState::Failed(\"x\", Some(Some(3))),\n",
            "\t\tTransientState::Failed(\"y\", Some(None)),\n",
            "\t\tTransientState::Absent,\n",
            "\t];\n",
            "\tfor state in states {\n",
            "\t\tprint(show(state.and_then(|maybe| found(maybe))));\n",
            "\t}\n",
            "}\n",
        )
    );
    assert_compiles_and_runs(
        &source,
        concat!(
            "Pending\nReady(1)\nAbsent\nRefreshing(2)\nPending\nFailed(neg)\n",
            "Failed(x, 3)\nFailed(y)\nAbsent\n",
        ),
    );
}

/// `zip` is the pair while both hold a value, and otherwise the arm that says
/// the most about why not: `Failed` (this one's error first, with the pair of
/// latest values — none when a side is absent), then `Absent`, then `Pending`,
/// then `Refreshing`.
#[test]
fn a150_transient_state_zip_pairs_two_states_by_precedence() {
    let source = format!(
        "{A150_SHOW}{}",
        concat!(
            "fun pair(a: TransientState<i32, str>, b: TransientState<i32, str>): str {\n",
            "\tshow(a.zip(b).map(|(x, y)| x * 10 + y))\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tprint(pair(TransientState::Ready(1), TransientState::Ready(2)));\n",
            "\tprint(pair(TransientState::Ready(1), TransientState::Refreshing(2)));\n",
            "\tprint(pair(TransientState::Refreshing(1), TransientState::Pending));\n",
            "\tprint(pair(TransientState::Pending, TransientState::Absent));\n",
            "\tprint(pair(TransientState::Absent, TransientState::Failed(\"b\", Some(2))));\n",
            "\tprint(pair(TransientState::Failed(\"a\", Some(1)), TransientState::Failed(\"b\", Some(2))));\n",
            "\tprint(pair(TransientState::Ready(1), TransientState::Failed(\"b\", None)));\n",
            "}\n",
        )
    );
    assert_compiles_and_runs(
        &source,
        concat!(
            "Ready(12)\nRefreshing(12)\nPending\nAbsent\nFailed(b)\n",
            "Failed(a, 12)\nFailed(b)\n",
        ),
    );
}

// --- A158: `List::push_many(items)` -----------------------------------------

#[test]
fn a158_push_many_appends_a_list_an_iterator_and_a_set_in_order() {
    // Whatever `for` walks: another list (taken directly), any iterator (an
    // adapter chain), and a `HashSet`, in its insertion order — appended in
    // order, after what the list already held.
    assert_compiles_and_runs(
        r#"
        import std::hash_set::HashSet;
        import std::io::print;
        import std::iterator::Iterator;

        fun main() {
            mut xs = [1, 2];
            xs.push_many([3, 4]);
            xs.push_many([5, 6].iter().map(|x| x * 10));
            mut set: HashSet<i32> = HashSet::new();
            set.insert(8);
            set.insert(7);
            xs.push_many(set);
            mut out = "";
            for x in xs {
                out = out + i"{x} ";
            }
            print(out);
        }

        main();
        "#,
        "1 2 3 4 50 60 8 7 \n",
    );
}

#[test]
fn a158_push_many_takes_the_run_whole_before_it_appends() {
    // `own items`: a list pushed onto itself appends a copy of itself as it
    // stood, not a walk that chases its own growth; the argument's binding is
    // not the receiver's, so the source list is untouched.
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        fun main() {
            mut xs = [1, 2, 3];
            xs.push_many(xs);
            print(xs.len());
            let source = [9];
            mut ys: List<i32> = [];
            ys.push_many(source);
            ys.push(10);
            print(i"{source.len()} {ys.len()}");
        }

        main();
        "#,
        "6\n1 2\n",
    );
}

#[test]
fn a158_push_many_of_an_empty_run_appends_nothing() {
    // An empty list and an exhausted iterator are runs of nothing.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::iterator::Iterator;

        fun main() {
            mut names = ["a"];
            let none: List<str> = [];
            names.push_many(none);
            names.push_many(["b", "c"].iter().filter(|name| name == "z"));
            print(names.len());
        }

        main();
        "#,
        "1\n",
    );
}

/// A161 (array-lengths.md S5): a fixed array is `Items<T>` at every length, so
/// `push_many` takes one — whole, in order, of any length (zero included).
/// Refused before: "'[i32; 3]' does not implement trait 'Items<i32>'".
#[test]
fn a161_push_many_takes_a_fixed_array_of_any_length() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        fun main() {
            mut xs = [1];
            let three: [i32; 3] = [2, 3, 4];
            let one: [i32; 1] = [5];
            let none: [i32; 0] = [];
            xs.push_many(three);
            xs.push_many(one);
            xs.push_many(none);
            mut out = "";
            for x in xs {
                out = out + i"{x} ";
            }
            print(out);
            print(three.len());
        }

        main();
        "#,
        "1 2 3 4 5 \n3\n",
    );
}
/// B559: a WRITTEN nested handle assimilates as a formed one does. A task of a
/// task does not exist at run time (the host adopts a task's result), and
/// `assimilated_task_payload` normalized every handle the solver FORMS; the
/// written annotation kept its two layers, so `async fun deeper():
/// Task<Task<str>> { async { async { "s" } } }` was refused "Expected
/// Task<Task<str>>, but got Task<str>". Written at a return, a `let` and a
/// parameter, each now IS `Task<..>` of the innermost payload.
#[test]
fn b559_a_written_nested_task_is_the_inner_task() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::task::Task;

        async fun deeper(): Task<Task<str>> { async { async { "s" } } }
        async fun take(t: Task<Task<i32>>): i32 {
            let v: i32 = await t;
            v + 1
        }

        async fun main() {
            let t: Task<Task<i32>> = async { 1 };
            let v: i32 = await t;
            print(v);
            print(take(async { 41 }));
            let s: str = deeper();
            print(s);
        }

        main();
        "#,
        "1\n42\ns\n",
    );
}

// === B618: `async e` is always `Task<T>` ======================================
//
// `promise_struct_id` and `task_struct_id` were both registered, and the async
// value took `Task` only when `std::task` had loaded — so a program that never
// imported it typed `async work()` as `Promise<i32>`, an annotation to that
// effect checked clean, and hover, annotations and the native backend's
// host-handle rules saw two types for one expression. `std::task` is always
// loaded now (`ALWAYS_LOADED_STD`), like the other lang-item homes.

/// The premise, inverted: without `import std::task`, `async work()` is a
/// `Task<i32>` — a `Promise<i32>` annotation is refused.
#[test]
fn b618_an_async_call_is_a_task_without_importing_std_task() {
    assert_fails_with(
        r#"
        fun work(): i32 {
            1
        }

        fun main() {
            let again: Promise<i32> = async work();
        }
        "#,
        "Task<i32>",
    );
}

/// And it runs: the handle awaits to the value, and `Task` names it in an
/// annotation, with no import of `std::task` in the program.
#[test]
fn b618_a_task_needs_no_import_to_be_annotated_or_awaited() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;

        fun work(): i32 {
            7
        }

        fun main() {
            let handle: Task<i32> = async work();
            print(await handle);
        }
        "#,
        "7\n",
    );
}

// --- M165: an `Option` landing at `any` is its payload or nothing ------------
//
// `Program::any_option_coercions` records where an `Option` lands at an `any`
// position and the JS emitter unwraps it there (`__any_option`), as the native
// backend's `Any::from` does. Each landing the analyzer reaches by a different
// road gets its own pin: a vilan function's `any` parameter (the inference
// seam), a `List<any>` literal's element (the literal arm, which does not seed
// the expectation into its elements), `push` onto a `List<any>` (the receiver's
// binder, which the call's own substitution rebinds to the argument), and an
// annotated `let`; and the two exemptions — `print`'s and an external's direct
// `any` parameter take the value as it is.

#[test]
fn m165_an_option_at_a_vilan_functions_any_parameter_is_its_payload() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun shown(value: any) {
            print(value);
        }
        fun main() {
            let some: Option<i32> = Some(1);
            let none: Option<str> = None;
            let deep: Option<Option<i32>> = Some(Some(2));
            let hollow: Option<Option<i32>> = Some(None);
            shown(some);
            shown(none);
            shown(deep);
            shown(hollow);
            shown(Some("built"));
        }
        "#,
        "1\nnull\n2\nnull\nbuilt\n",
    );
}

#[test]
fn m165_a_list_any_element_push_and_annotated_let_unwrap_an_option() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun shown(values: List<any>) {
            for value in values {
                print(value);
            }
        }
        fun main() {
            let some: Option<i32> = Some(3);
            let none: Option<i32> = None;
            shown([some, none, if true { some } else { none }]);
            mut pushed: List<any> = [];
            pushed.push(some);
            pushed.push(none);
            shown(pushed);
            let held: any = some;
            shown([held]);
        }
        "#,
        "3\nnull\n3\n3\nnull\n3\n",
    );
}

#[test]
fn m165_print_and_an_externals_any_parameter_take_the_option_as_it_is() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::hash::canonical_hash;
        [extern("JSON.stringify")]
        external fun stringify(value: any): str;
        fun main() {
            let some: Option<i32> = Some(4);
            print(some);
            print(stringify(some));
            print(canonical_hash(some) == canonical_hash(4));
        }
        "#,
        "Some(4)\n[0,4]\nfalse\n",
    );
}

/// M165's rpc half: an `[rpc]` body that THROWS answers its call with a `Remote`
/// error naming the method and the message — the client's awaited call is
/// rejected, never parked forever — the service answers the next call as
/// before, and the server's log keeps a line about the throw (on stderr, as the
/// task's own failure line was). On the base the handler's task died with
/// `unhandled task error (spawned in …)` and the client heard nothing.
#[test]
fn m165_an_rpc_body_that_throws_answers_its_call_and_the_log_keeps_a_line() {
    let (stdout, stderr, code) = compile_and_run_status(
        r#"
import std::io::{ panic, print };
import std::json::json_codec;
import std::result::Result::{ Err, Ok };
import std::rpc::{ DuplexTransport, local_rpc };

[service(CounterClient)]
struct Counter {}

impl Counter {
    [rpc]
    fun add(self, a: i32, b: i32): i32 {
        a + b
    }

    [rpc]
    fun explode(self, why: str): i32 {
        panic(why);
        0
    }
}

fun main() {
    let transport = local_rpc(Counter {}.dispatcher().into_protocol(json_codec()));
    let client = CounterClient { transport, codec = json_codec() };
    print(i"add: {client.add(2, 3).debug()}");
    print(i"explode: {client.explode("boom").debug()}");
    print(i"add again: {client.add(4, 5).debug()}");
}
main();
"#,
    );
    assert_eq!(
        code, 0,
        "the program runs to its end:\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert_eq!(
        stdout,
        "add: Ok(5)\nexplode: Err(RpcError::Remote(\"`explode` threw: boom\"))\nadd again: Ok(9)\n",
        "the thrown call is answered and the next one served:\n{stdout}\n--- stderr ---\n{stderr}"
    );
    assert!(
        stderr.contains("rpc `explode` threw, and the call was answered with the error: boom"),
        "the server log keeps a line about the throw:\n{stderr}"
    );
    assert!(
        !stderr.contains("unhandled task error"),
        "the handler's task no longer dies:\n{stderr}"
    );
}

#[test]
fn e332_io_write_runs_on_a_process_platform_with_no_newline() {
    // `io::write` (E332): standard output with NO newline — the line ends only
    // where a `print` (or a `\n` in the text) ends it.
    assert_compiles_and_runs(
        r#"
        import std::io::{ print, write };
        fun main() {
            write("a");
            write("b");
            print("c");
        }
        "#,
        "abc\n",
    );
}

#[test]
fn e332_io_write_is_refused_on_the_browser_leg_naming_the_chain() {
    // A browser has no standard output: `io::write` is declared in the
    // `@process` module `std::io::stdout` (and re-exported), so the coloring
    // refuses it as it refuses `process::args()` — while `print`, beside it in
    // `std::io`, stays universal.
    assert_fails_browser_with(
        r#"
        import std::io::{ print, write };
        fun main() {
            print("universal");
            write("process only");
        }
        "#,
        "main → write (std::io::stdout)",
    );
}

#[test]
fn a173_s2_keys_over_an_empty_stdin_end_at_once() {
    // No input at all is the end of the stream: `next` and `next_press` are
    // `None` from the first call, and stay `None`.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::process::keys;
        fun main() {
            let keys = keys();
            print(keys.next().is_none());
            print(keys.next_press().is_none());
            print(keys.next().is_none());
        }
        "#,
        "true\ntrue\ntrue\n",
    );
}

#[test]
fn a173_s2_the_flat_key_and_the_press_are_two_views_of_one_decode() {
    // `next_press` normalizes (`Char("c")` + ctrl, `Right` + ctrl, `Tab` +
    // shift); `Press::key` flattens it the way `Keys::next` does (`Ctrl("c")`,
    // `Right`, `BackTab`). The flat enum matches with or-patterns (a leg's
    // comma-separated patterns) over literal payloads — the shape a key loop
    // is written in.
    assert_compiles_and_runs(
        r#"
        import std::bytes::Bytes;
        import std::io::print;
        import std::option::Option::{ self, None, Some };
        import std::process::{ Key, KeyDecoder };
        fun verdict(key: Key): str {
            match key {
                Key::Char("q"), Key::Ctrl("c") => "quit",
                Key::Right, Key::Left => "move",
                Key::BackTab => "back",
                Key::F(let number) => i"f{number}",
                _ => "other",
            }
        }
        fun main() {
            let codes = [3, 27, 91, 49, 59, 53, 67, 27, 91, 90, 27, 79, 81, 120];
            let bytes = Bytes::alloc(codes.len());
            mut index = 0;
            for code in codes {
                bytes.set(index, code);
                index += 1;
            }
            mut decoder = KeyDecoder::new();
            decoder.feed(bytes);
            decoder.finish();
            for {
                match decoder.next() {
                    Some(let press) => print(i"{verdict(press.key())} ctrl={press.ctrl} shift={press.shift}"),
                    None => jump break,
                }
            }
        }
        "#,
        "quit ctrl=true shift=false\nmove ctrl=true shift=false\nback ctrl=false shift=true\nf2 ctrl=false shift=false\nother ctrl=false shift=false\n",
    );
}

#[test]
fn a173_s2_a_lone_escape_waits_on_a_pipe_and_resolves_at_the_end() {
    // The pipe rule (terminal.md §4.3): no timeout, so a lone ESC is not yet
    // a key — `next` is `None` with the byte pending — until the byte after
    // it decides (`x`: Alt-x) or the end does (`Escape`). An EMPTY chunk is
    // a terminal's silence (the timeout's verdict) and resolves it at once.
    assert_compiles_and_runs(
        r#"
        import std::bytes::Bytes;
        import std::debug::Debug;
        import std::io::print;
        import std::option::Option::{ self, None, Some };
        import std::process::KeyDecoder;
        fun byte(code: i32): Bytes {
            let one = Bytes::alloc(1);
            one.set(0, code);
            one
        }
        fun main() {
            mut decoder = KeyDecoder::new();
            decoder.feed(byte(27));
            print(decoder.next().is_none());
            decoder.feed(byte(120));
            print(decoder.next().unwrap().key().debug());
            decoder.feed(byte(27));
            print(decoder.next().is_none());
            decoder.feed(Bytes::alloc(0));
            print(decoder.next().unwrap().key().debug());
            decoder.feed(byte(27));
            decoder.finish();
            print(decoder.next().unwrap().key().debug());
            print(decoder.next().is_none());
        }
        "#,
        "true\nKey::Alt(\"x\")\ntrue\nKey::Escape\nKey::Escape\ntrue\n",
    );
}

#[test]
fn a173_s2_the_keys_handle_is_a_resource() {
    // `Keys` owns terminal state: like every resource it moves rather than
    // copies, and a closure cannot capture one (destruction.md R9) — a key
    // handler is the pull loop, never a callback holding the handle.
    assert_fails_with(
        r#"
        import std::process::keys;
        fun main() {
            let keys = keys();
            let read = || keys.next();
            read();
        }
        "#,
        "a closure cannot capture the resource `keys`",
    );
}

// --- M185: `std::image` (proposal/image.md) -----------------------------------
//
// The surface on node: the program runs through the wasm build of
// `vilan-image` the compiler carries (`__image_wasm`). The codec's own
// behaviour is pinned by `vilan-image`'s unit tests on the host and the two
// backends against each other by `native_differential`'s
// `m185_image_is_identical_on_both_backends`; these pin the vilan surface, the
// JS seam's encodings (`Result` as `[0, value]`/`[1, sentence]`, `Option` from
// the sniff code, `Format`/`Fit` as integers) and where the helper is emitted.

/// A 2 x 2 RGBA PNG (red, green / blue, half-transparent white), base64url.
const M185_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAE0lEQVR42mP4z8DwHwyBNAg0AABJSQl4nFEXkgAAAABJRU5ErkJggg";

fn m185_program(body: &str) -> String {
    format!(
        r#"
        import std::base64::decode_url;
        import std::bytes::Bytes;
        import std::image::{{ Fit, Format, Image }};
        import std::io::{{ panic, print }};
        import std::option::Option::{{ None, Some }};
        import std::result::Result::{{ Err, Ok }};
        fun png(): Bytes {{
            match decode_url("{M185_PNG}") {{
                Some(let bytes) => bytes,
                None => panic("base64url"),
            }}
        }}
        fun main() {{
            {body}
        }}
        "#
    )
}

#[test]
fn m185_a_png_decodes_resizes_and_reads_back_on_node() {
    assert_compiles_and_runs(
        &m185_program(
            r#"
            match Image::decode(png()) {
                Ok(let picture) => {
                    print(i"{picture.width()} x {picture.height()}");
                    print(picture.rgba().to_hex());
                    let one = picture.resized(1, 1, Fit::Fill).unwrap();
                    print(i"{one.width()} x {one.height()} {one.rgba().to_hex()}");
                },
                Err(let reason) => print(reason),
            }
            "#,
        ),
        "2 x 2\nff0000ff00ff00ff0000ffffffffff80\n1 x 1 6d6d6ddf\n",
    );
}

#[test]
fn m185_sniff_answers_the_format_or_none() {
    assert_compiles_and_runs(
        &m185_program(
            r#"
            print(match Image::sniff(png()) {
                Some(Format::Png) => "png",
                Some(_) => "another",
                None => "none",
            });
            print(Image::sniff(Bytes::alloc(8)).is_none());
            "#,
        ),
        "png\ntrue\n",
    );
}

#[test]
fn m185_the_refusals_are_errs_carrying_their_sentences() {
    assert_compiles_and_runs(
        &m185_program(
            r#"
            match Image::decode_within(png(), 3) {
                Ok(_) => print("admitted"),
                Err(let reason) => print(reason),
            }
            match Image::decode(Bytes::alloc(4)) {
                Ok(_) => print("decoded"),
                Err(let reason) => print(reason),
            }
            match Image::from_rgba(2, 2, Bytes::alloc(15)) {
                Ok(_) => print("built"),
                Err(let reason) => print(reason),
            }
            match Image::decode(png()) {
                Ok(let picture) => match picture.encode(Format::Gif, 80) {
                    Ok(_) => print("encoded a GIF"),
                    Err(let reason) => print(reason),
                },
                Err(let reason) => print(reason),
            }
            "#,
        ),
        "2 x 2 exceeds the 3-pixel limit\nnot a PNG, JPEG, WebP or GIF\n\
         15 bytes are not 2 x 2 RGBA pixels (16 bytes)\nGIF cannot be encoded\n",
    );
}

#[test]
fn m185_from_rgba_encode_and_decode_round_trip_exactly() {
    // `rgba` -> `from_rgba` is exact, and so is PNG and WebP through the codec;
    // `rgba()` hands out a copy, and `from_rgba` took one.
    assert_compiles_and_runs(
        &m185_program(
            r#"
            let pixels = Bytes::alloc(8);
            pixels.set(0, 10);
            pixels.set(7, 200);
            match Image::from_rgba(2, 1, pixels) {
                Ok(let picture) => {
                    pixels.set(0, 99);
                    let copy = picture.rgba();
                    copy.set(7, 1);
                    print(picture.rgba().to_hex());
                    for format in [Format::Png, Format::Webp] {
                        match picture.encode(format, 0) {
                            Ok(let bytes) => match Image::decode(bytes) {
                                Ok(let back) => print(back.rgba().to_hex()),
                                Err(let reason) => print(reason),
                            },
                            Err(let reason) => print(reason),
                        }
                    }
                },
                Err(let reason) => print(reason),
            }
            "#,
        ),
        "0a000000000000c8\n0a000000000000c8\n0a000000000000c8\n",
    );
}

#[test]
fn m185_every_fit_and_a_clamped_crop_answer_their_sizes() {
    assert_compiles_and_runs(
        &m185_program(
            r#"
            match Image::from_rgba(4, 2, Bytes::alloc(32)) {
                Ok(let picture) => {
                    for fit in [Fit::Contain, Fit::Cover, Fit::Fill] {
                        let resized = picture.resized(3, 3, fit).unwrap();
                        print(i"{resized.width()} x {resized.height()}");
                    }
                    let window = picture.cropped(3, 1, 10, 10);
                    print(i"{window.width()} x {window.height()}");
                },
                Err(let reason) => print(reason),
            }
            "#,
        ),
        "3 x 2\n3 x 3\n3 x 3\n1 x 1\n",
    );
}

#[test]
fn m190_a_resize_past_the_pixel_limit_is_an_err_naming_both_sizes() {
    // M190 (the owner's ruling): an `Err`, as `decode`'s limit is. The result,
    // not the box, is measured: the `Contain` into a 100,000 x 1 box is 1 x 1
    // and fine; the `Fill` is 10,000,000,000 pixels and refused.
    assert_compiles_and_runs(
        &m185_program(
            r#"
            match Image::from_rgba(4, 3, Bytes::alloc(48)) {
                Ok(let picture) => {
                    match picture.resized(100000, 1, Fit::Contain) {
                        Ok(let small) => print(i"{small.width()} x {small.height()}"),
                        Err(let reason) => print(reason),
                    }
                    match picture.resized(100000, 100000, Fit::Fill) {
                        Ok(let huge) => print(huge.width()),
                        Err(let reason) => print(reason),
                    }
                },
                Err(let reason) => print(reason),
            }
            "#,
        ),
        "1 x 1\na 100000 x 100000 result exceeds the 50,000,000-pixel limit\n",
    );
}

#[test]
fn m185_std_image_is_refused_on_the_browser_leg() {
    // `@process`, like `std::db`: the browser has `createImageBitmap` and a
    // canvas, and nothing of this module is emitted into a browser bundle.
    assert_fails_browser_with(
        r#"
        import std::bytes::Bytes;
        import std::image::Image;
        fun main() {
            let _ = Image::decode(Bytes::alloc(4));
        }
        "#,
        "requires the `@process` platform its file declares and cannot run on `browser`",
    );
}

#[test]
fn m185_the_codec_is_emitted_only_when_reached() {
    // The blob is ~800 KB of base64: a program that reaches the codec carries
    // it ONCE, and one that does not — including one that imports the module
    // and never calls into it — carries none of it.
    let reached = compile(&m185_program(
        r#"
        let _ = Image::decode(png());
        let _ = Image::sniff(png());
        "#,
    ))
    .expect("compiles");
    assert_eq!(reached.matches("const __image_wasm = \"").count(), 1);
    assert_eq!(reached.matches("function __image_runtime(").count(), 1);
    let plain = compile(
        r#"
        import std::io::print;
        fun main() { print("no pictures"); }
        "#,
    )
    .expect("compiles");
    assert!(
        !plain.contains("__image"),
        "a plain program carries no image helper"
    );
    let imported = compile(
        r#"
        import std::image::Fit;
        import std::io::print;
        fun main() {
            let fit = Fit::Cover;
            print(match fit { Fit::Cover => "cover", _ => "other" });
        }
        "#,
    )
    .expect("compiles");
    assert!(
        !imported.contains("__image_wasm"),
        "naming `Fit` is not reaching the codec"
    );
}

// --- M181: `std::url`, percent-encoding on every platform ----------------------
//
// proposal/percent-encoding.md §4. The node side here; the native twin is held
// to the same bytes by `native_differential::m181_*`.

fn m181_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::url::{{ percent_decode, percent_encode }};
        fun main() {{
            {body}
        }}
        "#
    )
}

#[test]
fn m181_the_encoder_keeps_exactly_the_unreserved_set() {
    // Every unreserved character survives; every other printable ASCII
    // character is escaped, upper-case hex; UTF-8 is escaped byte by byte.
    assert_compiles_and_runs(
        &m181_program(
            r##"
            print(percent_encode("ABCXYZabcxyz0123456789-_.!~*'()"));
            print(percent_encode(" "));
            print(percent_encode("/"));
            print(percent_encode("é"));
            print(percent_encode("😀"));
            print(percent_encode("#$%&+,:;=?@[]\"<>\\^`{|}"));
            print(i"[{percent_encode("")}]");
            "##,
        ),
        "ABCXYZabcxyz0123456789-_.!~*'()\n%20\n%2F\n%C3%A9\n%F0%9F%98%80\n\
         %23%24%25%26%2B%2C%3A%3B%3D%3F%40%5B%5D%22%3C%3E%5C%5E%60%7B%7C%7D\n[]\n",
    );
}

#[test]
fn m181_the_encoder_is_total_over_a_lone_surrogate() {
    // A JS string can hold half of a surrogate pair — no vilan operation makes
    // one since B695 (a cut inside a pair floors), but a host value can — and
    // `encodeURIComponent` itself throws on one: the helper answers U+FFFD's
    // escape instead.
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        import std::url::percent_encode;
        [extern("String.fromCharCode")]
        external fun from_char_code(code: u32): str;
        fun main() {
            print(percent_encode(from_char_code(55357)));
            print(percent_encode(i"a{from_char_code(56832)}b"));
        }
        "#,
        "%EF%BF%BD\na%EF%BF%BDb\n",
    );
}

#[test]
fn m181_the_decoder_decodes_every_escape_run() {
    assert_compiles_and_runs(
        &m181_program(
            r#"
            print(percent_decode("hello%20world"));
            print(percent_decode("caf%C3%A9"));
            print(percent_decode("caf%c3%a9"));
            print(percent_decode("%F0%9F%98%80!"));
            print(percent_decode("a%2Fb%3Fc%3Dd"));
            "#,
        ),
        "hello world\ncafé\ncafé\n😀!\na/b?c=d\n",
    );
}

#[test]
fn m181_the_decoder_is_total_each_malformed_shape_decodes_to_itself() {
    // A lone `%`, a truncated escape, a non-hex escape, a byte that is not
    // UTF-8, a run that is not UTF-8 as a whole (truncated, overlong, an
    // encoded surrogate, past U+10FFFF) — each answers itself, and the good
    // run beside a bad one still decodes.
    assert_compiles_and_runs(
        &m181_program(
            r#"
            for text in ["%", "100%", "%2", "%G1", "%zz", "%FF", "%41%FF", "%C3", "%C0%80", "%ED%A0%80", "%F4%90%80%80", "%C3x%A9"] {
                print(percent_decode(text) == text);
            }
            print(percent_decode("%zz%20"));
            print(percent_decode("%41%FF %41"));
            print(i"[{percent_decode("")}]");
            "#,
        ),
        "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n%zz \n%41%FF A\n[]\n",
    );
}

#[test]
fn m181_decoding_inverts_encoding() {
    assert_compiles_and_runs(
        &m181_program(
            r#"
            for text in ["", "a b/c?d=e&f", "é😀", "100%", "%41", "%FF", "~*'()"] {
                print(percent_decode(percent_encode(text)) == text);
            }
            "#,
        ),
        "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n",
    );
}

#[test]
fn m181_std_url_compiles_for_the_browser_and_the_router_re_exports_the_decoder() {
    // Platform-neutral: a browser program imports it as a node one does, and
    // `std::web::router::percent_decode` is the same function.
    assert_compiles_browser(
        r#"
        import std::io::print;
        import std::url::{ percent_decode, percent_encode };
        import std::web::router;
        fun main() {
            print(percent_encode("a b"));
            print(percent_decode("a%20b") == router::percent_decode("a%20b"));
        }
        "#,
    );
}

// --- B695: a cut inside a surrogate pair rounds to the code point ------------
//
// `str` is indexed by UTF-16 code unit (`len()` says so), and a bound between
// the two halves of a pair answered HALF a character on JS — a string the
// native backend cannot hold. RULED: the bound moves back to the pair's start on
// both backends (strings.md, "A cut inside a surrogate pair"). One pin per
// operation; the native half is `native_differential`'s
// `b695_a_cut_inside_a_surrogate_pair_is_identical_on_both_backends`.

#[test]
fn b695_substring_floors_a_bound_inside_a_pair() {
    assert_compiles_and_runs(
        "fun main() {
\tlet face = \"😀\";
\tprint(face.substring(0, 1).len());
\tprint(face.substring(1, 2) == face);
\tprint(face.substring(0, 2) == face);
\tprint(\"a😀b\".substring(2, 4));
\tprint(\"a😀b\".substring(0, 2));
}
",
        "0\ntrue\ntrue\n😀b\na\n",
    );
}

#[test]
fn b695_a_cut_at_every_position_recombines() {
    assert_compiles_and_runs(
        "fun main() {
\tlet text = \"a😀b😀\";
\tmut cut = 0;
\tmut whole = true;
\tfor cut <= text.len() {
\t\twhole = whole && text.substring(0, cut) + text.substring(cut, text.len()) == text;
\t\tcut += 1;
\t}
\tprint(whole);
}
",
        "true\n",
    );
}

#[test]
fn b695_a_unit_walker_reads_the_whole_character_at_its_second_half() {
    // kolt's markdown and search walkers take `substring(i, i + 1)` per unit:
    // the first half answers "", the second the character.
    assert_compiles_and_runs(
        "fun main() {
\tlet text = \"x😀\";
\tmut index = 0;
\tmut out = \"\";
\tfor index < text.len() {
\t\tlet piece = text.substring(index, index + 1);
\t\tout = out + i\"[{piece}]\";
\t\tindex += 1;
\t}
\tprint(out);
}
",
        "[x][][😀]\n",
    );
}

#[test]
fn b695_code_at_reads_either_half_as_a_number() {
    assert_compiles_and_runs(
        "fun main() {
\tprint(\"😀\".code_at(0));
\tprint(\"😀\".code_at(1));
}
",
        "55357\n56832\n",
    );
}

#[test]
fn b695_index_of_answers_a_code_point_boundary() {
    assert_compiles_and_runs(
        "fun main() {
\tlet text = \"a😀b😀\";
\tprint(text.index_of(\"😀\").unwrap_or(99));
\tprint(text.last_index_of(\"😀\").unwrap_or(99));
\tprint(text.index_of(\"b\").unwrap_or(99));
\tlet at = text.index_of(\"b\").unwrap_or(0);
\tprint(text.substring(at, text.len()));
}
",
        "1\n4\n3\nb😀\n",
    );
}

#[test]
fn b695_an_empty_pattern_splits_and_replaces_between_characters() {
    assert_compiles_and_runs(
        "fun main() {
\tlet empty = \"\";
\tprint(\"a😀b\".split(\"\").len());
\tprint(\"a😀b\".split(empty).len());
\tprint(\"a😀b\".replace(empty, \"-\"));
\tprint(empty.replace(empty, \"-\"));
\tprint(\"a😀b\".replace(\"😀\", \"-\"));
\tprint(\"a,b\".split(\",\").len());
}
",
        "3\n3\n-a-😀-b-\n-\na-b\n2\n",
    );
}

#[test]
fn b695_a_literal_pattern_keeps_the_host_method() {
    let js = compile("fun main() {\n\tprint(\"a,b\".split(\",\").len());\n\tprint(\"ab\".replace(\"a\", \"c\"));\n}\n")
        .unwrap_or_else(|errors| panic!("{errors:#?}"));
    assert!(
        js.contains(".split(\",\")") && js.contains(".replaceAll(\"a\", \"c\")"),
        "{js}"
    );
    assert!(
        !js.contains("__str_split") && !js.contains("__str_replace"),
        "{js}"
    );
}

/// The same answers at BUILD time: the const interpreter hosts the helpers the
/// emitter calls (`__str_split`, `__str_replace`, the floored `__substring`) —
/// kolt's dictionary splits at const time, and its build failed with "unknown
/// host call `__str_split`" before the interpreter knew the helper.
#[test]
fn b695_the_const_interpreter_answers_the_same() {
    assert_compiles_and_runs(
        "const let pieces = \"a😀b\".split(\"\");
const let words = \"a b\".split(\" \");
const let cut = \"😀\".substring(0, 1);
const let rest = \"😀\".substring(1, 2);
const let empty = \"\";
const let joined = \"a😀b\".replace(empty, \"-\");
fun main() {
\tprint(pieces.len());
\tprint(words.len());
\tprint(cut.len());
\tprint(rest);
\tprint(joined);
}
",
        "3\n2\n0\n😀\n-a-😀-b-\n",
    );
}

// --- F1 M2: `std::window` (native-objective.md D2, D4) -------------------------
//
// A desktop window is the operating system's webview, linked only into a
// native binary (`vilan-rt-webview`). The JavaScript backend has no twin, so
// an EMITTING build refuses a program that reaches it, by the module's name;
// `vilan check` (the emitter's diagnose walk) does not, because a check is the
// same for both backends; and a browser build refuses it at the platform
// fence, as every process module. The native lowering is pinned by
// `native_differential`'s `f1_m2_*`, the real window by `desktop_shell.rs`.

fn f1_m2_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::result::Result::{{ Err, Ok }};
        import std::window::{{ Window, WindowBuilder }};
        fun main() {{
            {body}
        }}
        "#
    )
}

/// What `vilan check` answers: analysis, then the emitter's diagnose walk.
fn f1_m2_check(source: &str) -> Result<(), Vec<String>> {
    let source = source.to_string();
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let leaked: &'static str = Box::leak(source.into_boxed_str());
            let (program, errors) = vilan_core::analyze_source(
                leaked,
                &std_spec(),
                std::path::Path::new("."),
                std::path::Path::new("test.vl"),
                Some(vilan_core::Platform::default()),
                &vilan_core::Workspace::default(),
            );
            match program {
                Some(program) if errors.is_empty() => {
                    vilan_core::diagnose(&program, &vilan_core::BuildOptions::default())
                        .map_err(|error| vec![error.msg])
                }
                _ => Err(errors.into_iter().map(|error| error.msg).collect()),
            }
        })
        .expect("spawn worker")
        .join()
        .expect("the check finished")
}

const F1_M2_OPEN: &str = r#"
    match Window::builder("http://127.0.0.1:8080/").title("app").size(640, 480).open() {
        Ok(let window) => window.close(),
        Err(let reason) => print(reason),
    }
"#;

#[test]
fn f1_m2_the_javascript_build_refuses_a_window_by_the_modules_name() {
    assert_fails_with(
        &f1_m2_program(F1_M2_OPEN),
        "this program reaches `std::window` (its `__window_open`), which only the native \
         backend builds",
    );
}

#[test]
fn f1_m2_a_window_program_checks_clean() {
    if let Err(errors) = f1_m2_check(&f1_m2_program(F1_M2_OPEN)) {
        panic!("`vilan check` must accept a window program: {errors:#?}");
    }
}

/// The refusal is by REACH, as every capability is: naming the module and
/// building a `WindowBuilder` that is never opened reaches no host call.
#[test]
fn f1_m2_a_builder_never_opened_reaches_no_window() {
    assert_compiles(&f1_m2_program(
        r#"
        let builder: WindowBuilder = Window::builder("about:blank").size(1, 1);
        print("built, never opened");
        "#,
    ));
}

/// A browser entry is refused at the platform fence, before any backend.
#[test]
fn f1_m2_a_browser_build_cannot_reach_a_window() {
    assert_fails_browser_with(&f1_m2_program(F1_M2_OPEN), "@process");
}

// --- native-ui.md P1: `std::gfx` -----------------------------------------------
//
// A GPU window is drawn by `vilan-rt-gfx`, linked only into a native binary.
// The JavaScript backend has no twin, so an EMITTING build refuses a program
// that reaches a `__gfx_*` extern, by the module's name; `vilan check` does
// not; a browser build refuses it at the platform fence. What is plain vilan —
// lengths, geometry, colour, the builders — runs on either backend, and its
// semantics are pinned here by running it. The native lowering is pinned by
// `native_differential`'s `gfx_p1_*`, the real window by `gfx_window.rs`.

fn gfx_p1_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::result::Result::{{ Err, Ok }};
        import std::gfx::{{
            Border, Color, Corners, Frame, Point, Rect, Rectangle, TextLayout, TextStyle, Window,
            WindowBuilder, dp,
        }};
        fun main() {{
            {body}
        }}
        "#
    )
}

const GFX_P1_OPEN: &str = r#"
    match Window::builder().title("app").size(dp(320), dp(200)).open() {
        Ok(let window) => window.on_frame(|frame: Frame| {
            frame.rectangle(Rectangle::new(Rect::new(dp(0), dp(0), dp(8), dp(8)), Color::white()));
        }),
        Err(let reason) => print(reason),
    }
"#;

#[test]
fn gfx_p1_the_javascript_build_refuses_gfx_by_the_modules_name() {
    assert_fails_with(
        &gfx_p1_program(GFX_P1_OPEN),
        "this program reaches `std::gfx` (its `__gfx_",
    );
    // gfx-dev-host.md R4: the JavaScript build of a GPU app is the dev host,
    // which `vilan run` starts; a bundle of it is nothing to ship.
    assert_fails_with(
        &gfx_p1_program(GFX_P1_OPEN),
        "and a JavaScript build of a GPU app is its dev host, which `vilan run` starts (with \
         `--watch` and `--inspect` too): a bundle for it would name the dev host's addon by a \
         path on this machine, so it is not something to ship",
    );
    // F190: the way out names the manifest setting beside the flag, so a
    // package that always builds natively can say so once.
    assert_fails_with(
        &gfx_p1_program(GFX_P1_OPEN),
        "Build the app natively with `vilan build --backend rust`, or set \
         `backend = \"rust\"` under `[package]` in `vilan.toml`",
    );
}

/// Shaping text is a `std::gfx` host call too: reaching it alone is refused.
#[test]
fn gfx_p1_shaping_text_alone_reaches_the_gfx_host() {
    assert_fails_with(
        &gfx_p1_program(r#"print(TextLayout::new("hi", TextStyle::new()).line_count());"#),
        "this program reaches `std::gfx` (its `__gfx_text_layout`)",
    );
}

#[test]
fn gfx_p1_a_gfx_program_checks_clean() {
    if let Err(errors) = f1_m2_check(&gfx_p1_program(GFX_P1_OPEN)) {
        panic!("`vilan check` must accept a GPU window program: {errors:#?}");
    }
}

/// A browser entry is refused at the platform fence, before any backend.
#[test]
fn gfx_p1_a_browser_build_cannot_reach_gfx() {
    assert_fails_browser_with(&gfx_p1_program(GFX_P1_OPEN), "@process");
}

/// The refusal is by REACH: lengths, geometry, colours and a builder never
/// opened are plain vilan, and run on the JavaScript backend.
#[test]
fn gfx_p1_lengths_geometry_and_colour_are_plain_values() {
    assert_compiles_and_runs(
        &gfx_p1_program(
            r#"
            let a = dp(10) + dp(6) * 2.0 - dp(4) / 2.0;
            print(a.value());
            print(dp(3) < dp(4));
            print(dp(5) == dp(5));
            print(dp(2).max(dp(7)).value());
            let button = Rect::new(dp(100), dp(50), dp(40), dp(20));
            print(button.contains(Point::new(dp(100), dp(50))));
            print(button.contains(Point::new(dp(140), dp(60))));
            print(button.contains(Point::new(dp(139), dp(69))));
            print(button.inset(dp(5)).width.value());
            print(button.right().value());
            let color = Color::rgb(255, 0, 51);
            print(color.blue);
            print(color.faded(0.5).alpha);
            print(Corners::all(dp(4)).bottom_left.value());
            let card = Rectangle::new(button, Color::white()).radius(dp(8)).border(Border::all(dp(1), color));
            print(card.corners.top_right.value());
            print(card.border.widths.left.value());
            let builder: WindowBuilder = Window::builder().title("never opened").size(dp(1), dp(1));
            print("built, never opened");
            "#,
        ),
        "20\ntrue\ntrue\n7\ntrue\nfalse\ntrue\n30\n140\n0.2\n0.5\n4\n8\n1\nbuilt, never opened\n",
    );
}

// --- gfx-path.md S2: paths -----------------------------------------------------
//
// A `Path` and a `PathBuilder` are host values made by `vilan-rt-gfx`: making
// one is a `__gfx_*` call, so the JavaScript build refuses a program that
// parses or builds a path, by the module's name, as it refuses shaping text.
// A `Stroke`, a `PathPaint` and the enums are plain vilan. Parsing and drawing
// are pinned by `vilan-rt-gfx`'s unit tests and goldens, the native lowering
// by `native_differential`'s `gfx_path_*`, the drawn path and the byte of a
// malformed one by `gfx_window.rs`.

fn gfx_path_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::gfx::{{ Cap, FillRule, Join, Path, PathPaint, Stroke }};
        fun main() {{
            {body}
        }}
        "#
    )
}

#[test]
fn gfx_path_parsing_a_path_reaches_the_gfx_host() {
    assert_fails_with(
        &gfx_path_program(
            r#"match Path::from_svg("M0 0 L1 1") { Ok(let path) => print(path.bounds().width.value()), Err(let reason) => print(reason), }"#,
        ),
        "this program reaches `std::gfx` (its `__gfx_path_parse`)",
    );
    assert_fails_with(
        &gfx_path_program(
            r#"print(Path::builder().move_to(0.0, 0.0).finish().bounds().x.value());"#,
        ),
        "this program reaches `std::gfx` (its `__gfx_path_",
    );
}

#[test]
fn gfx_path_a_path_program_checks_clean() {
    let program = gfx_path_program(
        r#"
        let check = Path::builder().move_to(20.0, 6.0).line_to(9.0, 17.0).line_to(4.0, 12.0).finish();
        let parsed = match Path::from_svg("M20 6 9 17l-5-5") { Ok(let path) => path, Err(let reason) => check, };
        print(parsed.bounds().width.value());
        "#,
    );
    if let Err(errors) = f1_m2_check(&program) {
        panic!("`vilan check` must accept a path program: {errors:#?}");
    }
}

/// A stroke is plain vilan: `Stroke::new` is an icon set's stroke (round
/// joins and caps, SVG's miter limit of 4), and its builder methods replace
/// one field each.
#[test]
fn gfx_path_a_stroke_is_a_plain_value_with_an_icon_sets_defaults() {
    assert_compiles_and_runs(
        &gfx_path_program(
            r#"
            let stroke = Stroke::new(2.0);
            print(stroke.width);
            print(stroke.miter_limit);
            print(match stroke.join { Join::Round => "round", Join::Miter => "miter", Join::Bevel => "bevel", });
            print(match stroke.cap { Cap::Round => "round", Cap::Butt => "butt", Cap::Square => "square", });
            let sharp = stroke.join(Join::Miter).cap(Cap::Square).miter_limit(10.0);
            print(match sharp.join { Join::Miter => "miter", _ => "other", });
            print(match sharp.cap { Cap::Square => "square", _ => "other", });
            print(sharp.miter_limit);
            let paint = PathPaint::Fill(FillRule::EvenOdd);
            print(match paint { PathPaint::Fill(FillRule::EvenOdd) => "even-odd", _ => "other", });
            "#,
        ),
        "2\n4\nround\nround\nmiter\nsquare\n10\neven-odd\n",
    );
}

// --- native-ui.md P2: `std::ui` ------------------------------------------------
//
// Elements are laid out and drawn by `vilan-rt-gfx`, linked only into a native
// binary: an EMITTING JavaScript build refuses a program that makes one, by the
// module's name; `vilan check` does not; a browser build refuses it at the
// platform fence. A `Style` and its `+`, a `fraction`, the enums are plain
// vilan and run anywhere. The element tree's layout is pinned by
// `vilan-rt-gfx`'s own unit tests, the native lowering by `native_differential`'s
// `ui_p2_*`, the example screen by `ui_screen.rs`.

fn ui_p2_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::result::Result::{{ Err, Ok }};
        import std::gfx::{{ Border, Color, Corners, FontFamily, Frame, Size, Window, dp }};
        import std::ui::{{
            Align, Anchor, DropShadow, Element, Fit, Justify, Length, Role, Style, column, draw,
            fraction, image, layout, mount, row, stack, style, text,
        }};
        fun main() {{
            {body}
        }}
        "#
    )
}

const UI_P2_SCREEN: &str = r#"
    let screen = column()
        .padding(dp(16))
        .gap(dp(8))
        .style(style().background(Color::white()).radius(dp(8)))
        .child(text().child("Title").style(style().text_size(dp(20)).weight(700)).role(Role::Heading))
        .child(row().gap(dp(4)).align(Align::Center).justify(Justify::SpaceBetween).wrap().child("a").child("b"))
        .child(stack().child(text().child("badge").anchor(Anchor::TopRight)).label("card"));
    layout(screen, Size::new(dp(320), dp(200)), 1.5);
    print(screen.element().bounds().width.value());
"#;

#[test]
fn ui_p2_the_javascript_build_refuses_ui_by_the_modules_name() {
    assert_fails_with(
        &ui_p2_program(UI_P2_SCREEN),
        "this program reaches `std::ui` (its `__ui_",
    );
    assert_fails_with(
        &ui_p2_program(UI_P2_SCREEN),
        "and a JavaScript build of a GPU app is its dev host, which `vilan run` starts",
    );
}

/// Making one element is a host call: reaching it alone is refused.
#[test]
fn ui_p2_making_one_element_alone_reaches_the_ui_host() {
    assert_fails_with(
        &ui_p2_program(r#"let element: Element = text().child("hi").element();"#),
        "this program reaches `std::ui` (its `__ui_",
    );
}

#[test]
fn ui_p2_a_ui_program_checks_clean() {
    if let Err(errors) = f1_m2_check(&ui_p2_program(UI_P2_SCREEN)) {
        panic!("`vilan check` must accept a std::ui program: {errors:#?}");
    }
}

/// The window entry points check too: `mount` and `draw` in a frame callback.
#[test]
fn ui_p2_mount_and_draw_check_clean() {
    let body = r#"
        match Window::builder().title("app").size(dp(320), dp(200)).open() {
            Ok(let window) => {
                let root = column().child("hello");
                mount(window, root);
                window.on_frame(|frame: Frame| draw(frame, root));
            },
            Err(let reason) => print(reason),
        }
    "#;
    if let Err(errors) = f1_m2_check(&ui_p2_program(body)) {
        panic!("`vilan check` must accept mount and draw: {errors:#?}");
    }
}

/// A browser entry is refused at the platform fence, before any backend.
#[test]
fn ui_p2_a_browser_build_cannot_reach_ui() {
    assert_fails_browser_with(&ui_p2_program(UI_P2_SCREEN), "@process");
}

/// An attribute a kind does not have is an unknown method on its builder, as
/// the element contract (native-ui.md section 12) says it must be: a text has
/// no `gap`, an image no `child`, a stack no `wrap`.
#[test]
fn ui_p2_an_attribute_the_kind_lacks_is_an_unknown_method() {
    for (body, method) in [
        ("text().gap(dp(4));", "gap"),
        ("image().child(\"x\");", "child"),
        ("stack().wrap();", "wrap"),
    ] {
        let errors = f1_m2_check(&ui_p2_program(body))
            .expect_err("an attribute the kind lacks must be refused");
        assert!(
            errors.iter().any(|error| error.contains(method)),
            "{body}: {errors:#?}"
        );
    }
}

/// `+` composes styles field by field, the right side winning where it sets a
/// field; a field neither sets stays unset. Plain vilan: it runs on the
/// JavaScript backend.
#[test]
fn ui_p2_style_plus_takes_the_right_sides_fields() {
    assert_compiles_and_runs(
        &ui_p2_program(
            r#"
            let card = style().background(Color::white()).radius(dp(8)).text_size(dp(14)).weight(400);
            let warning = style().background(Color::rgb(255, 0, 0)).weight(700);
            let both = card + warning;
            print(both.background.unwrap().green);
            print(both.radius.unwrap().top_left.value());
            print(both.text_size.unwrap().value());
            print(both.weight.unwrap());
            print(both.opacity.is_none());
            let reversed = warning + card;
            print(reversed.background.unwrap().green);
            print(reversed.weight.unwrap());
            let empty = style() + style();
            print(empty.background.is_none() && empty.font.is_none());
            let font = style().font(FontFamily::Monospace) + style().italic(true);
            print(font.font.is_some() && font.italic.unwrap());
            "#,
        ),
        "0\n8\n14\n700\ntrue\n1\n400\ntrue\ntrue\n",
    );
}

/// The other plain values: a fraction, a shadow's builder, the lengths a size
/// attribute takes.
#[test]
fn ui_p2_lengths_and_shadows_are_plain_values() {
    assert_compiles_and_runs(
        &ui_p2_program(
            r#"
            match fraction(1.0, 4.0) {
                Length::Fraction(let value) => print(value),
                _ => print("not a fraction"),
            }
            let shadow = DropShadow::new(dp(0), dp(2), dp(10), Color::black()).spread(dp(3));
            print(shadow.y.value() + shadow.spread.value());
            let look: Style = style().shadow(shadow).opacity(0.5);
            print(look.opacity.unwrap());
            "#,
        ),
        "0.25\n5\n0.5\n",
    );
}

// ------------------------------------------------- native-ui.md part P3 ---

fn ui_p3_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::gfx::{{ Border, Color, KeyPress, Point, Scroll, Size, Window, dp }};
        import std::reactive::{{ Signal, SignalCell }};
        import std::ui::{{
            Align, Element, Length, ScrollAxis, Style, column, deliver, focused, hovered,
            layout, mount, mount_root, pressed, row, scroll, stop_event, style, text,
            window_at_least, window_below,
        }};
        fun main() {{
            {body}
        }}
        "#
    )
}

/// The six constructors are `[element]` functions: their tags lower onto
/// std::ui's builders — a bare attribute, an event, a signal hole, a scroll —
/// and the program checks.
#[test]
fn ui_p3_std_uis_tags_lower_onto_its_builders_and_check_clean() {
    let body = r#"
        let count: SignalCell<i32> = Signal::new(0);
        let offset: SignalCell<Point> = Signal::new(Point::new(dp(0), dp(0)));
        let gap: SignalCell<Length> = Signal::new(Length::Auto);
        let screen = <column padding(dp(16)) gap(dp(8)) align(Align::Center)>
            <text style(style().when(hovered(), |look: Style| look.weight(700)))>{count.derive(|value: i32| i"{value}")}</text>
            <row width(gap) focusable tab_index(2) on_click(|| count.set(count.get() + 1)) on_key(|key: KeyPress| stop_event())>
                "Add one"
            </row>
            <scroll axis(ScrollAxis::Vertical) offset(offset) on_scroll(|wheel: Scroll| print(wheel.y.value()))>
                <column wrap>"a" "b"</column>
            </scroll>
        </column>;
        layout(screen, Size::new(dp(320), dp(200)), 1.0);
        print(screen.element().interaction().hovered);
    "#;
    if let Err(errors) = f1_m2_check(&ui_p3_program(body)) {
        panic!("std::ui's tags must check: {errors:#?}");
    }
}

/// A handler of the wrong shape is the attribute method's ordinary mismatch:
/// `on_key` hands its handler the key.
#[test]
fn ui_p3_an_event_attribute_takes_a_handler_of_its_shape() {
    let errors = f1_m2_check(&ui_p3_program(
        r#"let button = <row on_key(|| print("key"))>"x"</row>;"#,
    ))
    .expect_err("a key handler must take the key");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("on_key") || error.contains("KeyPress")),
        "{errors:#?}"
    );
}

/// A tag in a file that imports none of std::ui's constructors keeps the web
/// lowering, byte for byte: `<text>` and `<image>` are the web UI's there.
#[test]
fn ui_p3_a_file_that_imports_no_ui_constructor_keeps_text_and_image_web() {
    let web =
        "fun main() {\n\tlet a = <text>\"hi\"</text>;\n\tlet b = <image src(\"x.png\") />;\n}\n";
    assert_compiles(web);
    // The same `<text>` with std::ui's `text` imported is the typed element:
    // a native program, refused by the JavaScript build by name.
    assert_fails_with(
        "import std::ui::text;\n\nfun main() {\n\tlet a = <text>\"hi\"</text>;\n}\n",
        "this program reaches `std::ui` (its `__ui_",
    );
}

/// `when` adds a conditional style; a `when` inside a `when` applies while
/// both hold; `+` keeps both sides' conditions in order. Plain vilan: it runs
/// on the JavaScript backend.
#[test]
fn ui_p3_style_conditions_are_plain_values_and_compose() {
    assert_compiles_and_runs(
        &ui_p3_program(
            r#"
            let look = style()
                .background(Color::white())
                .when(hovered(), |look: Style| look
                    .background(Color::rgb(0, 0, 255))
                    .when(pressed(), |inner: Style| inner.weight(700)))
                .when(window_below(dp(400)), |look: Style| look.radius(dp(0)));
            print(look.conditions.len());
            print(look.conditions[1].conditions.len());
            print(look.conditions[1].style.weight.unwrap());
            print(look.conditions[0].style.conditions.len());
            let both = look + style().when(focused(), |look: Style| look.border(Border::all(dp(2), Color::black())));
            print(both.conditions.len());
            print(both.conditions[3].style.border.is_some());
            print(style().when(window_at_least(dp(600)), |look: Style| look).unconditional().conditions.len());
            "#,
        ),
        "3\n2\n700\n0\n4\ntrue\n0\n",
    );
}

// ----------------------------------------- native-ui.md R9: reactive children ---
//
// A child position of `std::ui`'s tree can be REACTIVE — `each`, `each_by`,
// `each_values`, `when`, `swap` — written in a hole as the web UI writes them
// (`child` takes anything `ChildSlot`). What they do to the tree (insert,
// remove, move; state across a reorder; handlers dropped on removal) is pinned
// by `vilan-rt-gfx`'s unit tests and `ui_interaction.rs`'s keyed list; these
// pin the surface.

fn ui_r9_program(body: &str) -> String {
    format!(
        r#"
        import std::io::print;
        import std::gfx::{{ Size, dp }};
        import std::reactive::{{ ListCell, Signal, SignalCell }};
        import std::ui::{{
            ChildSlot, Element, column, each, each_by, each_values, layout, row, swap, text, when,
        }};
        struct Item {{
            id: i32,
            name: str,
        }}
        fun main() {{
            {body}
        }}
        "#
    )
}

/// Every reactive form fills a hole among static siblings, and an `Option` of
/// an element fills one statically; the program checks.
#[test]
fn ui_r9_every_reactive_child_fills_a_hole_and_checks_clean() {
    let body = r#"
        let items: ListCell<i32> = ListCell::of([1, 2, 3]);
        let named: SignalCell<List<Item>> = Signal::new([Item { id = 1, name = "a" }]);
        let shown: SignalCell<bool> = Signal::new(true);
        let mode: SignalCell<i32> = Signal::new(0);
        let badge: Option<Element> = None;
        let screen = <column>
            "head"
            {each(items, |item: i32| item, |item: i32| <row>{i"{item}"}</row>)}
            {each_values(items, |item: i32| <text>{i"{item}"}</text>)}
            {each_by(named, |item: Item| item.id, |item: SignalCell<Item>| <text>{item.derive(|now: Item| now.name)}</text>)}
            {when(shown, || <text>"on"</text>)}
            {swap(mode, |value: i32| if value == 0 { <text>"zero"</text>.element() } else { <row>"many"</row>.element() })}
            {badge}
            "tail"
        </column>;
        layout(screen, Size::new(dp(320), dp(200)), 1.0);
    "#;
    if let Err(errors) = f1_m2_check(&ui_r9_program(body)) {
        panic!("std::ui's reactive children must check: {errors:#?}");
    }
}

/// A row is ONE element: a render closure answers anything `Child` (an
/// element of any kind, a `str`), and a value that is none is the bound's
/// ordinary refusal at the call.
#[test]
fn ui_r9_a_row_is_one_element_and_anything_else_is_refused() {
    let errors = f1_m2_check(&ui_r9_program(
        r#"
        let items: ListCell<i32> = ListCell::of([1]);
        let screen = column().child(each(items, |item: i32| item, |item: i32| item));
        "#,
    ))
    .expect_err("a row that is not an element must be refused");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("does not implement trait 'Child'")),
        "{errors:#?}"
    );
}

/// The reactive forms are ChildSlot VALUES: a helper can answer one, naming
/// its type, and `child` places it at the parent's current end.
#[test]
fn ui_r9_a_reactive_child_is_a_value_a_helper_can_answer() {
    let body = r#"
        let shown: SignalCell<bool> = Signal::new(false);
        let screen = column().child("first").child(badge(shown)).child("last");
        layout(screen, Size::new(dp(320), dp(200)), 1.0);
    "#;
    let program = ui_r9_program(body).replace("ChildSlot, ", "ChildSlot, Text, When, ")
        + concat!(
            "\nfun badge(shown: SignalCell<bool>): When<SignalCell<bool>, Text> {\n",
            "\twhen(shown, || text().child(\"new\"))\n",
            "}\n",
        );
    if let Err(errors) = f1_m2_check(&program) {
        panic!("a reactive child must be a value: {errors:#?}");
    }
}

/// Item 2 of the R9 lane (`Bindable` against `std::reactive`'s `MaybeSignal`):
/// `std::ui` KEEPS `Bindable` — a binding with no ambient owner belongs to its
/// source — and the reactive children follow the same rule, so a tree with
/// signal-bound attributes, a keyed list and a conditional can be built at the
/// top of `main`, with no owner, and checks. (Under `MaybeSignal` this tree is
/// refused: a reactive binding with no ambient owner is the one ruled
/// difference. A static one — `.gap(dp(8))` from code with no owner — checks
/// and, since F168, builds natively too: an instance declares only the
/// context parameters its body names; `native_differential`'s F168 pins.)
#[test]
fn ui_r9_a_bound_tree_needs_no_owner_at_the_top_of_main() {
    let body = r#"
        let count: SignalCell<i32> = Signal::new(0);
        let items: ListCell<i32> = ListCell::of([1, 2]);
        let screen = column()
            .gap(count.derive(|value: i32| dp(value.as_f64())))
            .child(text().child(count.derive(|value: i32| i"{value}")))
            .child(each(items, |item: i32| item, |item: i32| <text>{i"{item}"}</text>))
            .child(when(count.derive(|value: i32| value > 0), || <text>"some"</text>));
        layout(screen, Size::new(dp(320), dp(200)), 1.0);
    "#;
    if let Err(errors) = f1_m2_check(&ui_r9_program(body)) {
        panic!("a bound tree must check with no owner: {errors:#?}");
    }
}

/// A program reaching a reactive child reaches `std::ui`: the JavaScript build
/// refuses it by the module's name, as it does any element.
#[test]
fn ui_r9_the_javascript_build_refuses_a_reactive_child_by_the_modules_name() {
    assert_fails_with(
        &ui_r9_program(
            r#"
            let shown: SignalCell<bool> = Signal::new(true);
            let screen = column().child(when(shown, || <text>"on"</text>));
            "#,
        ),
        "this program reaches `std::ui` (its `__ui_",
    );
}
