// The loader of `std::gfx`'s JavaScript dev host (gfx-dev-host.md, S2): what a
// program built by the JavaScript backend loads the node addon through. It
// sits beside the addon, and is the only thing that opens it.
//
//   const gfx = require("<toolchain>/loader.cjs").load({ version: "0.58.0" });
//   gfx.__gfx_open(...)   // one export per `__gfx_*` extern of std::gfx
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
        throw new Error(`the \`std::gfx\` dev host needs N-API ${NAPI_VERSION} (node 18 or later), and this node (${process.version}) offers N-API ${offered}`);
    }
    const file = options.addon || path.join(__dirname, addonFile());
    const module = { exports: {} };
    process.dlopen(module, file);
    const addon = module.exports;
    if (options.version !== undefined && addon.__gfx_node_version !== options.version) {
        throw new Error(`the \`std::gfx\` dev host at ${file} is version ${addon.__gfx_node_version}, and the program was built by vilan ${options.version}: they must be the same toolchain's`);
    }
    attach(addon);
    loaded = addon;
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
}

module.exports = { load, DeferredExit, NAPI_VERSION };
