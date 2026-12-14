//! I5: `usize`, the index type (`proposal/index-type.md`).
//!
//! A DISTINCT numeric type — `u53` on the JS targets, the platform word
//! natively — with the whole sized family's surface (§2.3), a `42usize`
//! suffix (§11 Q5), the JS range guarantee on every backend (§11 Q3), a `Wire`
//! impl at `i32`'s width (§6). S1 built the type; S2 moved std's positions,
//! lengths and counts to it and made it the subscript's one index type; the
//! naming diagnostic (§8.2) and I6's saturating conversions are pinned here
//! too.
//!
//! One subject module of the `inference` test binary; the harness it is
//! written against lives in `support.rs`.

use crate::support::*;

// --- the type -----------------------------------------------------------------

#[test]
fn usize_is_a_distinct_type_not_an_alias_of_u53() {
    // Ruling 1: distinct. A `usize` does not flow into a `u53` (or back)
    // without the conversion E218's steer names.
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet at: usize = 3usize;\n",
            "\tlet id: u53 = at;\n",
            "\tprint(i\"{id}\");\n",
            "}\n",
        ),
        "Expected u53, but got usize (an index: a position, a length or a count) instead. \
         There are no implicit numeric conversions; convert with `.as_u53()`",
    );
}

#[test]
fn an_i32_does_not_flow_into_a_usize() {
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet count: i32 = 2;\n",
            "\tlet n: usize = count;\n",
            "\tprint(i\"{n}\");\n",
            "}\n",
        ),
        "Expected usize (an index: a position, a length or a count), but got i32 instead. \
         There are no implicit numeric conversions; convert with `.as_usize()`",
    );
}

#[test]
fn an_unsuffixed_literal_takes_usize_from_an_annotation() {
    assert_compiles_and_runs(
        "fun main() { let n: usize = 3; let m: usize = n + 4; print(i\"{m}\"); }",
        "7\n",
    );
}

#[test]
fn the_usize_suffix_names_the_type() {
    // §11 Q5: it exists, and follows from `NUMERIC_SUFFIXES`.
    assert_compiles_and_runs(
        "fun main() { let n = 42usize; let m: usize = n; print(i\"{m}\"); }",
        "42\n",
    );
}

#[test]
fn a_usize_literal_past_the_js_guarantee_is_out_of_range() {
    assert_fails_with(
        "fun main() { let n = 9007199254740993usize; print(i\"{n}\"); }",
        "the literal `9007199254740993` is out of range for `usize` (exact integers span ±2^53 \
         on the JS backend; use `BigInt` for larger values)",
    );
}

#[test]
fn the_top_of_the_js_guarantee_is_a_usize_literal() {
    assert_compiles_and_runs(
        "fun main() { let n = 9007199254740992usize; print(i\"{n}\"); }",
        "9007199254740992\n",
    );
}

// --- B407: a NEGATIVE literal at an UNSIGNED type is refused -----------------
//
// `let n: usize = -1;` (and `u53`, `u8`) compiled and printed `-1`: the literal
// range check read the literal UNDER the minus, `1`, which fits. With B389's
// literal law every `-1` sentinel of index-type.md §3.4 would compile silently
// as a `usize` after I5 S2 — the class the migration most needs to catch. The
// seven sentinel shapes are pinned at `usize` below (spelled over user
// functions: std's signatures move in S2, not here).

fn b407_refused(program: &str, type_name: &str) {
    assert_fails_with(program, &format!("`{type_name}` is unsigned"));
    assert_fails_with(program, "so the negative literal `-1` is out of range");
}

#[test]
fn b407_a_negative_literal_is_refused_at_an_annotated_usize() {
    b407_refused(
        "fun main() {\n\tlet n: usize = -1;\n\tprint(i\"{n}\");\n}\n",
        "usize",
    );
}

#[test]
fn b407_a_negative_literal_is_refused_at_an_annotated_u53() {
    b407_refused(
        "fun main() {\n\tlet n: u53 = -1;\n\tprint(i\"{n}\");\n}\n",
        "u53",
    );
}

#[test]
fn b407_a_negative_literal_is_refused_at_an_annotated_u8() {
    b407_refused(
        "fun main() {\n\tlet n: u8 = -1;\n\tprint(i\"{n}\");\n}\n",
        "u8",
    );
}

/// The range is named, per width.
#[test]
fn b407_the_refusal_names_the_types_range() {
    assert_fails_with(
        "fun main() {\n\tlet n: u8 = -1;\n\tprint(i\"{n}\");\n}\n",
        "`u8` is unsigned (0 ..= 255)",
    );
    assert_fails_with(
        "fun main() {\n\tlet n: u32 = -7;\n\tprint(i\"{n}\");\n}\n",
        "`u32` is unsigned (0 ..= 4294967295), so the negative literal `-7` is out of range",
    );
    assert_fails_with(
        "fun main() {\n\tlet n: usize = -1;\n\tprint(i\"{n}\");\n}\n",
        "`usize` is unsigned (0 ..= 2^53 on the JS backend)",
    );
}

/// A SUFFIX names the unsigned type as surely as an annotation does.
#[test]
fn b407_a_negative_suffixed_unsigned_literal_is_refused() {
    b407_refused(
        "fun main() {\n\tlet n = -1usize;\n\tprint(i\"{n}\");\n}\n",
        "usize",
    );
}

/// Sentinel S1 (`reconcile`'s `next_same.push(-1)`): a push into a
/// `List<usize>` — the literal typed through the method's generic argument.
#[test]
fn b407_sentinel_a_negative_pushed_into_a_list_of_usize_is_refused() {
    b407_refused(
        concat!(
            "fun main() {\n",
            "\tlet mut next_same: List<usize> = [];\n",
            "\tnext_same.push(-1);\n",
            "\tprint(i\"{next_same.len()}\");\n",
            "}\n",
        ),
        "usize",
    );
}

/// Sentinel S2 (`None => -1`): a `match` arm whose value is a `usize`.
#[test]
fn b407_sentinel_a_negative_match_arm_at_usize_is_refused() {
    b407_refused(
        concat!(
            "fun found(): Option<usize> { None }\n",
            "fun main() {\n",
            "\tlet at: usize = match found() {\n",
            "\t\tSome(let index) => index,\n",
            "\t\tNone => -1,\n",
            "\t};\n",
            "\tprint(i\"{at}\");\n",
            "}\n",
        ),
        "usize",
    );
}

