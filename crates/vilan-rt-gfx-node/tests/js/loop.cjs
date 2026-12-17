// The loop's requirements (gfx-dev-host.md 3.5), on one window, in turn:
//
// 1. a click reaches the event callback;
// 2. a frame callback's promise continuations run before its frame is
//    presented, every frame;
// 3. a resize: every frame after the resized event is at the new size, and
//    no frame is built at a size other than the one the window system gives
//    the window (the addon's probe asks it, frame by frame);
// 4. an idle window costs nothing: after the host's own wakes after a present
//    have run out, no pump but the one the measurement's own timer causes,
//    and next to no CPU;
// 5. the window's close message reaches the program, which closes it, and
//    node then ends by itself, exit code 0.
//
// Each step waits for what the step before caused. The last line is
// `REPORT <json>`; the exit code is 0 when every requirement held.
"use strict";

const { gfx, drive, sleep, until, open, square, stats } = require("./common.cjs");

const TITLE = "vilan gfx node loop";
const report = { failures: [] };
const fail = (message) => report.failures.push(message);

const frames = [];
const resizes = [];
let clicks = 0;
let continuations = { checked: 0, beforePresent: 0 };
let closeRequested = false;

async function main() {
    const id = await open(TITLE, 320, 200);
    windowId = id;
    gfx.__gfx_node_probe(true);
    const pump = () => stats(id).pumps;
    gfx.__gfx_on_frame(id, () => {
        const token = gfx.__gfx_frame_token();
        const scale = gfx.__gfx_frame_number(3);
        const width = gfx.__gfx_frame_number(1);
        const height = gfx.__gfx_frame_number(2);
        square(token, 10, 10, 40, 0.9, 0.2, 0.1);
        square(token, width - 50, height - 50, 40, 0.1, 0.7, 0.2);
        frames.push({ width: Math.round(width * scale), height: Math.round(height * scale), pump: pump() });
        const presented = stats(id).presented;
        Promise.resolve().then(() => {
            continuations.checked += 1;
            if (stats(id).presented === presented) continuations.beforePresent += 1;
        });
    });
    gfx.__gfx_on_event(id, () => {
        for (let kind = gfx.__gfx_event_next(id); kind >= 0; kind = gfx.__gfx_event_next(id)) {
            if (kind === 1) clicks += 1;
            if (kind === 8) {
                const scale = gfx.__gfx_window_number(id, 2);
                resizes.push({
                    width: Math.round(gfx.__gfx_event_number(0) * scale),
                    height: Math.round(gfx.__gfx_event_number(1) * scale),
                    pump: pump(),
                });
            }
            if (kind === 10) {
                closeRequested = true;
                gfx.__gfx_close(id);
            }
        }
    });
    await until("the first frame", () => frames.length >= 1);
    report.firstFrame = frames[0];

    // 1. A click.
    await drive("click", TITLE, "30", "30");
    await until("the click's callback", () => clicks >= 1);
    report.clicks = clicks;

    // 2. Continuations before the present, over twenty frames asked for one
    // after another.
    continuations = { checked: 0, beforePresent: 0 };
    for (let index = 0; index < 20; index += 1) {
        const before = frames.length;
        gfx.__gfx_request_redraw(id);
        await until("a frame asked for", () => frames.length > before);
    }
    await sleep(20);
    report.continuations = continuations;
    if (continuations.checked < 20) fail(`only ${continuations.checked} frame continuations ran`);
    if (continuations.beforePresent !== continuations.checked) {
        fail(`${continuations.checked - continuations.beforePresent} of ${continuations.checked} frame continuations ran after the present`);
    }

    // 3. Resizes, in step.
    const steps = [];
    for (const [width, height] of [[480, 300], [200, 160], [640, 420], [333, 222], [320, 200]]) {
        const from = frames.length;
        await drive("resize", TITLE, String(width), String(height));
        await until(`a frame at ${width}x${height}`, () =>
            frames.slice(from).some((frame) => frame.width === width && frame.height === height));
        await sleep(30);
        const resized = resizes.find((event) => event.width === width && event.height === height);
        if (resized === undefined) fail(`the resize to ${width}x${height} never reached the program`);
        const staleAfter = resized === undefined ? 0 : frames.slice(from).filter((frame) =>
            frame.pump >= resized.pump && (frame.width !== width || frame.height !== height)).length;
        steps.push({ size: `${width}x${height}`, staleAfter });
        if (staleAfter > 0) fail(`${staleAfter} frames after the resize to ${width}x${height} were at another size`);
        resizes.length = 0;
    }
    report.resize = { steps };
    probed(id);

    // 4. Idle: the host's wakes after the last present run out within about
    // two seconds; then nothing.
    await sleep(2500);
    const pumpsBefore = stats(id).pumps;
    const framesBefore = frames.length;
    const cpu = process.cpuUsage();
    await sleep(2000);
    const used = process.cpuUsage(cpu);
    report.idle = {
        seconds: 2,
        pumps: stats(id).pumps - pumpsBefore,
        frames: frames.length - framesBefore,
        cpuMs: Math.round((used.user + used.system) / 100) / 10,
    };
    // The one pump allowed is the measurement's own: node's loop wakes for
    // the timer that ends the wait, and the window system is pumped (and
    // finds nothing) before node's loop sleeps again.
    if (report.idle.pumps > 1) fail(`an idle window was pumped ${report.idle.pumps} times`);
    if (report.idle.cpuMs > 50) fail(`an idle window cost ${report.idle.cpuMs} ms of CPU in 2 s`);
    if (report.idle.frames !== 0) fail(`an idle window drew ${report.idle.frames} frames`);

    // 5. The close.
    await drive("close", TITLE);
    await until("the close request", () => closeRequested);
    report.closed = true;
}

// The probe's count: frames built at a size other than the one the window
// system gives the window. Read once, after the resizes, or when a step
// failed before then.
let windowId;
function probed(id) {
    if (report.probe !== undefined) return;
    const counted = stats(id);
    report.probe = { framesChecked: counted.checked, staleFrames: counted.stale };
    if (counted.checked === 0) fail("the probe checked no frame");
    if (counted.stale > 0) fail(`${counted.stale} frames were built at a size other than the window's`);
    gfx.__gfx_node_probe(false);
}

main()
    .catch((error) => {
        fail(String((error && error.stack) || error));
        if (windowId !== undefined) probed(windowId);
    })
    .finally(() => {
        console.log(`REPORT ${JSON.stringify(report)}`);
        // A failure ends the run at once; a window left open would hold
        // node's loop until the harness's limit.
        if (report.failures.length > 0) process.exit(1);
    });
