// Shared by the drivers `tests/node.rs` runs: the addon through its loader,
// the window system's side through `examples/x11_drive.rs`, and the waits.
// Every driver calls std's externs as a program built by the JavaScript
// backend does: by name, with the runtime's values.
"use strict";

const path = require("node:path");
const { execFile } = require("node:child_process");

const loader = require(path.join(__dirname, "..", "..", "loader.cjs"));
const gfx = loader.load({ addon: process.env.GFX_NODE_ADDON });

// What a person or a window manager does, through the X server.
function drive(...words) {
    return new Promise((resolve, reject) => {
        execFile(process.env.GFX_NODE_DRIVE, words, (error, _stdout, stderr) => {
            if (error) reject(new Error(`x11_drive ${words.join(" ")}: ${stderr || error.message}`));
            else resolve();
        });
    });
}

const sleep = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));

// Waits for `predicate`, looking every few milliseconds: a driver's own
// sequencing, each step waiting for what the step before caused.
async function until(what, predicate, limit = 10000) {
    const started = Date.now();
    while (!predicate()) {
        if (Date.now() - started > limit) throw new Error(`timed out waiting for ${what}`);
        await sleep(2);
    }
}

// Opens a window, or ends the driver saying why there is none (the harness
// skips on that line where no GPU adapter or display is required).
async function open(title, width, height) {
    const answer = await gfx.__gfx_open(title, width, height, 0.95, 0.95, 0.92, 1);
    if (answer[0] !== 0) {
        console.log(`no window: ${answer[1]}`);
        process.exit(0);
    }
    return answer[1];
}

// A rectangle filled with one colour, at device-independent `x, y`.
function square(token, x, y, size, red, green, blue) {
    gfx.__gfx_rectangle(token, x, y, size, size, 0, 0, 0, 0, 0, red, green, blue, 1,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
}

// `[pumps, frames checked, frames at a stale size, frames presented]`.
function stats(id) {
    const [pumps, checked, stale, presented] = gfx.__gfx_node_stats(id);
    return { pumps, checked, stale, presented };
}

module.exports = { gfx, drive, sleep, until, open, square, stats };