/// Sentinels S3 and S5 (`mut candidate = -1` / `mut last_applied = -1`, later
/// assigned an index and read AS one — db.vl's `migrations[last_applied]`):
/// B389's bare binding takes `usize` from that typed use.
#[test]
fn b407_sentinel_a_negative_binding_assigned_a_usize_later_is_refused() {
    b407_refused(
        concat!(
            "fun name_at(names: List<str>, at: usize): str { names[at] }\n",
            "fun main() {\n",
            "\tlet names = [\"a\", \"b\", \"c\"];\n",
            "\tlet index: usize = 2usize;\n",
            "\tmut last_applied = -1;\n",
            "\tif names.len() > 0 { last_applied = index; }\n",
            "\tprint(name_at(names, last_applied));\n",
            "}\n",
        ),
        "usize",
    );
}

/// Sentinel S4 (`mut highest = -1` in `settled_steps`, then compared against
/// and assigned a step): typed by the comparison.
#[test]
fn b407_sentinel_a_negative_binding_compared_with_a_usize_is_refused() {
    b407_refused(
        concat!(
            "fun main() {\n",
            "\tlet step: usize = 3usize;\n",
            "\tmut highest = -1;\n",
            "\tif step > highest { highest = step; }\n",
            "\tprint(i\"{highest}\");\n",
            "}\n",
        ),
        "usize",
    );
}

/// Sentinels S6 and S7 (the corpus's `index_of(..).unwrap_or(-1)`): the
/// literal typed through `Option<usize>::unwrap_or`'s argument.
#[test]
fn b407_sentinel_a_negative_unwrap_or_default_at_usize_is_refused() {
    b407_refused(
        concat!(
            "fun position(xs: List<i32>, wanted: i32): Option<usize> {\n",
            "\tmut at = 0usize;\n",
            "\tfor x in xs {\n",
            "\t\tif x == wanted { ret Some(at); }\n",
            "\t\tat += 1;\n",
            "\t}\n",
            "\tNone\n",
            "}\n",
            "fun main() {\n",
            "\tlet xs = [10, 20, 30];\n",
            "\tprint(i\"{position(xs, 20).unwrap_or(-1)}\");\n",
            "}\n",
        ),
        "usize",
    );
}

/// The controls: a negative literal at a SIGNED type, the signed minimum
/// written as a minus over the literal, and zero at an unsigned type.
#[test]
fn b407_negative_literals_at_signed_types_and_zero_stay_accepted() {
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet a: i32 = -1;\n",
            "\tlet b = -128i8;\n",
            "\tlet c: i53 = -5;\n",
            "\tlet d: usize = 0;\n",
            "\tprint(i\"{a} {b} {c} {d}\");\n",
            "}\n",
        ),
        "-1 -128 -5 0\n",
    );
}

/// B389's `literal_types` now reaches the range check too: a literal typed by
/// its context alone (B406's field-typed constructor argument) is checked at
/// that width rather than skipped.
#[test]
fn b407_a_context_typed_literal_is_range_checked_at_its_width() {
    assert_fails_with(
        concat!(
            "import std::shared::Shared;\n",
            "struct Counter { count: Shared<u8> }\n",
            "fun main() { let c = Counter { count = Shared::new(300) }; }\n",
        ),
        "the literal `300` is out of range for `u8`",
    );
}

#[test]
fn usize_bounds_are_the_js_guarantee() {
    // §11 Q3: `max_value()` answers 2^53 on every backend, as R6 of Order 37
    // settled `i53`/`u53` — the value is portable.
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet top = usize::max_value();\n",
            "\tlet bottom = usize::min_value();\n",
            "\tprint(i\"{top} {bottom}\");\n",
            "}\n",
        ),
        "9007199254740992 0\n",
    );
}

// --- the family (§2.3) ----------------------------------------------------------

#[test]
fn usize_arithmetic_truncates_and_orders() {
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet a: usize = 42;\n",
            "\tlet b: usize = 5;\n",
            "\tlet sum = a + b;\n",
            "\tlet difference = a - b;\n",
            "\tlet product = a * b;\n",
            "\tlet quotient = a / b;\n",
            "\tlet remainder = a.rem(b);\n",
            "\tprint(i\"{sum} {difference} {product} {quotient} {remainder}\");\n",
            "\tprint(i\"{a < b} {a > b} {a == 42} {a != b}\");\n",
            "\tlet low = a.min(b);\n",
            "\tlet high = a.max(b);\n",
            "\tlet squared = b.pow(2);\n",
            "\tprint(i\"{low} {high} {squared}\");\n",
            "}\n",
        ),
        "47 37 210 8 2\nfalse true true true\n5 42 25\n",
    );
}

#[test]
fn checked_sub_answers_none_below_zero() {
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet a: usize = 3;\n",
            "\tlet b: usize = 5;\n",
            "\tprint(a.checked_sub(b).is_none());\n",
            "\tlet back: usize = b.checked_sub(a).unwrap_or(0usize);\n",
            "\tprint(i\"{back}\");\n",
            "\tlet same: usize = a.checked_sub(a).unwrap_or(9usize);\n",
            "\tprint(i\"{same}\");\n",
            "}\n",
        ),
        "true\n2\n0\n",
    );
}

#[test]
fn saturating_sub_stops_at_zero() {
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet a: usize = 3;\n",
            "\tlet b: usize = 5;\n",
            "\tlet floor = a.saturating_sub(b);\n",
            "\tlet plain = b.saturating_sub(a);\n",
            "\tprint(i\"{floor} {plain}\");\n",
            "}\n",
        ),
        "0 2\n",
    );
}

#[test]
fn every_numeric_type_converts_to_usize() {
    // `as_usize` on the eleven other numeric types (§2.3).
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet from_i8 = 7i8.as_usize();\n",
            "\tlet from_u8 = 200u8.as_usize();\n",
            "\tlet from_i16 = 300i16.as_usize();\n",
            "\tlet from_u16 = 65535u16.as_usize();\n",
            "\tlet from_i32 = 12.as_usize();\n",
            "\tlet from_u32 = 4000000000u32.as_usize();\n",
            "\tlet from_i53 = 9007199254740000i53.as_usize();\n",
            "\tlet from_u53 = 9007199254740992u53.as_usize();\n",
            "\tlet from_f32 = 2.5f32.as_usize();\n",
            "\tlet from_f64 = 7.9f.as_usize();\n",
            "\tlet from_bigint = 3n.as_usize();\n",
            "\tprint(i\"{from_i8} {from_u8} {from_i16} {from_u16} {from_i32} {from_u32}\");\n",
            "\tprint(i\"{from_i53} {from_u53} {from_f32} {from_f64} {from_bigint}\");\n",
            "}\n",
        ),
        "7 200 300 65535 12 4000000000\n9007199254740000 9007199254740992 2 7 3\n",
    );
}

