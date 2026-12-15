//! Embeds the `std` and `macro_std` package trees — and the native backend's
//! runtime crate — into the binary.
//!
//! Walks `vilan/std` and `vilan/macro_std` at the workspace root and generates
//! `$OUT_DIR/embedded_std.rs`: a sorted `FILES` table of
//! `("std/src/print.vl", include_str!(..))` entries plus a `CONTENT_HASH` over
//! the whole set. The hash keys the on-disk materialization cache
//! (`~/.vilan/std-cache/<hash>/`), so a rebuilt binary with different std never
//! reads a stale cache.
//!
//! `crates/vilan-rt` is embedded the same way under its OWN table and its own
//! hash (`RT_FILES`, `RT_CONTENT_HASH`, tracker F19): the emit-Rust backend
//! writes a cargo project that depends on that crate by path, and a released
//! toolchain has no source sibling to point at. Two tables rather than one
//! because the two trees move independently — a std edit must not re-materialize
//! the runtime, and a runtime edit must not invalidate every machine's std cache.
//!
//! `include_str!` makes every embedded file a compile input of this crate
//! (edits re-embed automatically); the `rerun-if-changed` directives on the
//! directories cover the set itself changing (files added or removed). This
//! lives in its own leaf crate so a std edit relinks the binaries without
//! recompiling the compiler.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let vilan_root = manifest_dir.join("../../vilan");
    let out_path = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("embedded_std.rs");

    let mut files = Vec::new();
    for package in ["std", "macro_std"] {
        let root = vilan_root.join(package);
        assert!(
            root.join("vilan.toml").is_file(),
            "embedded-std build: {} is not a package directory (missing vilan.toml) — \
             is this a complete checkout?",
            root.display()
        );
        collect(&root, Path::new(package), &mut files);
    }
    // Deterministic table and hash, independent of directory iteration order.
    files.sort();

    let mut generated = String::new();
    write_table(
        &mut generated,
        "CONTENT_HASH",
        "FILES",
        "The embedded `std` and `macro_std` package trees",
        &files,
    );

    let runtime_root = manifest_dir.join("../vilan-rt");
    let mut runtime_files = Vec::new();
    collect_rust(&runtime_root, Path::new("vilan-rt"), &mut runtime_files);
    assert!(
        runtime_files
            .iter()
            .any(|(key, _)| key == "vilan-rt/src/lib.rs"),
        "embedded-std build: {} holds no src/lib.rs — is this a complete checkout?",
        runtime_root.display()
    );
    // F18 slice 2, F40, F45 and A173 S2: the OPTIONAL runtime crates (`vilan-rt-sqlite`,
    // `vilan-rt-crypto`, `vilan-rt-signal`, `vilan-rt-term`) materialize BESIDE the runtime, under the same hash and
    // the same root, because the generated cargo manifest reaches each as a
    // sibling of the runtime path (the rulings keep them separate CRATES; they
    // are not separate caches). A program that reaches neither never names
    // them, so the extra files cost a materialization and nothing else.
    for optional in OPTIONAL_CRATES {
        let root = manifest_dir.join("..").join(optional.directory);
        collect_rust(&root, Path::new(optional.directory), &mut runtime_files);
        let library = format!("{}/src/lib.rs", optional.directory);
        assert!(
            runtime_files.iter().any(|(key, _)| *key == library),
            "embedded-std build: {} holds no src/lib.rs — is this a complete checkout?",
            root.display()
        );
    }
    runtime_files.sort();
    write_table(
        &mut generated,
        "RT_CONTENT_HASH",
        "RT_FILES",
        "The embedded `vilan-rt` source tree (tracker F19)",
        &runtime_files,
    );
    generated.push_str(&runtime_manifest(&runtime_root));
    for optional in OPTIONAL_CRATES {
        generated.push_str(&optional_manifest(
            &manifest_dir.join("..").join(optional.directory),
            optional,
        ));
    }

    // F1 M2 (D2a): the webview crate keeps a lockfile of its own, outside the
    // compiler's, and a desktop program's generated project is SEEDED with it
    // so every transitive crate starts at the version that lockfile was audited
    // with (`vilan-cli`'s `native.rs` writes it).
    let webview_lock = manifest_dir.join("../vilan-rt-webview/Cargo.lock");
    println!("cargo:rerun-if-changed={}", webview_lock.display());
    assert!(
        webview_lock.is_file(),
        "embedded-std build: {} is missing — is this a complete checkout?",
        webview_lock.display()
    );
    generated.push_str(&format!(
        "/// `vilan-rt-webview`'s own `Cargo.lock` (F1 M2, D2a): the versions its\n\
         /// audit and licence gates read, which a desktop program's generated\n\
         /// project starts from.\n\
         pub static RT_WEBVIEW_LOCK: &str = include_str!({:?});\n",
        webview_lock.canonicalize().unwrap()
    ));

    // native-ui.md P1 (R11): the GPU crate keeps a lockfile of its own too,
    // outside the compiler's, and seeds a `std::gfx` program's generated
    // project the same way (`vilan-cli`'s `native.rs` writes it).
    let gfx_lock = manifest_dir.join("../vilan-rt-gfx/Cargo.lock");
    println!("cargo:rerun-if-changed={}", gfx_lock.display());
    assert!(
        gfx_lock.is_file(),
        "embedded-std build: {} is missing — is this a complete checkout?",
        gfx_lock.display()
    );
    generated.push_str(&format!(
        "/// `vilan-rt-gfx`'s own `Cargo.lock` (native-ui.md R11): the versions\n\
         /// its audit and licence gates read, which a `std::gfx` program's\n\
         /// generated project starts from.\n\
         pub static RT_GFX_LOCK: &str = include_str!({:?});\n",
        gfx_lock.canonicalize().unwrap()
    ));

    let mut out = fs::File::create(&out_path).unwrap();
    out.write_all(generated.as_bytes()).unwrap();
}

