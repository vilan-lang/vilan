//! The leftover-JSON boundary check (proposal/p6-followups.md, "Final fixes"):
//! after the codec re-plumb, direct `to_json`/`from_json` use in std and the
//! example/benchmark packages is limited to the SANCTIONED sites — std::json
//! itself, the reactive protocol's JSON-over-text (retired by the
//! reactive-on-codec follow-up), connection-id parsing (a recorded small fix),
//! error rendering, and the todo app's persistence. Each file's count is
//! pinned; a new or moved use must update this table deliberately, with the
//! doc's audit section.
//!
//! **This is a CENSUS, not a behaviour harness** (N111). It greps `.vl` source
//! for the two spellings and counts non-comment lines; it compiles nothing,
//! runs nothing, and can tell you nothing about what a codec ANSWERS. Two
//! lanes have reached for it as the place a `std::json` pin goes and found no
//! harness here. The behaviour of the codecs is pinned in
//! `crates/vilan-core/tests/inference/std_surface.rs` (the round trips and the
//! malformed-document sets, `assert_compiles_and_runs`), in
//! `inference/generics.rs` (the derive and the hand-written `Wire` impls
//! crossing JSON), and over the wire in vilan-cli's `service_layer.rs` /
//! `rpc_http.rs`. A change to what a document DECODES TO belongs in those; a
//! change to WHERE the two spellings may appear belongs here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Non-comment lines mentioning `to_json`/`from_json` in one file.
fn json_lines(path: &Path) -> usize {
    let source = std::fs::read_to_string(path).unwrap_or_default();
    source
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("//")
                && (trimmed.contains("to_json") || trimmed.contains("from_json"))
        })
        .count()
}

/// Every `.vl` file under `root`, recursively.
fn vl_files(root: &Path, into: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            vl_files(&path, into);
        } else if path.extension().is_some_and(|extension| extension == "vl") {
            into.push(path);
        }
    }
}

#[test]
fn json_usage_stays_within_the_sanctioned_sites() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan");
    // (relative path, allowed non-comment lines). `std/src/json.vl` is the
    // codec's own module and unrestricted; everything else is enumerated.
    let allowed: BTreeMap<&str, usize> = BTreeMap::from([
        // The audit's end state ("Final fixes", all landed): the id parses ride
        // `str.parse_i32` (`.connection` is an i32 now), error prints ride the
        // Debug derive, and todo persistence rides the codec. What remains:
        // the WS handshake's header read (`str::from_json_value` — JsonValue
        // as the documented dynamic-object accessor) and the throughput
        // benchmark's deliberate `to_json` (it MEASURES the derive path).
        ("std/src/rpc/server.vl", 1),
        ("benchmarks/src/throughput.vl", 1),
        // B711 S4: a key's own `Json` and `FromJson` impls — stored data
        // writes a key by `name()` and reads it back through `parse`
        // (struct-keys.md §4), as `std::json`'s impls for its own leaves do.
        ("std/src/key/erased.vl", 19),
    ]);
    let mut files = Vec::new();
    for root in ["std/src", "examples", "benchmarks"] {
        vl_files(&base.join(root), &mut files);
    }
    let mut violations = Vec::new();
    for path in files {
        let relative = path
            .strip_prefix(&base)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if relative == "std/src/json.vl" {
            continue;
        }
        let found = json_lines(&path);
        let permitted = allowed.get(relative.as_str()).copied().unwrap_or(0);
        if found != permitted {
            violations.push(format!(
                "{relative}: {found} json-usage line(s), {permitted} sanctioned"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "to_json/from_json usage moved outside the sanctioned table — if \
         deliberate, re-sanction it here AND in proposal/p6-followups.md \
         (\"Final fixes\"):\n{}",
        violations.join("\n")
    );
}