#[test]
fn usize_converts_back_to_every_width() {
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet n: usize = 300;\n",
            "\tlet to_i8 = n.as_i8();\n",
            "\tlet to_u8 = n.as_u8();\n",
            "\tlet to_i16 = n.as_i16();\n",
            "\tlet to_u16 = n.as_u16();\n",
            "\tlet to_i32 = n.as_i32();\n",
            "\tlet to_u32 = n.as_u32();\n",
            "\tlet to_i53 = n.as_i53();\n",
            "\tlet to_u53 = n.as_u53();\n",
            "\tlet to_usize = n.as_usize();\n",
            "\tlet to_f32 = n.as_f32();\n",
            "\tlet to_f64 = n.as_f64();\n",
            "\tprint(i\"{to_i8} {to_u8} {to_i16} {to_u16} {to_i32} {to_u32}\");\n",
            "\tprint(i\"{to_i53} {to_u53} {to_usize} {to_f32} {to_f64}\");\n",
            "}\n",
        ),
        "44 44 300 300 300 300\n300 300 300 300 300\n",
    );
}

#[test]
fn usize_satisfies_each_family_bound() {
    // Every trait the family owes (§2.3), each reached THROUGH a bound — the
    // way A126 found `Display` missing while interpolation worked.
    assert_compiles_and_runs(
        concat!(
            "import std::{ display::Display, debug::Debug, hash::Hashable, default::Default };\n",
            "import std::compare::{ Ord, Ordering };\n",
            "import std::json::{ Json, FromJson };\n",
            "import std::operators::{ Add, Sub, Mul, Div };\n",
            "\n",
            "fun shown<T: Display>(value: T): str { value.to_string() }\n",
            "fun debugged<T: Debug>(value: T): str { value.debug() }\n",
            "fun zero<T: Default>(): T { T::default() }\n",
            "fun larger<T: Ord>(a: T, b: T): T { if a.compare(b) == Ordering::Greater { a } else { b } }\n",
            "fun hashed<T: Hashable>(value: T): bool { value.hash() == value.hash() }\n",
            "fun encoded<T: Json>(value: T): str { value.to_json() }\n",
            "fun arithmetic<T: Add + Sub + Mul + Div>(a: T, b: T): T { (a + b) * b / b - b }\n",
            "\n",
            "fun main() {\n",
            "\tlet n: usize = 12;\n",
            "\tlet m: usize = 30;\n",
            "\tprint(shown(n));\n",
            "\tprint(debugged(n));\n",
            "\tlet nothing: usize = zero();\n",
            "\tprint(shown(nothing));\n",
            "\tprint(shown(larger(n, m)));\n",
            "\tprint(hashed(n));\n",
            "\tprint(encoded(m));\n",
            "\tprint(shown(arithmetic(n, m)));\n",
            "\tmatch usize::from_json(\"17\") {\n",
            "\t\tOk(let back) => print(shown(back)),\n",
            "\t\tErr(let reason) => print(reason),\n",
            "\t}\n",
            "}\n",
        ),
        "12\n12\n0\n30\ntrue\n30\n12\n17\n",
    );
}

#[test]
fn a_usize_keys_a_map_and_a_set() {
    assert_compiles_and_runs(
        concat!(
            "import std::{ hash_map::HashMap, hash_set::HashSet };\n",
            "\n",
            "fun main() {\n",
            "\tmut rows: HashMap<usize, str> = HashMap::new();\n",
            "\trows.insert(2usize, \"two\");\n",
            "\trows.insert(5usize, \"five\");\n",
            "\tprint(rows.get(5usize).unwrap_or(\"none\"));\n",
            "\tmut seen: HashSet<usize> = HashSet::new();\n",
            "\tseen.insert(3usize);\n",
            "\tseen.insert(3usize);\n",
            "\tprint(seen.len());\n",
            "}\n",
        ),
        "five\n1\n",
    );
}

// --- the wire (§6) ----------------------------------------------------------------

#[test]
fn a_usize_rides_the_wire_at_i32s_width_on_both_codecs() {
    // Ruling 5: a length or position crossing rpc KEEPS its wire width. A
    // `usize` list encodes to exactly the bytes the same `i32` list does, under
    // the binary codec (where `u53`'s lane would write eight bytes per value,
    // not four) and under the JSON codec, and both read back.
    assert_compiles_and_runs(
        concat!(
            "import std::binary::{ encode_binary, decode_binary };\n",
            "import std::json::{ encode_json, decode_json };\n",
            "\n",
            "fun main() {\n",
            "\tlet positions: List<usize> = [0usize, 3usize, 2147483647usize];\n",
            "\tlet control: List<i32> = [0, 3, 2147483647];\n",
            "\tlet wide: List<u53> = [0u53, 3u53, 2147483647u53];\n",
            "\tlet binary = encode_binary(positions).to_hex();\n",
            "\tprint(binary == encode_binary(control).to_hex());\n",
            "\tprint(binary == encode_binary(wide).to_hex());\n",
            "\tprint(binary);\n",
            "\tlet text = encode_json(positions);\n",
            "\tprint(text == encode_json(control));\n",
            "\tprint(text);\n",
            "\tmatch decode_binary<List<usize>>(encode_binary(positions)) {\n",
            "\t\tOk(let back) => print(i\"{back.len()} {back[2]}\"),\n",
            "\t\tErr(let reason) => print(reason),\n",
            "\t}\n",
            "\tmatch decode_json<List<usize>>(text) {\n",
            "\t\tOk(let back) => print(i\"{back.len()} {back[1]}\"),\n",
            "\t\tErr(let reason) => print(reason),\n",
            "\t}\n",
            "}\n",
        ),
        "true\nfalse\n030000000000000003000000ffffff7f\ntrue\n[0,3,2147483647]\n3 2147483647\n3 3\n",
    );
}

#[test]
fn a_derived_wire_struct_carries_a_usize_field() {
    // `WIRE_SCALAR_NAMES` admits it, so a `[derive(Wire)]` type may hold one.
    assert_compiles_and_runs(
        concat!(
            "import std::binary::{ encode_binary, decode_binary };\n",
            "import std::wire::Wire;\n",
            "\n",
            "[derive(Wire)]\n",
            "struct Cursor { at: usize, label: str }\n",
            "\n",
            "fun main() {\n",
            "\tlet cursor = Cursor { at = 7usize, label = \"row\" };\n",
            "\tmatch decode_binary<Cursor>(encode_binary(cursor)) {\n",
            "\t\tOk(let back) => print(i\"{back.at} {back.label}\"),\n",
            "\t\tErr(let reason) => print(reason),\n",
            "\t}\n",
            "}\n",
        ),
        "7 row\n",
    );
}

// --- the subscript (B386's check; `usize` since S2) --------------------------------