/// Appends one `(hash, table)` pair to the generated module.
fn write_table(
    generated: &mut String,
    hash_name: &str,
    table_name: &str,
    what: &str,
    files: &[(String, PathBuf)],
) {
    let mut hasher = Fnv1a64::new();
    for (key, path) in files {
        hasher.write(key.as_bytes());
        hasher.write(&fs::read(path).unwrap());
    }
    generated.push_str(&format!(
        "/// A hash of every path and its contents in [`{table_name}`] — the key of\n\
         /// its materialization cache directory.\n\
         pub static {hash_name}: &str = \"{:016x}\";\n\n",
        hasher.finish()
    ));
    generated.push_str(&format!(
        "/// {what}, as (path relative to the\n\
         /// materialization root, contents) — sorted by path.\n\
         pub static {table_name}: &[(&str, &str)] = &[\n"
    ));
    for (key, path) in files {
        generated.push_str(&format!(
            "    ({:?}, include_str!({:?})),\n",
            key,
            path.canonicalize().unwrap()
        ));
    }
    generated.push_str("];\n\n");
}

/// An optional runtime crate: its directory beside `vilan-rt`, and the name of
/// the generated static its materialized manifest is written into.
struct OptionalCrate {
    directory: &'static str,
    manifest_static: &'static str,
    item: &'static str,
}

