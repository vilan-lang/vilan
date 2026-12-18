// The loader of `std::gfx`'s JavaScript dev host (gfx-dev-host.md, S2): what a
// program built by the JavaScript backend loads the node addon through, and
// the only thing that opens it. The compiler carries this file into every
// bundle that reaches `std::gfx` or `std::ui` under the dev host (S4,
// `transformer.rs`'s `dev_host_prelude`), run as the CommonJS module it is:
//
//   const gfx = load({ addon: "<toolchain>/libvilan_rt_gfx_node.so", version: "0.58.0" });
//   gfx.__gfx_open(...)   // one export per `__gfx_*` and `__ui_*` extern
//
// `load` checks two versions before the program runs: node's N-API (the addon
// checks it again itself, and so does any other way of opening it), and the
// addon's own, which must be the toolchain's that built the program.
//
// Then it gives the addon what it needs from JavaScript to keep a program's
// failure out of the window system's callbacks (the paper's rule 5): node ends
// the process from inside whatever is running when an error goes uncaught or
// `process.exit` is called, and on Windows that is a crash when it is a window
// procedure. While the addon runs the window system (an "episode"):
//
// - errors that escape the program's callbacks later (a rejected promise
//   nobody handles, a throw in a `nextTick`) go to the addon instead of
//   node's uncaught path (`enter`, `leave`), unless the program captures them
//   itself;
// - `process.exit(code)` is kept, and the call unwinds with a `DeferredExit`
//   (code after it does not run, as when it really exits);
//
// and once the addon has left the window system, it reports the error to
// node's uncaught path or carries out the exit (`exit`). Last, node's `exit`
// event tears the addon's windows down while the process is still whole (rule
// 4).
//
// A signal that would end node (SIGINT, SIGTERM, SIGHUP) ends it through
// `process.exit` instead, so the windows are torn down on its `exit` event
// too: node's own end on a signal runs no JavaScript, and on Windows a
// process that ends with a window open crashed (rule 4). A program that
// listens for the signal itself keeps it.
//
// Under `vilan run --watch` (the compiler's S4) the watcher names a control
// connection in `VILAN_DEV_HOST_CONTROL` ("<port> <token>" on 127.0.0.1) and
// the windows' last places in `VILAN_DEV_HOST_PLACES`. The places are handed
// to the addon before the program opens a window, so each comes back where
// it was. The connection never holds node's loop. On `stop` the program
// answers its windows' places, a line `end`, and exits; when the watcher goes
// away without a word, the program ends too.
"use strict";

const path = require("node:path");

// The N-API version the addon needs: node 18's, the toolchain's floor.
const NAPI_VERSION = 8;

// The addon's file beside this one, as cargo names a `cdylib`.
function addonFile() {
    switch (process.platform) {
        case "win32":
            return "vilan_rt_gfx_node.dll";
        case "darwin":
            return "libvilan_rt_gfx_node.dylib";
        default:
            return "libvilan_rt_gfx_node.so";
    }
}

// The oldest glibc the Linux addon loads on: node's own floor, and the one
// the release links it against (manylinux_2_28, gfx-dev-host.md S5).
const GLIBC_FLOOR = [2, 28];

// On Linux, refuses a node the addon cannot load into, before it is opened:
// the toolchain's Linux binaries are musl builds, but the addon must match
// the C library of the node that loads it, and it is a glibc build. Opening it
// anyway fails in the dynamic loader with a message about symbol versions or
// a missing `libc.so.6` and nothing about why. glibc's version is the one
// node's diagnostic report reads at run time; a node built against musl
// reports none.
function refuseCLibrary() {
    if (process.platform !== "linux") return;
    let runtime;
    try {
        runtime = process.report.getReport().header.glibcVersionRuntime;
    } catch {
        runtime = undefined;
    }
    if (typeof runtime !== "string") {
        throw new Error(`the \`std::gfx\` dev host's addon is a glibc build, and this node (${process.version}) is not built against glibc (a musl build, as on Alpine Linux): run the dev host on a node built against glibc ${GLIBC_FLOOR.join(".")} or later, or run the app natively with \`vilan run --backend rust\``);
    }
    const [major, minor] = runtime.split(".").map(Number);
    if (major < GLIBC_FLOOR[0] || (major === GLIBC_FLOOR[0] && minor < GLIBC_FLOOR[1])) {
        throw new Error(`the \`std::gfx\` dev host's addon needs glibc ${GLIBC_FLOOR.join(".")} or later, and this system's is ${runtime}: run the app natively with \`vilan run --backend rust\``);
    }
}