#[test]
fn a_usize_index_reads_a_list_an_array_and_a_write() {
    // S1 admitted `usize` BESIDE `i32` at the subscript; S2 made it the one
    // index type, the one `xs.get(i)` takes.
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tmut xs: List<str> = [\"a\", \"b\", \"c\"];\n",
            "\tlet at: usize = 1;\n",
            "\tprint(xs[at]);\n",
            "\txs[at] = \"z\";\n",
            "\tprint(xs[1]);\n",
            "\tlet fixed: [i32; 3] = [4, 5, 6];\n",
            "\tlet last: usize = 2;\n",
            "\tprint(fixed[last]);\n",
            "}\n",
        ),
        "b\nz\n6\n",
    );
}

#[test]
fn a_u53_index_is_still_refused() {
    // The index type is `usize`, not "any unsigned integer" — and a numeric
    // index of another width is told the conversion.
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet xs: List<str> = [\"a\", \"b\"];\n",
            "\tlet at: u53 = 1u53;\n",
            "\tprint(xs[at]);\n",
            "}\n",
        ),
        "an index must be a `usize`, and this one is `u53`: a list and an array are \
         POSITIONAL, so `xs[i]` takes the index `xs.get(i)` takes — anything else names no \
         element, and the emitted subscript read `undefined` back instead of failing. There are \
         no implicit numeric conversions; convert with `.as_usize()`",
    );
}

#[test]
fn an_i32_index_is_refused_since_s2_with_the_conversion() {
    // S2 deleted S1's two-type admission: an `i32` is a value, not an index.
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet xs: List<str> = [\"a\", \"b\"];\n",
            "\tlet at: i32 = 1;\n",
            "\tprint(xs[at]);\n",
            "}\n",
        ),
        "an index must be a `usize`, and this one is `i32`",
    );
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tmut xs: List<str> = [\"a\", \"b\"];\n",
            "\tlet at: i32 = 1;\n",
            "\txs[at] = \"z\";\n",
            "}\n",
        ),
        "convert with `.as_usize()`",
    );
}

#[test]
fn a_usize_index_emits_the_same_subscript_as_an_i32_one() {
    // §5.4: the JS emission does not change — a number is a number. Since S2
    // an `i32` cannot index, so the i32 twin walks its list by `get` over a
    // counter it converts, and the two loops' arithmetic, comparison and
    // subscript text are compared where they are the same program: a counter
    // that is a `usize` and one that is an `i32` emit identically.
    let with_usize = compile(concat!(
        "fun main() {\n",
        "\tlet xs: List<str> = [\"a\", \"b\"];\n",
        "\tmut at: usize = 0;\n",
        "\tfor at < 2 {\n",
        "\t\tprint(i\"{at}\");\n",
        "\t\tat = at + 1;\n",
        "\t}\n",
        "\tlet last: usize = 1;\n",
        "\tprint(xs[last]);\n",
        "}\n",
    ))
    .expect("the usize program compiles");
    let with_i32 = compile(concat!(
        "fun main() {\n",
        "\tlet xs: List<str> = [\"a\", \"b\"];\n",
        "\tmut at: i32 = 0;\n",
        "\tfor at < 2 {\n",
        "\t\tprint(i\"{at}\");\n",
        "\t\tat = at + 1;\n",
        "\t}\n",
        "\tlet last: usize = 1;\n",
        "\tprint(xs[last]);\n",
        "}\n",
    ))
    .expect("the i32 program compiles");
    assert_eq!(with_usize, with_i32);
}

// --- underflow (ruling 2, §5) --------------------------------------------------------

#[test]
fn a_usize_subtracted_past_zero_goes_negative_on_js() {
    // UNSPECIFIED, never memory-unsafe: on JS the value leaves the range and
    // nothing traps; the bounds check still stands between it and a list. The
    // native backend panics in a debug build, which is why the corpus program
    // pinning this is named OUT of the native differential.
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet n: usize = 0;\n",
            "\tlet under = n - 1;\n",
            "\tprint(i\"{under}\");\n",
            "}\n",
        ),
        "-1\n",
    );
}

// --- a negative converted to an unsigned width (I6, RULED) --------------------------
//
// `as_u53()` and `as_usize()` of a negative SATURATE to 0 on every backend
// (the owner's ruling, 2026-09-25): a conversion is an explicit call and has
// one defined answer. Natively that is Rust's own `f64 as u64`/`as usize`;
// on JS the conversion used to truncate and keep the sign (`-5`), so the JS
// half is the clamp these pins hold. One pin per SOURCE width that can be
// negative; the unsigned sources never are. The narrow unsigned targets
// (`as_u8`/`as_u16`/`as_u32`) FOLD, identically on both backends, and are
// not this ruling's.

#[test]
fn a_negative_i8_saturates_to_zero_at_u53_and_usize() {
    assert_compiles_and_runs(
        "fun main() { let v = -5i8; print(i\"{v.as_u53()} {v.as_usize()}\"); }",
        "0 0\n",
    );
}

#[test]
fn a_negative_i16_saturates_to_zero_at_u53_and_usize() {
    assert_compiles_and_runs(
        "fun main() { let v = -300i16; print(i\"{v.as_u53()} {v.as_usize()}\"); }",
        "0 0\n",
    );
}

#[test]
fn a_negative_i32_saturates_to_zero_at_u53_and_usize() {
    assert_compiles_and_runs(
        "fun main() { let v = -1; print(i\"{v.as_u53()} {v.as_usize()}\"); }",
        "0 0\n",
    );
}

#[test]
fn a_negative_i53_saturates_to_zero_at_u53_and_usize() {
    assert_compiles_and_runs(
        "fun main() { let v = -9007199254740000i53; print(i\"{v.as_u53()} {v.as_usize()}\"); }",
        "0 0\n",
    );
}

#[test]
fn a_negative_f32_saturates_to_zero_at_u53_and_usize() {
    // `-0.5` truncates to `-0` first, and the clamp answers a plain `0`
    // rather than the `-0` node would print.
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet v = -2.5f32;\n",
            "\tlet w = -0.5f32;\n",
            "\tprint(i\"{v.as_u53()} {v.as_usize()} {w.as_u53()} {w.as_usize()}\");\n",
            "}\n",
        ),
        "0 0 0 0\n",
    );
}

#[test]
fn a_negative_f64_saturates_to_zero_at_u53_and_usize() {
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet v = -7.9f;\n",
            "\tlet w = -0.5f;\n",
            "\tprint(i\"{v.as_u53()} {v.as_usize()} {w.as_u53()} {w.as_usize()}\");\n",
            "}\n",
        ),
        "0 0 0 0\n",
    );
}

#[test]
fn a_negative_bigint_saturates_to_zero_at_u53_and_usize() {
    assert_compiles_and_runs(
        "fun main() { let v = -3n; print(i\"{v.as_u53()} {v.as_usize()}\"); }",
        "0 0\n",
    );
}