/// The crates `vilan-rust`'s `OptionalCrates` names — each a runtime surface
/// that takes a crates.io dependency `vilan-rt` must not.
const OPTIONAL_CRATES: &[OptionalCrate] = &[
    OptionalCrate {
        directory: "vilan-rt-sqlite",
        manifest_static: "RT_SQLITE_MANIFEST",
        item: "F18 slice 2",
    },
    OptionalCrate {
        directory: "vilan-rt-crypto",
        manifest_static: "RT_CRYPTO_MANIFEST",
        item: "F40",
    },
    OptionalCrate {
        directory: "vilan-rt-signal",
        manifest_static: "RT_SIGNAL_MANIFEST",
        item: "F45",
    },
    // F164: the dual-stack listener `vilan-rt-signal` reaches by a path
    // dependency (`../vilan-rt-net`) — like the image core, named by no
    // generated manifest, materialized because a sibling's manifest names it.
    OptionalCrate {
        directory: "vilan-rt-net",
        manifest_static: "RT_NET_MANIFEST",
        item: "F164",
    },
    OptionalCrate {
        directory: "vilan-rt-term",
        manifest_static: "RT_TERM_MANIFEST",
        item: "A173 S2",
    },
    OptionalCrate {
        directory: "vilan-rt-poll",
        manifest_static: "RT_POLL_MANIFEST",
        item: "F160",
    },
    // M185: `std::image`'s glue, and the codec core it reaches by a path
    // dependency (`../vilan-image`) — the one optional crate with a sibling
    // dependency of its own, which is why the core materializes here too
    // though no generated manifest names it.
    OptionalCrate {
        directory: "vilan-rt-image",
        manifest_static: "RT_IMAGE_MANIFEST",
        item: "M185",
    },
    OptionalCrate {
        directory: "vilan-image",
        manifest_static: "IMAGE_CORE_MANIFEST",
        item: "M185",
    },
    // F1 M2: `std::window`'s webview (`wry` + `tao`). Outside the compiler's
    // workspace (D2a), embedded like every other optional crate all the same.
    OptionalCrate {
        directory: "vilan-rt-webview",
        manifest_static: "RT_WEBVIEW_MANIFEST",
        item: "F1 M2",
    },
    // native-ui.md P1: `std::gfx`'s GPU window (`wgpu` + `winit`). Outside
    // the compiler's workspace (R11), embedded like the webview.
    OptionalCrate {
        directory: "vilan-rt-gfx",
        manifest_static: "RT_GFX_MANIFEST",
        item: "native-ui.md P1",
    },
];

/// The `Cargo.toml` a materialized optional crate carries — [`runtime_manifest`]'s
/// twin, and the one place the two differ is the point: these crates HAVE
/// dependencies (that is why each is a crate of its own), so the
/// `[dependencies]` block is copied through from the real manifest rather than
/// emptied. The workspace-only `[lints]` block is what is dropped.
fn optional_manifest(root: &Path, optional: &OptionalCrate) -> String {
    let path = root.join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", path.display());
    let manifest = fs::read_to_string(&path).unwrap();
    let package = block_of(&manifest, "[package]");
    let dependencies = block_of(&manifest, "[dependencies]");
    // A173 S2: a PLATFORM's dependencies (`vilan-rt-term`'s `libc` on unix,
    // `windows-sys` on Windows) are dependencies too, and kept the same way.
    let mut platform_dependencies = String::new();
    let mut rest = manifest.as_str();
    while let Some(start) = rest.find("\n[target.") {
        let header_end = rest[start + 1..]
            .find('\n')
            .map_or(rest.len(), |offset| start + 1 + offset);
        let header = &rest[start + 1..header_end];
        if header.ends_with(".dependencies]") {
            platform_dependencies.push_str("\n\n");
            platform_dependencies.push_str(block_of(rest, header));
        }
        rest = &rest[header_end..];
    }
    // gfx-dev-host.md S1: a crate's FEATURES say which of its optional
    // dependencies are on (`vilan-rt-gfx`'s `native`, on by default, is what
    // brings `vilan-rt` in), so its `[features]` block is kept too.
    let features = if manifest.contains("\n[features]\n") {
        format!("\n\n{}", block_of(&manifest, "\n[features]\n").trim_start())
    } else {
        String::new()
    };
    let generated =
        format!("{package}\n\n{dependencies}{platform_dependencies}{features}\n\n[workspace]\n");
    format!(
        "/// The `Cargo.toml` `{}` is materialized with ({}):\n\
         /// the real crate's `[package]`, `[dependencies]` and `[features]` blocks plus a\n\
         /// `[workspace]` of its own. Unlike [`RT_MANIFEST`] the dependencies are\n\
         /// KEPT — having them is why this crate exists apart from the runtime.\n\
         pub static {}: &str = {generated:?};\n",
        optional.directory, optional.item, optional.manifest_static
    )
}

/// One `[header]` block of a manifest, from the header to the next one.
fn block_of<'a>(manifest: &'a str, header: &str) -> &'a str {
    let start = manifest
        .find(header)
        .unwrap_or_else(|| panic!("the manifest declares {header}"));
    let block = &manifest[start..];
    let end = block[1..]
        .find("\n[")
        .map(|offset| offset + 2)
        .unwrap_or(block.len());
    block[..end].trim_end()
}

