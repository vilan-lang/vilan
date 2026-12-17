// How a program ends with a window open (the paper's rules 4 and 5), one case
// per run, judged by `tests/node.rs` by the exit code and by the addon's trace
// (`VILAN_GFX_NODE_TRACE=1`):
//
//   exit-open        `process.exit()` from a timer, the window open: exit 0,
//                    the window torn down at node's `exit` first
//   throw-in-frame   a throw in a frame callback: node's own uncaught error,
//                    exit 1, reported outside the window system's callback
//   exit-in-event    `process.exit(3)` in an event callback: exit 3, carried
//                    out outside the window system's callback, and nothing
//                    after the call runs
//   reject-in-frame  a promise rejected in a frame callback, unhandled: exit
//                    1, reported outside the window system's callback
//   throw-in-timer   a throw in a node timer, the window open: exit 1, the
//                    window torn down at node's `exit`
//
// And `std::ui`'s callbacks (slice S3), on a tree mounted in the window:
//
//   throw-in-handler        a throw in an element's click handler: exit 1,
//                           reported outside the window system's callback
//   exit-in-handler         `process.exit(3)` in an element's click handler:
//                           exit 3, outside, nothing after the call runs
//   throw-in-element-timer  a throw in an element timer's handler, the window
//                           open: exit 1, outside
//   exit-in-element-timer   `process.exit(3)` in an element timer's handler,
//                           the window open: exit 3, outside
//   throw-in-element-timer-no-window
//                           the same throw with no window at all (the timer
//                           fired from node's loop): exit 1
"use strict";

const { gfx, drive, open, square, stats, until } = require("./common.cjs");

const TITLE = "vilan gfx node exits";
const which = process.argv[2];

// A tree that fills the window: one stack, which hears clicks.
function mountTree(id) {
    const root = gfx.__ui_node(2);
    gfx.__ui_set_length(root, 0, 2, 1);
    gfx.__ui_set_length(root, 1, 2, 1);
    gfx.__ui_mount(id, root);
    return root;
}

async function ui() {
    if (which === "throw-in-element-timer-no-window") {
        const root = gfx.__ui_node(2);
        gfx.__ui_timer(root, 10, -1, () => { throw new Error("thrown in an element timer"); });
        return;
    }
    const id = await open(TITLE, 200, 120);
    const root = mountTree(id);
    if (which === "throw-in-handler" || which === "exit-in-handler") {
        gfx.__ui_on(root, 5, () => {
            if (which === "throw-in-handler") throw new Error("thrown in an element handler");
            process.exit(3);
            console.log("after process.exit: this line must not print");
        });
    }
    await until("the first frame", () => stats(id).presented >= 1);
    if (which === "throw-in-element-timer") {
        gfx.__ui_timer(root, 10, -1, () => { throw new Error("thrown in an element timer"); });
    } else if (which === "exit-in-element-timer") {
        gfx.__ui_timer(root, 10, -1, () => {
            process.exit(3);
            console.log("after process.exit: this line must not print");
        });
    } else {
        await drive("click", TITLE, "20", "20");
    }
}

async function main() {
    if (/handler|element-timer/.test(which)) return ui();
    const id = await open(TITLE, 200, 120);
    let frames = 0;
    gfx.__gfx_on_frame(id, () => {
        frames += 1;
        square(gfx.__gfx_frame_token(), 10, 10, 40, 0.2, 0.3, 0.9);
        console.log(`frame ${frames}`);
        if (frames === 2 && which === "throw-in-frame") throw new Error("thrown in a frame callback");
        if (frames === 2 && which === "reject-in-frame") Promise.reject(new Error("rejected in a frame callback"));
        if (frames === 1) {
            if (which === "exit-in-event") drive("click", TITLE, "20", "20");
            else if (which === "exit-open") setTimeout(() => process.exit(), 20);
            else if (which === "throw-in-timer") setTimeout(() => { throw new Error("thrown in a timer"); }, 20);
            else gfx.__gfx_request_redraw(id);
        }
    });
    gfx.__gfx_on_event(id, () => {
        for (let kind = gfx.__gfx_event_next(id); kind >= 0; kind = gfx.__gfx_event_next(id)) {
            if (kind === 1 && which === "exit-in-event") {
                process.exit(3);
                console.log("after process.exit: this line must not print");
            }
        }
    });
}

main();