#[test]
fn a_non_negative_value_converts_unchanged_at_u53_and_usize() {
    // The clamp's other side: zero and a positive truncate as before.
    assert_compiles_and_runs(
        concat!(
            "fun main() {\n",
            "\tlet zero = 0;\n",
            "\tlet v = 7.9f;\n",
            "\tlet big = 9007199254740000i53;\n",
            "\tprint(i\"{zero.as_u53()} {zero.as_usize()} {v.as_u53()} {v.as_usize()}\");\n",
            "\tprint(i\"{big.as_u53()} {big.as_usize()}\");\n",
            "}\n",
        ),
        "0 0 7 7\n9007199254740000 9007199254740000\n",
    );
}

// --- the naming diagnostic (§8.2) -------------------------------------------------
//
// A mismatch with `usize` on either side NAMES it as an index, so a reader
// migrating to S2's signatures learns what changed, not only that two widths
// differ; the tail is still E218's steer, which the quick fix and
// `vilan check --fix` read the conversion off. A mismatch between two
// non-index widths keeps E218's plain sentence (`inference::bounds` pins it).

#[test]
fn a_value_meeting_a_usize_is_told_it_is_an_index() {
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet width: i32 = 3;\n",
            "\tlet at: usize = width;\n",
            "\tprint(i\"{at}\");\n",
            "}\n",
        ),
        "Expected usize (an index: a position, a length or a count), but got i32 instead. \
         There are no implicit numeric conversions; convert with `.as_usize()`",
    );
}

#[test]
fn a_usize_meeting_a_value_is_told_it_is_an_index() {
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet at: usize = 3;\n",
            "\tlet width: i32 = at;\n",
            "\tprint(i\"{width}\");\n",
            "}\n",
        ),
        "Expected i32, but got usize (an index: a position, a length or a count) instead. \
         There are no implicit numeric conversions; convert with `.as_i32()`",
    );
}

#[test]
fn a_usize_meeting_a_float_is_told_it_is_an_index() {
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet at: usize = 3;\n",
            "\tlet scale: f64 = at;\n",
            "\tprint(i\"{scale}\");\n",
            "}\n",
        ),
        "Expected f64, but got usize (an index: a position, a length or a count) instead. \
         There are no implicit numeric conversions; convert with `.as_f64()`",
    );
}

#[test]
fn an_index_argument_notes_the_parameter_declaration() {
    // §8.2: the note anchors on the parameter's declaration, as B72's does.
    assert_fails_noting(
        concat!(
            "fun pick(xs: List<str>, at: usize): str {\n",
            "\txs[at]\n",
            "}\n",
            "fun main() {\n",
            "\tlet which: i32 = 1;\n",
            "\tprint(pick([\"a\", \"b\"], which));\n",
            "}\n",
        ),
        "Expected usize (an index: a position, a length or a count), but got i32 instead.",
        "at",
        "'at' is declared `usize` here",
    );
}

#[test]
fn a_usize_argument_to_a_value_parameter_notes_the_declaration() {
    assert_fails_noting(
        concat!(
            "fun double(value: i32): i32 {\n",
            "\tvalue * 2\n",
            "}\n",
            "fun main() {\n",
            "\tlet at: usize = 2;\n",
            "\tprint(i\"{double(at)}\");\n",
            "}\n",
        ),
        "Expected i32, but got usize (an index: a position, a length or a count) instead.",
        "value",
        "'value' is declared `i32` here",
    );
}

#[test]
fn a_non_index_numeric_argument_keeps_the_plain_steer_and_no_note() {
    // The control: two widths neither of which is an index.
    assert_fails_with(
        concat!(
            "fun widen(value: u53): u53 {\n",
            "\tvalue\n",
            "}\n",
            "fun main() {\n",
            "\tlet small: i32 = 2;\n",
            "\tprint(i\"{widen(small)}\");\n",
            "}\n",
        ),
        "Expected u53, but got i32 instead. There are no implicit numeric conversions; \
         convert with `.as_u53()`",
    );
    assert_fails_without(
        concat!(
            "fun widen(value: u53): u53 {\n",
            "\tvalue\n",
            "}\n",
            "fun main() {\n",
            "\tlet small: i32 = 2;\n",
            "\tprint(i\"{widen(small)}\");\n",
            "}\n",
        ),
        "an index",
    );
}

// --- B423: a literal arm takes its sibling's numeric type ------------------

#[test]
fn b423_a_literal_if_arm_takes_its_sibling_type_in_either_order() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "fun want(value: u53): u53 { value }\n",
            "fun main() {\n",
            "\tlet n: u53 = 5;\n",
            "\tlet m = if n > 2 { n } else { 0 };\n",
            "\tlet k = if n > 2 { 0 } else { n };\n",
            "\tprint(i\"{want(m)} {want(k)}\");\n",
            "}\n",
        ),
        "5 0\n",
    );
}

#[test]
fn b423_a_literal_match_leg_takes_its_sibling_type() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "fun want(value: usize): usize { value }\n",
            "fun main() {\n",
            "\tlet at: usize = 4;\n",
            "\tlet chosen = match at > 2 {\n",
            "\t\ttrue => 1,\n",
            "\t\tfalse => at,\n",
            "\t};\n",
            "\tprint(want(chosen));\n",
            "}\n",
        ),
        "1\n",
    );
}

#[test]
fn b423_the_sibling_type_holds_the_literal_to_its_range() {
    assert_fails_with(
        concat!(
            "fun main() {\n",
            "\tlet small: u8 = 5;\n",
            "\tlet m = if small > 2 { small } else { 300 };\n",
            "}\n",
        ),
        "the literal `300` is out of range for `u8`",
    );
}

#[test]
fn b423_two_literal_arms_keep_the_default() {
    assert_compiles(concat!(
        "fun want(value: i32): i32 { value }\n",
        "fun main() {\n",
        "\tlet flag = true;\n",
        "\tlet two = if flag { 1 } else { 2 };\n",
        "\twant(two);\n",
        "}\n",
    ));
}

// --- B788: literal siblings take their default together ---------------------
//
// Arms (and list elements) that are ALL unsuffixed literals are one
// expression of literals split into places: `f64` as soon as one has a
// fraction, as `0.5 + 1` is, whatever the order. Defaulted one by one, the
// integer's `i32` met the float's `f64` and the arms were refused.

/// The head every B788 program shares: an `f64` parameter and the flags.
fn b788_program(body: &str) -> String {
    format!(
        "import std::io::print;\n\
         fun take(x: f64) {{ print(i\"{{x}}\"); }}\n\
         fun main() {{\n\
         \tlet c = true;\n\
         \tlet d = false;\n\
         {body}\
         }}\n"
    )
}

#[test]
fn b788_then_else_float_then_integer_literal_as_an_argument() {
    assert_compiles_and_runs(
        &b788_program("\ttake(c then 0.5 else 1);\n\ttake(d then 0.5 else 1);\n"),
        "0.5\n1\n",
    );
}