/// The `Cargo.toml` the materialized runtime carries.
///
/// It is GENERATED from the real one rather than embedded verbatim, because the
/// real one is a workspace member: its `[lints] workspace = true` resolves only
/// inside this repository's workspace and would refuse to build anywhere else.
/// So the `[package]` block is copied through (name, version, edition, licence,
/// description — the identity a dependent's lockfile records) and the rest is
/// written here: an empty `[dependencies]`, because the crate has none by rule,
/// and a `[workspace]` of its own so cargo stops walking up out of the cache.
fn runtime_manifest(runtime_root: &Path) -> String {
    let path = runtime_root.join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", path.display());
    let manifest = fs::read_to_string(&path).unwrap();
    let start = manifest
        .find("[package]")
        .expect("vilan-rt's manifest declares [package]");
    let block = &manifest[start..];
    let end = block[1..]
        .find("\n[")
        .map(|offset| offset + 2)
        .unwrap_or(block.len());
    let package = block[..end].trim_end();
    let generated = format!("{package}\n\n[dependencies]\n\n[workspace]\n");
    format!(
        "/// The `Cargo.toml` [`RT_FILES`] is materialized with — the real crate's\n\
         /// `[package]` block, an empty `[dependencies]` and a `[workspace]` of its\n\
         /// own (the real manifest's `[lints] workspace = true` resolves only inside\n\
         /// this repository).\n\
         pub static RT_MANIFEST: &str = {generated:?};\n"
    )
}

/// Collects every `.vl` and `vilan.toml` under `directory` into `files` as
/// (forward-slash key relative to the toolchain root, absolute path), and emits
/// `rerun-if-changed` for each directory so added or removed files regenerate
/// the table.
fn collect(directory: &Path, prefix: &Path, files: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", directory.display());
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let relative = prefix.join(entry.file_name());
        if path.is_dir() {
            collect(&path, &relative, files);
        } else if path.extension().is_some_and(|extension| extension == "vl")
            || entry.file_name() == "vilan.toml"
        {
            files.push((key_of(&relative), path));
        }
    }
}

/// Collects every `.rs` file under `directory` into `files` as (forward-slash
/// key relative to the materialization root, absolute path) — [`collect`]'s
/// twin for the runtime crate, whose sources are Rust rather than vilan. Its
/// `Cargo.toml` is deliberately NOT collected: [`runtime_manifest`] generates
/// the one the cache carries. A `.wgsl` file is source too (native-ui.md P1:
/// `vilan-rt-gfx`'s shader, which its renderer `include_str!`s).
fn collect_rust(directory: &Path, prefix: &Path, files: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", directory.display());
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let relative = prefix.join(entry.file_name());
        if path.is_dir() {
            // F1 M2: a crate root's own `target/` is build output, never
            // source — and the webview crate, its own workspace outside the
            // compiler's, HAS one (its build scripts write `.rs` files there).
            if is_crate_target(prefix, &entry.file_name()) {
                continue;
            }
            collect_rust(&path, &relative, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "rs" || extension == "wgsl")
        {
            files.push((key_of(&relative), path));
        }
    }
}

/// Whether `name`, under `prefix`, is a crate root's `target/` directory: the
/// prefix is the crate's own directory name alone (`vilan-rt-webview`), one
/// component deep.
fn is_crate_target(prefix: &Path, name: &std::ffi::OsStr) -> bool {
    name == "target" && prefix.components().count() == 1
}

/// A collected file's table key: its path relative to the materialization root,
/// forward-slashed on every platform so the generated table is identical
/// wherever it was built.
fn key_of(relative: &Path) -> String {
    relative
        .components()
        .map(|component| component.as_os_str().to_str().unwrap())
        .collect::<Vec<_>>()
        .join("/")
}

/// FNV-1a, 64-bit — tiny, dependency-free, and stable across builds. The hash
/// only keys a cache directory; it has no security role.
struct Fnv1a64(u64);

impl Fnv1a64 {
    fn new() -> Self {
        Fnv1a64(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}
