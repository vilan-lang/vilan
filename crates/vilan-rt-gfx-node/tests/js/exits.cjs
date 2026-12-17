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
"use strict";

const { gfx, drive, open, square } = require("./common.cjs");

const TITLE = "vilan gfx node exits";
const which = process.argv[2];

async function main() {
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