#[test]
fn b788_then_else_integer_then_float_literal_as_an_argument() {
    assert_compiles_and_runs(
        &b788_program("\ttake(c then 1 else 0.5);\n\ttake(d then 1 else 0.5);\n"),
        "1\n0.5\n",
    );
}

#[test]
fn b788_if_block_arms_as_an_argument_in_either_order() {
    assert_compiles_and_runs(
        &b788_program(
            "\ttake(if c { 0.5 } else { 1 });\n\ttake(if d { 0.5 } else { 1 });\n\
             \ttake(if d { 2 } else { 0.25 });\n",
        ),
        "0.5\n1\n0.25\n",
    );
}

#[test]
fn b788_match_legs_float_then_integer_as_an_argument() {
    assert_compiles_and_runs(
        &b788_program(
            "\ttake(match c {\n\t\ttrue => 0.5,\n\t\tfalse => 1,\n\t});\n\
             \ttake(match d {\n\t\ttrue => 0.5,\n\t\tfalse => 1,\n\t});\n",
        ),
        "0.5\n1\n",
    );
}

#[test]
fn b788_match_legs_integer_then_float_as_an_argument() {
    assert_compiles_and_runs(
        &b788_program(
            "\ttake(match c {\n\t\ttrue => 1,\n\t\tfalse => 0.5,\n\t});\n\
             \ttake(match d {\n\t\ttrue => 1,\n\t\tfalse => 0.5,\n\t});\n",
        ),
        "1\n0.5\n",
    );
}

/// No expectation at all: the binding is an `f64` — it flows into an `f64`
/// parameter, and an `i32` one refuses it.
#[test]
fn b788_an_unannotated_let_of_mixed_literal_arms_is_an_f64() {
    assert_compiles_and_runs(
        &b788_program(
            "\tlet x = c then 0.5 else 1;\n\tlet y = d then 1 else 0.5;\n\
             \tlet z = d then 0.5 else 1;\n\ttake(x);\n\ttake(y);\n\ttake(z);\n",
        ),
        "0.5\n0.5\n1\n",
    );
    assert_fails_with(
        &b788_program("\tlet x = c then 0.5 else 1;\n\tlet n: i32 = x;\n"),
        "Expected i32, but got f64 instead",
    );
}

#[test]
fn b788_an_unannotated_let_of_mixed_match_legs_is_an_f64() {
    assert_compiles_and_runs(
        &b788_program("\tlet x = match d {\n\t\ttrue => 0.5,\n\t\tfalse => 1,\n\t};\n\ttake(x);\n"),
        "1\n",
    );
}

#[test]
fn b788_three_arms_mixing_the_literal_kinds() {
    assert_compiles_and_runs(
        &b788_program(
            "\ttake(c then 1 else d then 0.5 else 2);\n\
             \ttake(d then 1 else d then 0.5 else 2);\n\
             \tlet x = if d { 1 } else if c { 0.75 } else { 2 };\n\ttake(x);\n\
             \tlet n = 3;\n\
             \ttake(match n {\n\t\t1 => 1,\n\t\t2 => 0.5,\n\t\t_ => 3,\n\t});\n",
        ),
        "1\n2\n0.75\n3\n",
    );
}

#[test]
fn b788_nested_mixed_literal_arms() {
    assert_compiles_and_runs(
        &b788_program(
            "\ttake(c then (d then 0.5 else 1) else 2);\n\
             \tlet x = d then 2 else (c then 0.5 else 1);\n\ttake(x);\n\
             \tlet y = c then (d then 1 else 0.5) else 2;\n\ttake(y);\n\
             \ttake(d then 2 else (c then 1 else 0.5));\n",
        ),
        "1\n0.5\n0.5\n1\n",
    );
}

/// Literal arms built of arithmetic and negation are literal shapes too.
#[test]
fn b788_arithmetic_and_negated_literal_arms() {
    assert_compiles_and_runs(
        &b788_program(
            "\tlet x = d then -0.5 else 1 * 2;\n\ttake(x);\n\ttake(c then -0.5 else 1 * 2);\n",
        ),
        "2\n-0.5\n",
    );
}

/// The owner's shape: the arms in a closure handed to a method, landing at
/// an `f64` parameter of another method inside it.
#[test]
fn b788_mixed_literal_arms_in_a_closure_body_handed_to_a_method() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "struct Style { opacity: f64 }\n",
            "impl Style {\n",
            "\tfun opacity(self, value: f64): Style { Style { opacity = value } }\n",
            "}\n",
            "struct Hover { on: bool }\n",
            "impl Hover {\n",
            "\tfun derive(self, build: |bool| Style): Style { build(self.on) }\n",
            "}\n",
            "fun style(): Style { Style { opacity = 0.0 } }\n",
            "fun main() {\n",
            "\tlet hover = Hover { on = true };\n",
            "\tlet on = hover.derive(|hovered| style().opacity(hovered then 0.5 else 1));\n",
            "\tlet off = Hover { on = false }.derive(|hovered| style().opacity(hovered then 0.5 else 1));\n",
            "\tlet plain = |hovered: bool| hovered then 1 else 0.5;\n",
            "\tprint(i\"{on.opacity} {off.opacity} {plain(false)}\");\n",
            "}\n",
        ),
        "0.5 1 0.5\n",
    );
}

/// An undeclared return type is the arms' own: `f64`.
#[test]
fn b788_mixed_literal_arms_as_a_returned_value() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "fun take(x: f64) { print(i\"{x}\"); }\n",
            "fun pick(c: bool) { c then 0.5 else 1 }\n",
            "fun pick_leg(c: bool) {\n",
            "\tmatch c {\n",
            "\t\ttrue => 1,\n",
            "\t\tfalse => 0.5,\n",
            "\t}\n",
            "}\n",
            "fun main() {\n",
            "\ttake(pick(true));\n",
            "\ttake(pick(false));\n",
            "\ttake(pick_leg(true));\n",
            "}\n",
        ),
        "0.5\n1\n1\n",
    );
}

/// An `f32` parameter still types both literal arms as `f32`.
#[test]
fn b788_mixed_literal_arms_at_an_f32_parameter_stay_f32() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "fun take32(x: f32) { print(i\"{x}\"); }\n",
            "fun main() {\n",
            "\tlet c = true;\n",
            "\ttake32(c then 0.5 else 1);\n",
            "\ttake32(c then 1 else 0.5);\n",
            "}\n",
        ),
        "0.5\n1\n",
    );
}