// `process.exit` inside an episode: what the call unwinds with.
class DeferredExit extends Error {
    constructor(code) {
        super(`process.exit(${code === undefined ? "" : code}) inside a window callback: it is carried out once the window system's callback has returned`);
        this.name = "DeferredExit";
    }
}

let loaded = null;

// Opens the addon (once per process) and answers its exports. `options.addon`
// is its path (beside this file by default); `options.version`, when given,
// is the toolchain's version, which the addon's must equal.
function load(options = {}) {
    if (loaded !== null) return loaded;
    const offered = Number(process.versions.napi || 0);
    if (!(offered >= NAPI_VERSION)) {
        throw new Error(`the \`std::gfx\` dev host needs N-API ${NAPI_VERSION} (node 18 or later), and this node (${process.version}) offers N-API ${offered}: install node 18 or later, or run the app natively with \`vilan run --backend rust\``);
    }
    refuseCLibrary();
    const file = options.addon || path.join(__dirname, addonFile());
    const module = { exports: {} };
    try {
        process.dlopen(module, file);
    } catch (error) {
        throw new Error(`cannot load the \`std::gfx\` dev host's addon at ${file}: ${error.message}`);
    }
    const addon = module.exports;
    if (options.version !== undefined && addon.__gfx_node_version !== options.version) {
        throw new Error(`the \`std::gfx\` dev host's addon at ${file} is version ${addon.__gfx_node_version}, and the program was built by vilan ${options.version}: they must come from the same toolchain. Install that toolchain's addon beside \`vilan\`, or point \`VILAN_GFX_NODE_ADDON\` at it`);
    }
    attach(addon);
    loaded = addon;
    watched(addon);
    return addon;
}

function attach(addon) {
    const realExit = process.exit;
    process.exit = function exit(code) {
        const kept = code === undefined ? undefined : Number(code);
        if (addon.__gfx_node_defer_exit(kept)) throw new DeferredExit(code);
        return realExit.apply(process, arguments);
    };
    const capture = (error) => addon.__gfx_node_fail(error);
    addon.__gfx_node_attach({
        // Answers whether the capture is the addon's (and so its to take down).
        enter() {
            if (process.hasUncaughtExceptionCaptureCallback()) return false;
            process.setUncaughtExceptionCaptureCallback(capture);
            return true;
        },
        leave() {
            process.setUncaughtExceptionCaptureCallback(null);
        },
        exit(code) {
            realExit.call(process, code);
        },
    });
    process.on("exit", () => addon.__gfx_node_teardown());
    for (const [signal, number] of [["SIGINT", 2], ["SIGTERM", 15], ["SIGHUP", 1]]) {
        const ending = () => {
            if (process.listenerCount(signal) === 1) realExit.call(process, 128 + number);
        };
        try {
            process.on(signal, ending);
        } catch {
            // A signal this platform cannot listen for.
        }
    }
    exitNow = (code) => realExit.call(process, code);
}

// Ends the process at once, the windows torn down on node's `exit`.
let exitNow = (code) => process.exit(code);

// The watcher's side of `vilan run --watch` (see the top of this file).
function watched(addon) {
    const places = process.env.VILAN_DEV_HOST_PLACES;
    delete process.env.VILAN_DEV_HOST_PLACES;
    if (places) addon.__gfx_node_restore(places);
    const control = process.env.VILAN_DEV_HOST_CONTROL;
    delete process.env.VILAN_DEV_HOST_CONTROL;
    if (!control) return;
    const [port, token] = control.split(" ");
    const socket = require("node:net").connect({ host: "127.0.0.1", port: Number(port) });
    socket.unref();
    socket.setEncoding("utf8");
    socket.write(`hello ${token} ${process.pid}\n`);
    let heard = "";
    let stopping = false;
    let connected = false;
    socket.on("connect", () => {
        connected = true;
    });
    socket.on("data", (chunk) => {
        heard += chunk;
        if (stopping || !heard.includes("stop\n")) return;
        stopping = true;
        let answer = "";
        try {
            answer = addon.__gfx_node_places();
        } catch {
            // No places to keep: the next round opens where it asks.
        }
        socket.end(`${answer}end\n`, () => exitNow(0));
        // A watcher that stopped reading does not keep the program.
        setTimeout(() => exitNow(0), 2000).unref();
    });
    // The watcher is gone: so is the program it ran. A connection that never
    // opened leaves the program alone.
    socket.on("close", () => {
        if (connected && !stopping) exitNow(0);
    });
    socket.on("error", () => {});
}

module.exports = { load, DeferredExit, NAPI_VERSION };
