# AGENTS.md — briefing for coding agents

Read this fully before touching code. `CLAUDE.md` states the contract (correctness over
speed of delivery, refactor-first, proven-before-implemented, root causes over
symptoms); this file is the map and the accumulated scar tissue. Where the two seem to
conflict, `CLAUDE.md` wins. `WISDOM.md` is the method behind both: symptoms mapped to
likely causes, the principles (C1 onward) with when they hold and how to check them, and
the cases they came from, by tracker id and commit. Start there when a golden moves, a leg
is red only in CI, the backends disagree, or an answer is wrong only after an edit.

## The lay of the land

Rust workspace, seventeen crates, plus the language's own tree:

- `crates/vilan-core` — the whole compiler as a library. Pipeline order: `lexing.rs` /
  `token.rs` → `parsing.rs` (a handwritten recursive-descent frontend; replaced
  chumsky 2026-07-22, `proposals/projects/vilan/proposal/frontend.md`) → AST in `node.rs` → macro
  expansion in `macros.rs` (with `interpreter.rs`, the native evaluator that
  must stay behaviorally equivalent to emitted JS) → `elements.rs`
  (element-syntax desugar) and `lift.rs` (the expression-lifting rewrite;
  both hooked at every parse entry — `lib.rs`, the CLI, the module loader,
  macro expansion; the formatter deliberately receives raw, un-lifted trees)
  → `analyzer.rs` (type solving + the inferred effects: `async_infer.rs`,
  `platform_color.rs`, `context.rs`, `call_graph.rs`, `const_eval.rs`) →
  `transformer.rs` (JS emission). Shared type machinery in `type_.rs`;
  diagnostics in `error.rs` — there is a house diagnostics standard, so match
  the shape of existing messages; `formatter.rs` is `vilan fmt`. Also in this
  crate: `bindgen/` (`vilan bindgen`, generating `external` bindings from
  `.d.ts` files, `proposals/projects/vilan/proposal/bindgen.md`) and `leak_tally.rs` (per-site leak
  instrumentation the test suite reads — not a compile stage). A dependency that is not a
  `path` comes from `git_dep.rs` (a pinned repository, fetched into `~/.vilan/git-deps`) or
  `registry.rs` (the local package registry, `~/.vilan/registry`, `local-registry.md`: a
  version prefix resolved offline to a directory, and `vilan registry`'s writes); both answer
  a directory and `manifest.rs`'s `resolve_dependency_edges` takes it from there.
- `crates/vilan-cli` — the `vilan` binary and the end-to-end suites
  (`tests/corpus.rs`, `cancellation.rs`, `rpc_http.rs`, `streaming.rs`,
  `transport_robustness.rs`, …).
- `crates/vilan-lsp` — the language server.
- `crates/vilan-ide` — the editor-facing queries the language server and the web
  playground SHARE (K9, `proposals/projects/vilan/proposal/playground-completion.md` §3): the line
  index, the completion engine, and the navigation primitives it reads. It depends on
  `vilan-core` and nothing else on purpose, so it builds wherever core does —
  including `wasm32-unknown-unknown`, where the language server's tower-lsp/tokio
  stack cannot follow. A completion behavior belongs here, not in `vilan-lsp`, whose
  `line_index.rs` is only a newtype speaking `lsp_types` at the protocol edge.
- `crates/vilan-embedded` — embeds the std source into the binary, and since
  F19 the `vilan-rt` source beside it; it also owns the `~/.vilan` cache layout
  (`std-cache`, `check-cache`, `git-deps`, `rt-cache`) and the local package registry's
  root (`registry`, or `VILAN_REGISTRY`), so nothing else names a cache root.
- `crates/vilan-wasm` — the compiler as a WebAssembly module; the web
  playground's engine (`proposals/projects/vilan/proposal/web-playground.md`). The compile logic is
  plain Rust tested natively on the host; the `wasm_bindgen` layer at the
  bottom is a thin type-conversion shim, not where behavior lives.
- `vilan/std/src/*.vl` — the standard library, written in vilan. std loads as its own
  package with root-scoped module resolution.
- `vilan/test/` — the corpus: `.vl` programs with **byte-identical** `.mjs` goldens.
- `vilan/docs/` — the user-facing book + spec; every fenced example compiles.
- The `proposals` sibling repo (`proposals/projects/vilan/proposal/…`, workspace-relative —
  N15 moved the design memory out of this tree) — design documents. Semantics
  are settled there **before** code; the proposal named in your work order is
  the spec for your change.
- `crates/vilan-rust` — the emit-Rust backend (F1 S1a, Order 37): the same `Program` the JS
  emitter reads, one `main.rs` out, a cargo project under `dist/native/<entry>/`; scoped to
  what the platform-free corpus and `std::http`/`std::json`/`std::db` need — no UI or rpc
  server yet.
- `crates/vilan-rt` — the runtime that emitted Rust links against: `Rc<str>`, `Vec`, the
  ordered `Map`/`Set`, `Shared`/`Captured` cells, `guarded` panics and node's `console.log`
  rendering, so a native binary prints byte-for-byte what the JS build prints. No
  dependencies beyond Rust's std, by rule.
- `crates/vilan-rt-sqlite` — `std::db` for emitted Rust (F18 slice 2; Order 39's R1): the
  first runtime surface to take a crates.io dependency (`rusqlite`, `bundled`), kept OUT of
  `vilan-rt` so that rule holds; a generated cargo project names it only when the program
  reaches `std::db`.
- `crates/vilan-rt-crypto` — OS randomness, SHA-384/512, HMAC and PBKDF2 for emitted Rust
  (F40, RULED (a)): `getrandom` is the one dependency, because OS randomness is a syscall
  `vilan-rt` could reach only through a crate or `unsafe`; the digests are hand-written, the
  crate's own code is `forbid(unsafe_code)`, and a generated cargo project names it only
  when the program reaches one of its bindings (optimized even in the dev profile).
- `crates/vilan-rt-signal` — a native server's graceful stop on SIGTERM/SIGINT/SIGHUP (F45;
  Order 43's R-i): installing a signal handler is FFI or a crate, so `ctrlc` (already the
  CLI's) lives here and routes the signals to `vilan_rt::http::request_termination`; the
  crate's own code is `forbid(unsafe_code)`, and a generated cargo project names it only
  when the program starts an HTTP server.
- `crates/vilan-rt-net` — a native server's IPv6 listening socket, bound DUAL-STACK as node's
  (F164): `IPV6_V6ONLY` is cleared between `socket()` and `bind()`, which std cannot reach, so
  the `setsockopt` is FFI (`libc`/`windows-sys`) here. It depends on nothing of vilan's and
  answers a std `TcpListener`; `vilan-rt-signal::install` registers it through
  `vilan_rt::http::set_ipv6_binder`, so it rides every program that starts a server, and
  `vilan-rt`'s unit tests take it as a dev-dependency.
- `crates/vilan-rt-term` — the terminal MODE behind `std::process::keys()` for emitted Rust
  (A173 S2, terminal.md Q3): raw mode is FFI (`tcsetattr` on unix, `SetConsoleMode` on
  Windows), so `libc`/`windows-sys` live here, with a signal handler that restores the
  terminal and re-raises; a generated cargo project names it only when the program reaches
  `keys()`. The KEYS are not here — std's `KeyDecoder` (vilan) decodes the bytes
  `vilan-rt`'s stdin pump reads, the same on both backends. Unlike its three siblings it
  cannot be `forbid(unsafe_code)`: every `unsafe` block carries its reason.
- `crates/vilan-rt-poll` — the event loop's readiness WAIT for emitted Rust (F160): blocking
  until one of several sockets is ready is FFI (`poll(2)` on unix, `WSAPoll` on Windows), so
  `libc`/`windows-sys` live here behind one call, `vilan_rt::executor::install_readiness`.
  Which sockets, which deadline and the loopback bell another thread rings are `vilan-rt`'s
  (`IoSource::interest`, `LoopWaker`); a generated cargo project names this crate only when
  the program starts a server, dials a WebSocket or reads stdin — without it the loop keeps
  its 1 ms tick. Its `unsafe` is the one FFI call per platform, with its reason.
  The loop can also be HOSTED (native-ui.md R8): `vilan_rt::executor::turn` /
  `Program::turn` run everything runnable and return what to wait for instead of
  blocking, the host's wake (`install_host`) is called by every `LoopWaker`, a
  termination and the socket helper, and `vilan_rt_poll::install_hosted` adds
  that helper (`Poller`), a thread that exists only while sockets are watched and
  waits only BETWEEN turns — so program code (window events included) runs only
  inside a turn. The owned loop (`block_on`, `run_pending`) is the same `drive`
  in the mode that blocks; `vilan-rt-poll/tests/support` is the reference host.
- `crates/vilan-rt-webview` — `std::window` for emitted Rust (F1 M2, native-objective.md
  D2/D2a): a desktop window showing a web page in the OS webview, through `wry` + `tao`. NOT a
  workspace member — the root manifest EXCLUDES it, and it keeps its own `Cargo.lock`,
  because the Linux half is the gtk3 stack, which carries an unsound advisory with no gtk3
  fix (RUSTSEC-2024-0429), licences outside the compiler's `about.toml` (MPL-2.0, Apache-2.0
  WITH LLVM-exception) and a pin that would drag the compiler's own `toml` back. So no
  workspace gate reaches it: `scripts/ci-local.sh webview` (ci.yml's `webview` job) runs
  its fmt, clippy, tests, audit (that advisory ignored by name), its own notices
  (`crates/vilan-rt-webview/about.toml`, `THIRD-PARTY-NOTICES.txt`) and the xvfb end-to-end
  proof (`crates/vilan-cli/tests/desktop_shell.rs`), and the `windows` leg cross-lints it. It
  is still embedded like its siblings, with its lockfile (`RT_WEBVIEW_LOCK`), which seeds a
  desktop program's generated project. Threading: the platform loop owns the main thread
  (`vilan_rt_webview::run`), the program and its executor run on a second one, and an open
  window is an `IoSource` the shell wakes through a `LoopWaker`. Building or running it
  locally needs `libwebkit2gtk-4.1-dev` and `libgtk-3-dev` (and `xvfb` for the proof).
- `crates/vilan-rt-gfx` — the GPU graphics layer, the Rust half of `std::gfx` (native-ui.md
  part P1; its section 9 RULED): a `Scene` of primitives in dp (rounded rectangle with
  gradient and per-side border, analytic shadow, text run, underline, image; clip, transform,
  opacity layer), drawn by a renderer of its own on `wgpu` (instanced quads, shapes from a
  signed distance in the shader, paint order by an overlap test, R14) into a `winit` window or
  an offscreen texture read back as RGBA; text shaped by `parley` and rasterised by `swash`
  behind a crate-private interface (R15) into a glyph atlas with mask and colour pages that
  evicts. NOT a workspace member (R11: weight, 368 packages in its lockfile; the audit is clean, and
  every licence is on the compiler's list but BSL-1.0, accepted in its own `about.toml` for
  `arboard`'s two Windows-only packages `clipboard-win` and `error-code`, to revisit under F181),
  so it keeps its own `Cargo.lock`, `about.toml` and
  `THIRD-PARTY-NOTICES.txt`, and `scripts/ci-local.sh gfx` (ci.yml's `gfx` job) runs its fmt,
  clippy, tests, audit and notices; the `windows` leg cross-lints it. LINKED BY USE: a program
  that reaches `std::gfx` (`vilan/std/src/gfx.vl`, every extern `__gfx_*`) names it in its
  generated project, seeded with its `Cargo.lock` (`RT_GFX_LOCK`); the embed carries its
  `.wgsl` shader with its `.rs` files. PATHS (gfx-path.md, RULED; `src/path/`) are coverage
  masks `zeno` makes at the device size, kept in the glyph atlas under `AtlasKey::Path` (over
  256 pixels a side, a texture of their own) and drawn as a tinted sprite; the SVG parser is
  the crate's own (`path/svg.rs`), because `zeno`'s validator drops truncated data silently.
  Its `src/host/` is the program's side: the extern
  functions (a window crosses as its id, a frame as a token, a primitive as numbers, an event
  as a kind code and numbers read one at a time) and the HOST (R8): the emitted `main` calls
  `vilan_rt_gfx::host::install()` first and the host's `run_pending` / `block_on` in place of
  the executor's, so `winit`'s loop owns the main thread and turns the program inside its
  handlers — program code only inside a turn, a window event queued on the window's
  `IoSource` first, frames only on demand, a failure out of a turn raised again after the
  loop. Never keep a `wgpu` object in a `thread_local!` that drops: wgpu reads thread-local
  storage of its own while dropping, and at thread exit the process aborted. A program
  reaching both `std::window` and `std::gfx` is refused by name. The end-to-end proof is
  `crates/vilan-cli/tests/gfx_window.rs` (the example under xvfb with pointer input injected
  through XTEST by `examples/x11_input.rs`, and its offscreen goldens in
  `crates/vilan-cli/tests/gfx/`), run by the `gfx` leg, which builds the compiler. Its golden images
  (`tests/golden/`, tolerance one per channel) and the window example's xvfb proof skip with a
  printed reason where there is no software adapter (Mesa's `mesa-vulkan-drivers`) or no
  `xvfb`, and are REQUIRED under `VILAN_REQUIRE_GFX=1`; regenerate the goldens with
  `VILAN_REGENERATE_GFX_GOLDENS=1` and LOOK at every image before committing it. Its test
  font (Noto Mono, OFL-1.1, `tests/fonts/`) is test data; the crate bundles no font.
  Its `src/ui/` is `std::ui`'s element tree (native-ui.md P2): the RETAINED tree lives here, in
  one `taffy` tree per program with the solver (flexbox for rows and columns, a one-cell grid for
  stacks), and a vilan element is a handle on it (`host::ui`'s `Node`, freed when it has neither
  a handle nor a parent); text measures itself through the text system during layout, layout and
  paint are separate passes, and every box is snapped with `Units`' rule, the renderer's. Part P3
  made it incremental and interactive: every element keeps its subtree's nested `Scene` and a
  change invalidates the one element and the chain above it. That scene is in the element's OWN
  coordinates, placed by its parent's (`SceneBuilder::scene_at`: a whole-pixel offset the encoder
  adds after snapping, so the pixels are the window-coordinate ones), and a box that only moved
  invalidates its parent, not itself (F170; `scene_reads_size` says when a one-pixel change of
  snapped size repaints it). The solver re-runs only taffy's dirty
  chains and the snap visits only those (pinned against a full snap); the root's viewport cell is
  a FIXED grid track — an `auto` one made every re-solve ask the root's content sizes, which taffy
  keys by the parent's size, so the first re-solve after a resize re-measured every leaf. Style
  is LAYERS per `style(..)` call (`ui/style.rs`, conditions resolved host-side), and hit testing,
  routing with bubbling, focus and scrolling are `ui/input.rs`; the tree answers a `Route` and the
  HOST calls the vilan handlers with nothing borrowed (`host::ui::run_route`, `stop`). A change to
  a mounted tree asks its window for a frame (`host::ui`'s `change`). `vilan/std/src/ui.vl`'s
  `__ui_*` externs ride `std::gfx`'s host table and reach; its end-to-end proofs are
  `crates/vilan-cli/tests/ui_screen.rs` (recorded rectangles, goldens, a window) and
  `ui_interaction.rs` (the counter with no window against a recorded listing, then by XTEST
  pointer and keyboard; the 10,000-row list scrolled and clicked), in the same `gfx` leg.
  `crates/vilan-rt-gfx/examples/ui_measure.rs` prints the layout and paint costs (release).
  ICONS (gfx-path.md S3; `ui/icon.rs` has the rules): the `icon` element draws an `Icon` (path
  data, box, paint) through the path primitive, in the inherited TEXT colour, at its `size` or
  the inherited text size; decorative unless labelled. `host/ui/icons.rs` parses the data once
  per program per data, and malformed data FAILS the program naming the byte. Its screen in
  `ui_screen.rs` (`--icons`) has its own listing and goldens (`tests/ui/icon-rects.txt`,
  `icons-{100,150}.png`). ICON SETS (S4, R11) are generated packages outside std: Lucide's is
  `vilan/packages/lucide` (a `[library]` at `version = "0.1.0"`, taken from the local registry
  as `lucide = "0.1"`; `src/icons` its `generated` root), made by
  `scripts/lucide-native.mjs` from a pinned `lucide-static` tarball fetched OUTSIDE the
  repository (`generate <package dir> vilan/packages/lucide`; the README has the steps).
  Never edit `src/icons/lib.vl` or `icons.tsv`: `vilan-cli/tests/lucide_package.rs` holds the
  source to the script's `render` of the data, and the GPU crate's `path/lucide_sweep.rs`
  draws every icon against `tiny-skia` (a dev-dependency). That sweep found two `zeno`
  stroker defects, fixed before stroking in `path/mod.rs`'s `stroke_outline`: a DOT (a
  contour within `zeno`'s 0.01 merge distance, Lucide's `h.01`) drew nothing, and a round
  join turning back 180 degrees drew flat.
  Reactive children (R9: `each`, `when`, `swap` in `ui.vl`) keep their place through a `Marker`
  element (never laid out, painted, hit or listed) and change the tree only by `insert_before`
  (a move when the element is already there) and `remove`, which is FINAL: it drops the
  subtree's handlers (B738), so the host drops them with the tree no longer borrowed. The xvfb
  suites share `crates/vilan-cli/tests/support/xvfb.rs`, whose `Running` ends its run's whole
  process group on drop (N198). `std::ui::kit` (P4) is vilan in `vilan/std/src/ui/kit/`, one
  PLURAL-named file per component (`buttons.vl` for `button`, `lists.vl` for `virtual_list`: a
  module and an item of one name are ambiguous) re-exported by `ui/kit.vl`. The controls' only
  host part is an EDITED text (`UiTree::text_edit`): a text shaped with each grapheme's box
  (`text/editing.rs`, recorded only when asked) that paints its own caret and selection and
  answers where a point or a step lands, in the program's UTF-16 indices.
  `vilan/examples/ui-todo` is their exit test, in `ui_interaction.rs` with its own recorded
  listing (`tests/ui/todo-check.txt`). The text input and the text area (P5,
  `text_areas.vl`) share ONE editor, `ui/kit/editing.vl` (keys, pointer, undo); an index
  at a soft wrap is on the LOWER visual line (`text/editing.rs`'s head is the rule), and the
  tree's caret questions read the layout at the laid-out width (`laid_out_at`, set by the
  snap), never only the painted one. `vilan/examples/ui-notes` is the area's exit test
  (`tests/ui/notes-check.txt`). The virtual list is plain vilan over a `scroll` (a column
  as tall as every row, the rows above the window as its top padding, the window an `each` over
  a cell of its items); what it needed from the host is `on_resize` (told after a layout, and
  `__ui_layout` lays out again when a handler changed the tree), an offset kept unclamped while
  a layout is pending (`ScrollState::measured_at`), and Tab's reveal of an element with no box
  yet waiting for the next layout (`pending_reveal`). Its ESTIMATED form (F174) measures each
  built row by its solver height before snapping (`__ui_node_number(node, 7)`), keeps the heights
  in `ui/kit/heights.vl` (two Fenwick trees, unmeasured rows at the measured mean), anchors the
  offset by `lists.vl`'s `Hold` rule, and past 4,194,304 dp lays the column out relative to a base
  kept in `f64` so no box carries a large `f32`; its exit test is the example's `--varied` mode
  (`tests/ui/virtual-list-varied-check.txt`). POINTER CAPTURE (F172, `ui/input.rs`'s
  module doc is the rule): the press's target (`UiTree::pressed`) gets every move and the release
  until the button comes up; `pressed` holds on its chain, `hovered` stays geometric, the click is
  decided by where the release lands; removal and `release_pointer` end it. Presses in a row are
  counted in the tree by the time the input CARRIES (`Input::Pressed { time }`, stamped by the
  shell; a delivered press carries 0), so the tree's pins choose the clock. The host asks
  `UiTree::refresh_hover` after every layout pass, so content moving under a still pointer moves
  the hover in the same frame. ELEMENT TIMERS (F176, `ui/timers.rs`'s module doc is the rule) live
  in the tree beside the handlers and end with them (`remove`, `free`); the tree reads no clock,
  and `host/ui/timers.rs` arms ONE executor timer for the earliest, so the shell's `wait_for`
  needs no timer input of its own. The window's focus (winit's `Focused`) is event kind 11.
  The kit's editor uses them for the caret's BLINK (a host flag on the edited text,
  `text_caret_shown`: a repaint of its chain, no layout) and a drag held past the edge;
  a `--check` listing STOPS the timers' clock with `ui::advance_clock` and steps it, so
  no listing reads the wall clock (`host/ui/timers.rs`, "A stopped clock").
  Cut, copy and paste are the editor's too; a `--check` listing pastes through
  `gfx::use_memory_clipboard` (an in-memory backend behind the same worker), never the
  system's. A key with Ctrl or Super held types no text (`host/input.rs`'s `types_text`).
  THE CLIPBOARD (F173) is `host/clipboard.rs` over `arboard` (its only user), one object on a
  thread of its own; its xvfb proof is `gfx_window.rs`'s, through `x11_input clipboard`. Never run
  a clipboard-touching mode against the session's display: tests run it under `xvfb-run` only.
  ACCESSIBILITY (P5): `ui/access.rs` turns the tree into an `accesskit` tree (pure; pinned by
  `ui/access/tests.rs` and by the examples' `--check` listings through
  `Element::accessibility()`) and plans an assistive tool's action as the focus, reveal,
  pointer, key and text input a person would give; `host/access.rs` keeps one
  `accesskit_winit` adapter per window (a window is made hidden, given its adapter, then
  shown), publishes after a turn only while a tool listens, and carries actions out in a
  turn. Its AT-SPI proof is `ui_interaction.rs`'s accessibility test on a private bus
  (`tests/support/atspi.rs`), skipped without at-spi2-core. Never start AT-SPI's launcher
  without a private `XDG_RUNTIME_DIR` and `GSETTINGS_BACKEND=memory`: it takes the user's
  `$XDG_RUNTIME_DIR/at-spi/bus` and writes the accessibility switch into their dconf.
- `crates/vilan-rt-gfx-node` — the JavaScript dev host's node addon (gfx-dev-host.md, slices
  S2 and S3): a `cdylib` over the GPU crate's host proper (`default-features = false`), outside
  the workspace with its own lockfile (a subset of the GPU crate's), `about.toml` and notices, in
  the `gfx` and `windows` legs. Every `__gfx_*` and `__ui_*` extern is exported under its own
  name (`src/exports.rs`, `src/ui.rs`; its unit test walks std's source both ways); N-API and
  libuv are declared in `src/napi.rs` and looked up in the running node at load (the only two
  modules allowing `unsafe` are that and `src/uv.rs`). The loop is the paper's design B: libuv
  handles on node's loop pump `winit` without blocking (Windows and macOS: a 4 ms timer while a
  window is open); element timers ride a second timer, the contract's alarm. An animation is
  PACED (`src/pacing.rs`, rule 1): after a frame that asked for the next, node's own turns stop
  pumping and a frame-clock thread wakes the loop shortly before the display's next refresh, so
  a present that waits for the display never holds node's turns. A program's throw and a
  `process.exit` inside a callback are KEPT and handed to node only after the window system's
  callback has returned (`loader.cjs` captures node's uncaught path for the duration and defers
  the exit), and node's `exit` tears the windows down; nothing is left to a thread-local's
  destructor (Windows crashed both ways). The compiler emits for it when the CLI asks
  (S4): `vilan run` alone sets `BuildOptions::dev_host` (`vilan-core`'s `DevHost`), and a JS
  build that reaches a `__gfx_*`/`__ui_*` extern then carries `loader.cjs` in its prelude and
  calls the addon through it; any other JS build of a GPU program is refused (R4, R11).
  `crates/vilan-cli/src/dev_host.rs` finds the addon (beside `vilan`, versioned or plain;
  `VILAN_GFX_NODE_ADDON` overrides it for development and tests) and holds the watcher's
  loopback link to the app: a save stops it gracefully, keeps its windows' places
  (`src/places.rs`) and hands them to the next round. `run --watch` and `run --inspect` run
  on the dev host whatever backend was named, with one info line (R3).
  `crates/vilan-cli/tests/gfx_node.rs`, `ui_node.rs` (every `std::ui` example's windowless
  mode prints the same on both hosts, and one runs in a window under node) and `dev_host.rs`
  (the watch restart, the breakpoint, the info line and the refusals) drive it through
  `vilan run`. It SHIPS (S5): every release archive carries it at its root as
  `<stem>-<version>.<ext>` with `THIRD-PARTY-NOTICES-gfx-node.txt`; on Linux it is a glibc
  build linked against glibc 2.28 in a digest-pinned manylinux_2_28 container
  (`scripts/gfx-addon-manylinux.sh`, asserted by `scripts/check-glibc-floor.sh`) beside the
  musl toolchain, and `loader.cjs` refuses a musl node or an older glibc before opening it.
  `scripts/dev-host-smoke.sh` runs `ui-counter --check` on the dev host from an unpacked
  archive (release.yml on each leg that runs its own target; the `gfx` leg on a hand-made
  one). `install.sh`, `install.ps1`, `vilan upgrade`, `npm-package.sh`, `brew-formula.sh`
  and `install-dev.sh` place it beside `vilan` and sweep other versions; `bump-version.sh`
  refreshes the excluded crates' lockfiles so `--locked` builds survive a bump.
  Its own tests (`tests/node.rs`, drivers in `tests/js/`) run under node in a window under xvfb;
  `VILAN_GFX_NODE_TEST_VSYNC_HZ` and `VILAN_GFX_NODE_TEST_NO_DESCRIPTOR` are their test-only
  switches (a present that waits for a refresh; X11 driven as Windows is).
- `crates/vilan-image` — `std::image`'s codec core (M185, proposal/image.md): decode with a
  header-checked pixel limit and EXIF orientation, a Lanczos3 resampler of its own (sines from
  additions and multiplications, so both backends get the same bits), crop, encode — over the
  `image` crate, with no vilan types in it, `forbid(unsafe_code)`. ONE implementation for both
  backends, pinned by its own unit tests on the host.
- `crates/vilan-rt-image` — the core's glue for emitted Rust (M185): the `__image_*` externs over
  `vilan-rt`'s `Bytes`; a generated cargo project names it only when the program reaches
  `std::image` (the codec crates optimized even in the dev profile), and it materializes beside
  `vilan-rt` with `vilan-image` beside it.
- `crates/vilan-image-wasm` — the core as a wasm32 C-ABI `cdylib` for node (M185): its build is
  COMMITTED as `vilan_image.wasm`, carried into the compiler as base64 by `vilan-core`'s build
  script and written into a bundle only when a program reaches the codec.
  `scripts/build-image-wasm.sh` rebuilds it reproducibly; the `wasm` CI leg byte-checks it.

## Definition of done (the gates)

1. **Full suite green by exit code.** `cargo nextest run --workspace` is the gate
   (`cargo test --workspace --no-fail-fast` is a correct, slower equivalent —
   `CLAUDE.md` §"Running the suite"); it must exit 0. Never judge success by
   grepping output: a piped grep masks the status, and a test target that fails
   to *compile* prints no `test result:` line at all. Capture the exit code
   explicitly — redirect and check the runner's own code, never pipe through
   `grep`/`head`/`tail` (`cargo nextest run --workspace > suite.log 2>&1; echo
   $?`) — and report that line verbatim.
2. **Corpus byte-identical** (`cargo test -p vilan-cli --test corpus`) unless the work
   order says otherwise. If an *existing* golden changes: stop and report — never
   regenerate. New goldens require rebuilding the debug binary first (`cargo build`);
   a stale binary silently writes wrong goldens.
3. **Docs compile** (`cargo test -p vilan-core --test docs`), and any change to std, a
   framework, or the language updates the affected `vilan/docs/` page in the same
   change-set.
4. **Per-case pins.** Every behavior added or changed gets its own tests in
   `crates/vilan-core/tests/inference/` (`assert_compiles`,
   `assert_compiles_and_runs`, `assert_fails`) — one pin per case, including the edge
   cases (multi-parameter, nested, mixed, ordering-sensitive), not one representative
   example. A known-but-unfixed gap is pinned `#[ignore]` with a comment saying why —
   and the reason must **lead with its tracker item id** (`#[ignore = "C13: …"]`), so
   the defect lives in the tracker and not in a test attribute. A gate enforces it
   (`crates/vilan-cli/tests/ci_ignored_pins.rs`): the id is one family letter and one
   to three digits, and an ignore that is deliberately NOT a bug — cost, a missing
   tool — is added to `DELIBERATE_NON_BUG_IGNORES` by its exact reason string.
   B145 split the old single 69k-line `tests/inference.rs` into subject modules of
   ONE binary: `main.rs` declares them, the harness is `support.rs`, and a new pin
   goes in the subject module that owns its area (a new subject is a new `mod`).
   The command is unchanged: `cargo test -p vilan-core --test inference`.
5. **`cargo fmt` after every Rust change.** It may reformat neighboring code —
   expected and desired. 4-space indent in Rust; full variable names (`parameter`,
   never `p`).
6. **`cargo clippy --workspace --all-targets -- -D warnings` before you call a Rust
   change done** — the exact CI leg (backlog N21), and it denies rustc's warnings
   too, so a helper you left behind is a failure rather than a log line. Exceptions
   live in ONE place, the root `Cargo.toml`'s `[workspace.lints.clippy]`, each with
   its reason; a per-site `#[allow]` carries a `reason = "…"`. Both this and
   `cargo fmt` run under `rust-toolchain.toml`'s pin, which is what makes your
   answer and CI's the same answer. A dependency change also owes
   `cargo audit --deny unsound` (its own CI leg) alongside the notices gate.
7. **The suite runs on 8 MiB test threads, and that is a MARGIN, not a
   licence** (N97). libtest gives every `#[test]` a 2 MiB thread, and the
   analyzer's expression walk spends one frame per level of source nesting —
   ~25.8 KiB of it unoptimized, ~1 KiB optimized, measured with
   `VILAN_DEPTH_STATS=1` over chains of known depth (Order 44's seal,
   2026-09-30, after its largest arms moved into their own `#[inline(never)]`
   methods; N128 read ~46.3 KiB, and the 11.3 KiB this said was an older
   optimized frame). A new arm with real locals belongs out of line too. Order 36's arms grew that
   frame while the recursion stayed put, and a nine-level module-cycle pin
   aborted the Windows shard with `0xc00000fd`; the fix was
   `.cargo/config.toml`'s `[env] RUST_MIN_STACK = "8388608"`, which cargo and
   nextest both hand to the test processes (a value written by the shell still
   wins — there is no `force`). **Do not raise it further, and do not lean on
   it**: a deeper frame is a finding, not a number to tune.
   `deep_nesting.rs`'s `a_thirty_level_chain_still_fits_libtests_own_two_mib_thread`
   pins a thread at the original 2 MiB so growth reds here rather than on
   Windows — and reds as an ABORT, since a stack overflow takes the process and
   prints no `FAIL` line to grep for. A test that genuinely needs more spawns
   its own worker with an explicit `stack_size` and says in a comment why that
   size (`deep_nesting.rs`'s 64 MiB is the model: it is sized so that the
   UNBOUNDED walk would still overflow it, which is what keeps the pin
   non-vacuous).

## Invariants and scar tissue (each of these has bitten before)

- **A new codegen helper in `transformer.rs` needs a matching `interpreter.rs` arm in
  the same change**, or the macro/native equivalence gate breaks.
- **Scalar-view classification goes only through `is_scalar_view_pointee` /
  `SCALAR_PRIMITIVE_NAMES`** (`type_.rs`). `bool` is an enum special-case that must
  appear in *every* view-pointee predicate, analyzer and transformer both — three
  drift sites have shipped real miscompiles.
- **Adding a variant to a core enum (`Type`, `Expr`, node kinds…) requires auditing
  every `_ =>` catch-all** that now silently mistreats it. Prefer exhaustive matches.
- **Never special-case a checker to quiet a pattern it rejects.** If legitimate std,
  corpus, or docs code trips a new check, that is a semantics-level event: stop and
  report it.
- **`.vl` probe files outside a package resolve no std** (no `Some`/`None`, no
  imports). Put probes in `vilan/test/` or a scratch directory carrying a
  `vilan.toml`.
- **A binary's std is its own, never the nearest checkout's (N168).** `vilan` and
  `vilan-lsp` compile against `$VILAN_STD` when it is set and otherwise against the std
  EMBEDDED at build time (materialized to `~/.vilan/std-cache/<hash>/`); they no longer
  walk a program's ancestors for `vilan/std`. A build re-embeds on every std edit, so
  `cargo run`/nextest see an edit after their build step; to run a binary against a tree
  you are editing without rebuilding, say so: `VILAN_STD=<checkout>/vilan/std`. A probe
  for a base compiler therefore needs no special place, and a std edit made while a suite
  runs changes nothing the running binaries read.
- **Writing vilan:** match arms need a trailing comma even after `{}` block bodies;
  pattern bindings use `let` (`Some(let x)`); `.vl` indentation is tabs — the
  formatter (`target/debug/vilan fmt`) is authoritative.
- **std `.vl` files must not dispatch macros at world-load.** Derives carry their own
  imports and can leak them into the deriving module — never depend on a leaked
  import.
- **Generic-inference traps:** a trait bound can fail to propagate through the second
  parameter of a two-parameter generic call (restructure toward single-parameter
  shapes); struct-literal fields do not direct generic-call inference — annotate via a
  `let` binding.
- **Numerics:** the JS-backed integers are `i53`/`u53` (a ±2^53 contract); unknown
  numeric suffixes are hard errors.
- **A new keyword lands in THREE places — and two of them are generated** —
  the lexer (`lexing.rs`, whose keyword table is the `KEYWORDS` const
  `read_identifier` looks up), the TextMate grammar
  (`editors/vscode/syntaxes/vilan.tmLanguage.json`), and the book's
  highlight.js theme (`vilan/docs/theme/vilan.js`). The `resource` keyword
  shipped with only the first and was caught twice, days apart. The same
  drift reaches the **primitive-type**, **attribute-marker**,
  **numeric-suffix** and **operator** lists that sit beside the keywords in
  both grammars (`SCALAR_PRIMITIVE_NAMES` and `NUMERIC_SUFFIXES` in
  `type_.rs`, `KNOWN_ATTRIBUTE_MARKERS` in `parsing.rs`,
  `TWO_CHARACTER_OPERATORS` in `lexing.rs` are the sources of truth); D15's
  audit found `i64`/`u64` still highlighted as valid types a release after
  they became a hard error. Since E91 the grammars' word-list halves are
  GENERATED from those tables: `crates/vilan-cli/tests/grammar_sync.rs`
  byte-holds every generated fragment — and what each grammar actually
  registers — to the compiler's tables on every suite run. A new keyword is a
  `KEYWORDS` row + a `Token` variant + a role row in grammar_sync.rs's
  `KEYWORD_ROLES`; then
  `VILAN_REGENERATE_GRAMMARS=1 cargo test -p vilan-cli --test grammar_sync generated`
  rewrites both grammars in place. Never hand-edit a generated fragment —
  only the structural rules (strings, elements, captures) are hand-written.
  Its sibling `crates/vilan-lsp/src/book_sync.rs` holds the LSP's 32
  keyword-hover deep links to the book's headings and
  `docs/appendix/editor.md` to the server's code-action titles, capabilities
  and settings (D18/D19).
- **`serve_build`'s content-type table is GENERATED too** — the third fragment in
  this tree that must never be hand-edited. The rows in `content_type_of`
  (`vilan/std/src/build.vl`) sit between `GENERATED(mime-table)` markers
  and are generated from `crates/vilan-core/tests/mime-table.tsv`, itself derived
  from the `mime-db` registry data by `scripts/regen-mime-table.py`.
  `crates/vilan-core/tests/mime_table_sync.rs` byte-holds the arms to the dataset
  on every suite run and gates the charset rule, the curated extension list, the
  §5.10 fence and the provenance. To add an extension: add it to `CURATED` in the
  script AND in the gate (both, deliberately — neither may move alone), refresh
  the dataset, then
  `VILAN_REGENERATE_MIME_TABLE=1 cargo test -p vilan-core --test mime_table_sync`.
- **A post-`analyze()` pass must be wired into BOTH pipelines** — `lib.rs`'s
  `analyze_source` (tests + LSP) *and* the CLI's duplicated sequence in
  `crates/vilan-cli/src/main.rs` — and verified with a CLI probe, not only an
  inference pin. A pass added to one place ships a check the other silently skips.
- **The panic fence is four sites, and a new pipeline entry point picks a
  side deliberately** (N19). The workspace deliberately does NOT build
  with `panic = "abort"` (the comment above `[profile.wasm-release]` in
  the root `Cargo.toml` records why): the long-lived surfaces fence
  their work in `catch_unwind` so a compiler panic degrades to one
  honest diagnostic instead of a dead process. The four sites:
  `crates/vilan-core/src/lib.rs`'s outer fence in
  `analyze_source_reclaimable` (covers lex/parse/lift — degrades to "no
  program" plus an internal-error diagnostic; before it, a panic
  unwound through `Document::analyze`'s join and aborted the language
  server, B40) and its inner fence in `analyze_source_unfenced` (around
  `analyze` + `post_analysis_passes` — the one that matters for tree
  reclaim); `crates/vilan-lsp/src/main.rs`'s per-request `fenced` seam
  (one bad request answers its fallback instead of locking the user out
  of every LSP feature); and `crates/vilan-lsp/src/document.rs`'s
  analysis thread (a panicked analysis becomes an internal-error
  document, never a re-raise through the join). There is no panic hook
  anywhere: the default hook's stderr write IS the "details are on
  stderr" every fence's diagnostic promises. On wasm32 the fence only
  holds if the target unwinds — the playground's instance-recycle path
  exists as the cover for when it does not, not as an optimization. The
  CLI is deliberately OUTSIDE the fence: `main.rs` imports `analyze`,
  not the fenced `analyze_source`, and joins its compiler thread with
  `.expect("compiler thread panicked")`, so a compiler panic in a
  one-shot `vilan build` double-panics and exits loudly — nothing there
  to keep alive, and a swallowed panic would be a wrong build. The rule
  for a fifth site: a new long-lived entry point into the pipeline (a
  server, a watcher, an editor surface) fences at its own boundary —
  catch, degrade to an honest internal-error answer, details left to
  stderr; a new one-shot entry takes the CLI's stance. Either way,
  write which and why at the site. A fence catches PANICS, and a stack
  overflow is not one — it aborts the process from any thread (N121) — so a
  long-lived thread that runs the analysis also DECLARES its stack
  (`vilan_core::stack_guard::with_declared_stack`, first thing in the thread,
  with the size it was spawned with): the analyzer's recursion funnels probe
  that declaration and panic short of the guard page, which the fence then
  catches. An undeclared thread's probe is inert.
- **Every lock RECOVERS from poisoning — no exceptions, and a test
  holds the line** (E97, ruled 2026-08-28: "do the safe thing, prevent
  a poisoned cache"). `.lock()`, `.read()` and `.write()` are followed
  by `.unwrap_or_else(std::sync::PoisonError::into_inner)` at every
  site in every crate's `src/`, because a *caught* panic (the fence
  above is four of them) is exactly how a poisoned mutex outlives the
  request that poisoned it — and one poisoned process-global turns a
  one-shot compiler bug into a language server that answers "internal
  error" for the rest of the session. The defect this closed was
  DRIFT, not absence (one file defended a cache in one function and
  not in its neighbour thirty lines later), so
  `every_lock_in_the_workspace_recovers_from_poisoning`
  (`crates/vilan-core/src/lib.rs`) scans the sources and fails on the
  next `.unwrap()`-ing lock anyone adds; an in-`src` test that must
  acquire a lock says `.expect("…")`. Recovery is only safe because
  these guards are held over whole-value inserts — build the value
  BEFORE you take the lock, or the recovered guard hands the next
  reader a half-written entry. Where a guard is held across
  panic-prone code, clear the entry before rebuilding it rather than
  leaving a stale one behind (`publish.rs`'s `plan_publish` is the
  worked example).
- **Git is scoped to your worktree.** A lane works in its own git worktree under
  `.claude/worktrees/<lane>`, on its own branch off `next`, and commits there —
  `git add <paths>` naming each file explicitly (never `-A`), with a
  `Co-Authored-By: Claude Fable 5 <noreply@anthropic.com>` trailer. It never
  pushes, tags, touches `main`/`next`, sets git identity, or regenerates a
  published artifact (goldens, `THIRD-PARTY-NOTICES.txt`, the homebrew seed)
  unless the work order says so. Run git from the worktree root, or via
  `git -C <worktree>`; never share a compound command with `cd` that could
  land in another checkout.
- **Four traps Order 40's lanes met, each now a rule** (N123). `cargo fmt` JOINS a
  `\`-continued string literal and leaves the next line's indentation inside the
  string, which `diagnostics_ledger.rs`'s
  `no_prose_literal_swallows_a_line_continuation` then reds on, so a multi-line `.vl`
  fixture in a Rust test is a `concat!` of one-line literals or a one-line program
  (a rowed diagnostic MESSAGE is still ONE `\`-continued literal, because the ledger
  reads it that way — re-read it after `cargo fmt`). `Document::semantic_tokens`
  (vilan-lsp) answers `(Span, TokenKind, u32)` — a BYTE span and a modifier bitset,
  not a line/character pair — so a modifier pin converts through the document's line
  index (`analyzed_index().range(span)`, as
  `a_window_answers_byte_for_byte_what_filtering_the_full_stream_answers` does)
  rather than trusting a helper that assumes positions. Any change to
  `vilan/docs/spec/grammar.md` gates `cargo test -p vilan-cli --test grammar_ebnf`
  and `--test grammar_sync` beside the docs pair (`markdown_golden`, `book_sync`).
  And every change to `vilan/std` gates `cargo test -p vilan-cli --test
  shared_census` — a committed per-file count of std's `Shared::new` sites, so two
  lanes that each add one merge textually clean and red together.

## How to work

- **Probe before you assert.** A five-line `.vl` program run through the freshly built
  binary (`cargo build`, then `target/debug/vilan run …`) beats speculation about
  semantics. Rebuild before trusting output.
- **Root causes.** Fix the general path; a special case that handles one input is a
  smell. If the general fix implies a refactor, say so in your report rather than
  building around the debt.
- **Read the named proposal sections first.** `proposals/tracker/backlog.md`
  (in the `vilan-lang/proposals` sibling repo) is the single planning surface
  (its Now/Next/Later block names what's active); the papers under
  `proposals/projects/vilan/proposal/` are the specs, and each backlog item cites the one
  that governs it. A work-order brief that names sections
  overrides this default. (Arcs move; the tracker is the pointer that stays
  true.)
- **Report honestly and compactly — your final message is the report,** not a
  separate file: what changed (files + why), what you ran with exact exit
  codes, what you did *not* verify, open questions. A true "unverified" is
  worth more than a false "works".

## Stop conditions (report instead of proceeding)

- An existing corpus golden or shipped test would need to change.
- A new check rejects existing std / corpus / docs code.
- The proposal underdetermines a semantic choice you would otherwise be making alone.
- The change wants a new dependency, new public CLI surface, or release machinery.
- Anything that would weaken a gate in order to pass it.