/// The list literal's elements, the same rule: `[1, 0.5]` is a `List<f64>`
/// as `[0.5, 1]` already was.
#[test]
fn b788_a_list_of_literals_takes_its_default_together_in_either_order() {
    assert_compiles_and_runs(
        &b788_program(
            "\tlet xs = [1, 0.5];\n\tlet ys = [0.5, 1];\n\tlet zs = [2, -0.5, 3 * 4];\n\
             \ttake(xs[0]);\n\ttake(ys[1]);\n\ttake(zs[2]);\n",
        ),
        "1\n1\n12\n",
    );
}

/// Integer literal arms alone keep `i32` — the joint default is `f64` only
/// with a fraction among them.
#[test]
fn b788_integer_literal_arms_alone_stay_i32() {
    assert_fails_with(
        &b788_program("\tlet x = c then 2 else 1;\n\ttake(x);\n"),
        "Expected f64, but got i32 instead",
    );
}

#[test]
fn b788_a_str_arm_beside_a_float_literal_stays_refused() {
    assert_fails_with(
        &b788_program("\tlet x = c then 0.5 else \"x\";\n"),
        "`if` arms have mismatched types: expected f64, but got str instead.",
    );
    assert_fails_with(
        &b788_program("\tlet x = c then \"x\" else 0.5;\n"),
        "`if` arms have mismatched types: expected str, but got f64 instead.",
    );
}

/// A TYPED integer is no literal: no implicit numeric conversion makes it
/// meet a float literal, in an arm or a list.
#[test]
fn b788_an_integer_binding_beside_a_float_literal_stays_refused() {
    assert_fails_with(
        &b788_program("\tlet n: i32 = 1;\n\tlet x = c then 0.5 else n;\n"),
        "`if` arms have mismatched types: expected f64, but got i32 instead.",
    );
    assert_fails_with(
        &b788_program("\tlet n: i32 = 1;\n\tlet x = c then n else 0.5;\n"),
        "`if` arms have mismatched types: expected i32, but got f64 instead.",
    );
    assert_fails_with(
        &b788_program("\tlet n: i32 = 1;\n\tlet xs = [n, 0.5];\n"),
        "Expected i32 (this literal's element type), but got f64 instead.",
    );
}

/// A SUFFIXED integer literal has its type: it does not become an `f64`.
#[test]
fn b788_a_suffixed_integer_literal_beside_a_float_literal_stays_refused() {
    assert_fails_with(
        &b788_program("\tlet x = c then 0.5 else 1i32;\n"),
        "`if` arms have mismatched types: expected f64, but got i32 instead.",
    );
    assert_fails_with(
        &b788_program("\tlet x = c then 1i32 else 0.5;\n"),
        "`if` arms have mismatched types: expected i32, but got f64 instead.",
    );
    assert_fails_with(
        &b788_program("\ttake(match c {\n\t\ttrue => 1i32,\n\t\tfalse => 0.5,\n\t});\n"),
        "match legs have mismatched types",
    );
}

/// A suffixed FLOAT literal is a typed sibling: the integer literal takes its
/// width (`f32`), as B423's peer step gives it.
#[test]
fn b788_a_suffixed_float_literal_is_the_integer_literal_arms_peer() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "fun take32(x: f32) { print(i\"{x}\"); }\n",
            "fun main() {\n",
            "\tlet c = false;\n",
            "\tlet x = c then 1.5f32 else 1;\n",
            "\tlet y = c then 2 else 0.5f32;\n",
            "\ttake32(x);\n",
            "\ttake32(y);\n",
            "}\n",
        ),
        "1\n0.5\n",
    );
}

// --- B429: `-` on an unsigned VALUE ------------------------------------------

#[test]
fn b429_negating_an_unsigned_value_is_refused() {
    for width in ["u8", "u16", "u32", "u53", "usize"] {
        assert_fails_once_with(
            &format!("fun main() {{\n\tlet u: {width} = 3;\n\tlet n = -u;\n}}\n"),
            &format!("`-` on an unsigned value: `{width}` has no negative values"),
        );
    }
}

#[test]
fn b429_negating_a_converted_or_signed_value_compiles() {
    assert_compiles_and_runs(
        concat!(
            "import std::io::print;\n",
            "fun main() {\n",
            "\tlet u: usize = 3;\n",
            "\tlet n = -u.as_i53();\n",
            "\tlet s: i32 = 4;\n",
            "\tprint(i\"{n} {-s}\");\n",
            "}\n",
        ),
        "-3 -4\n",
    );
}

// --- B426: a literal-only constant that folds negative at an unsigned type --

#[test]
fn b426_a_constant_folding_negative_at_an_unsigned_type_is_refused() {
    assert_fails_once_with(
        "fun main() {\n\tlet end: usize = 0 - 1;\n}\n",
        "`usize` is unsigned (0 ..= 2^53 on the JS backend), and this constant folds to `-1`",
    );
    assert_fails_once_with(
        "fun main() {\n\tlet small: u8 = 2 * 3 - 10;\n}\n",
        "`u8` is unsigned (0 ..= 255), and this constant folds to `-4`",
    );
}

#[test]
fn b426_a_non_negative_constant_and_a_runtime_difference_compile() {
    assert_compiles(concat!(
        "fun main() {\n",
        "\tlet a: usize = 5 - 3;\n",
        "\tlet signed: i32 = 0 - 1;\n",
        "\tlet z: usize = 0;\n",
        "\tlet later = z + 2 - 1;\n",
        "}\n",
    ));
}

// --- B579: `-`, `*`, `/`, `%` over two integer widths -----------------------

/// B579 (R-d, v0.47.0): the four operators over two DIFFERENT integer types
/// are refused as `+`, `<` and `==` over the pair already were — `usize - i32`
/// checked, ran on JS (`3 18 2 0`) and was refused by rustc, which has no
/// spelling for it.
#[test]
fn b579_arithmetic_over_two_integer_widths_is_refused() {
    for symbol in ["-", "*", "/", "%"] {
        let source = format!(
            r#"
            fun main() {{
                let a: usize = 6;
                let b: i32 = 3;
                let _c = a {symbol} b;
            }}
            "#
        );
        assert_fails_once_with(
            &source,
            &format!(
                "`{symbol}` computes on two values of the same type, but the operands are \
                 `usize` and `i32`: there are no implicit conversions"
            ),
        );
    }
    // Two non-index widths too: no rule makes either side the target.
    assert_fails_with(
        r#"
        fun main() {
            let a: u8 = 6;
            let b: i32 = 3;
            let _c = a * b;
        }
        "#,
        "but the operands are `u8` and `i32`",
    );
}

/// B579's boundary: one width on both sides computes, a literal takes the
/// left operand's width, a converted operand computes. (A float with an
/// integer was the carve-out here until B602 refused it, below.)
#[test]
fn b579_one_width_a_literal_and_a_conversion_still_compute() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let a: usize = 6;
            let b: i32 = 4;
            print(a - 1);
            print(a * b.as_usize());
            print(b % 3);
            print(a / 2);
            let x: f64 = 1.5;
            print(x * b.as_f64());
        }
        "#,
        "5\n24\n1\n3\n6\n",
    );
}

