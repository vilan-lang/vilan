// What is left once the last window is closed, one case per run, judged by
// `tests/node.rs`:
//
//   timer-left  an element timer of the closed window still repeats (what a
//               text input's blinking caret is): node ends all the same, by
//               itself, exit 0
//   reopen      node lives on (a timer of its own) and opens a second window:
//               it draws, an element timer in it fires, and its close ends
//               node, with that timer left repeating too
"use strict";

const { gfx, drive, open, stats, until, sleep } = require("./common.cjs");

const which = process.argv[2];

// The trees, kept: one that is collected takes its timers with it.
const roots = [];

// A window with a tree whose element timer repeats for ever.
async function window(title) {
    const id = await open(title, 200, 120);
    const root = gfx.__ui_node(2);
    roots.push(root);
    gfx.__ui_set_length(root, 0, 2, 1);
    gfx.__ui_set_length(root, 1, 2, 1);
    gfx.__ui_mount(id, root);
    const counts = { fired: 0 };
    gfx.__ui_timer(root, 20, 20, () => { counts.fired += 1; });
    await until(`${title}: the first frame`, () => stats(id).presented >= 1);
    await until(`${title}: the element timer`, () => counts.fired >= 3);
    await drive("close", title);
    await until(`${title}: the close`, () => stats(id).presented === 0);
    console.log(`${title} closed`);
}

async function main() {
    await window("vilan gfx node closing one");
    if (which === "reopen") {
        await sleep(200);
        await window("vilan gfx node closing two");
    }
    // Nothing of the driver's is left: a node that still runs is held by the
    // addon. This timer holds nothing, and says so.
    setTimeout(() => {
        console.log("STILL RUNNING");
        process.exit(9);
    }, 5000).unref();
}

main().catch((error) => {
    console.log(`FAILED ${error.stack}`);
    process.exit(1);
});