// --- B602: `-`, `*`, `/`, `%` over a float and an integer, or two floats ----

/// B602 (R-c, v0.48.0): B579's float scope. A float beside an integer — on
/// either side — and two different float types are refused with B579's
/// sentence, as `+`, the comparisons and `==` over the same pairs already
/// were. `f64 * i32` checked and computed a float silently on JS, and the
/// native backend refused the build.
#[test]
fn b602_arithmetic_over_a_float_and_an_integer_is_refused() {
    for symbol in ["-", "*", "/", "%"] {
        for (left, right) in [
            ("f64", "i32"),
            ("i32", "f64"),
            ("usize", "f64"),
            ("f64", "f32"),
        ] {
            let source = format!(
                r#"
                fun main() {{
                    let a: {left} = 6;
                    let b: {right} = 3;
                    let _c = a {symbol} b;
                }}
                "#
            );
            assert_fails_once_with(
                &source,
                &format!(
                    "`{symbol}` computes on two values of the same type, but the operands are \
                     `{left}` and `{right}`: there are no implicit conversions"
                ),
            );
        }
    }
}

/// B602 through a compound assignment: `x -= n` is `x = x - n`.
#[test]
fn b602_a_compound_assignment_over_a_float_and_an_integer_is_refused() {
    assert_fails_once_with(
        r#"
        fun main() {
            mut total: f64 = 1.5;
            let count: i32 = 2;
            total *= count;
        }
        "#,
        "`*` computes on two values of the same type, but the operands are `f64` and `i32`",
    );
}

/// B602's boundary: a LITERAL takes the float's type on either side (B389),
/// a literal-bound `let` takes it from its use, and a converted operand
/// computes — the answers both backends give.
#[test]
fn b602_a_literal_a_literal_binding_and_a_conversion_still_compute() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let x: f64 = 1.5;
            let count: i32 = 3;
            print(x * 2);
            print(10 - x);
            let n = 4;
            print(x * n);
            print(x * count.as_f64());
            print(count.as_f64() / x);
        }
        "#,
        "3\n8.5\n6\n4.5\n2\n",
    );
}

// --- B607: the bitwise operators over two integer widths, or a float -------

/// B607 (R-e, v0.49.0): `&`, `|` and `^` over two DIFFERENT integer types are
/// refused with B579's sentence — `i32 & usize` checked, JS computed it in
/// int32, and the native build refused the pair.
#[test]
fn b607_a_bitwise_operator_over_two_integer_widths_is_refused() {
    for symbol in ["&", "|", "^"] {
        for (left, right) in [
            ("i32", "usize"),
            ("usize", "i32"),
            ("u8", "u32"),
            ("u32", "i53"),
        ] {
            let source = format!(
                r#"
                fun main() {{
                    let a: {left} = 6;
                    let b: {right} = 3;
                    let _c = a {symbol} b;
                }}
                "#
            );
            assert_fails_once_with(
                &source,
                &format!(
                    "`{symbol}` computes on two values of the same type, but the operands are \
                     `{left}` and `{right}`: there are no implicit conversions; suffix the \
                     literal or convert with `as_*`"
                ),
            );
        }
    }
}

/// B607: any bitwise operator — the shifts included — over a FLOAT, on either
/// side and over two floats alike: JS truncated `6.5 & 3.0` to int32 and
/// printed `2`, and rustc has no `BitAnd` for `f64`.
#[test]
fn b607_a_bitwise_operator_over_a_float_is_refused() {
    for symbol in ["&", "|", "^", "<<", ">>"] {
        for (left, right, float) in [
            ("f64", "f64", "f64"),
            ("f64", "i32", "f64"),
            ("i32", "f64", "f64"),
            ("f32", "u32", "f32"),
        ] {
            let source = format!(
                r#"
                fun main() {{
                    let a: {left} = 6;
                    let b: {right} = 3;
                    let _c = a {symbol} b;
                }}
                "#
            );
            assert_fails_once_with(
                &source,
                &format!(
                    "`{symbol}` computes on the bits of an integer, but an operand is \
                     `{float}`, a float: there are no implicit conversions; convert with `as_*`"
                ),
            );
        }
    }
    // A literal beside a float is the float's (B389), so it is refused too.
    assert_fails_once_with(
        r#"
        fun main() {
            let x: f64 = 6.5;
            let _y = x << 1;
        }
        "#,
        "`<<` computes on the bits of an integer, but an operand is `f64`, a float",
    );
}

/// B607's boundary: the shifts stay legal across integer types (as in Rust —
/// the right operand is a count, not a peer), one width on both sides
/// computes, a literal takes the other operand's width, and a converted
/// operand computes.
#[test]
fn b607_mixed_shifts_one_width_a_literal_and_a_conversion_still_compute() {
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun main() {
            let a: i32 = 6;
            let b: usize = 3;
            let mask: u8 = 12;
            print(a << b);
            print(a >> b);
            print(mask >> b);
            print(a & 3);
            print(1 | a);
            let n = 5;
            print(a ^ n);
            print(a & b.as_i32());
            print(b | a.as_usize());
            let x: f64 = 6.5;
            print(x.as_i32() & 3);
        }
        "#,
        "48\n0\n1\n2\n7\n3\n2\n7\n2\n",
    );
}

// --- B591: a subscript's index typed after the subscript resolves -----------

/// B591: the `usize` check passed an index whose type was not known when the
/// subscript resolved — a call's (`xs[minus_one()]`, `xs[n.max(0)]`) — and
/// nothing asked again, so an `i32` index checked clean and a negative one
/// panicked "the index is -1" on JS and "18446744073709551615" natively. The
/// subscript waits for its index's type, then checks it.
#[test]
fn b591_a_late_typed_index_is_checked() {
    for index in ["minus_one()", "n.max(0)", "pick(1)"] {
        let source = format!(
            r#"
            import std::io::print;
            fun minus_one(): i32 {{
                0 - 1
            }}
            fun pick<T>(value: T): T {{
                value
            }}
            fun main() {{
                let xs = [1, 2, 3];
                let n: i32 = 1;
                print(xs[{index}]);
            }}
            "#
        );
        assert_fails_once_with(&source, "an index must be a `usize`, and this one is `i32`");
    }
    assert_compiles_and_runs(
        r#"
        import std::io::print;
        fun one(): usize {
            1
        }
        fun main() {
            let xs = [1, 2, 3];
            let n: i32 = 2;
            print(xs[one()]);
            print(xs[n.as_usize()]);
        }
        "#,
        "2\n3\n",
    );
}
