// Frame pacing (gfx-dev-host.md 3.5, rule 1): an animation whose frame
// callback asks for the next frame at once must leave node's loop free.
//
//   node pacing.cjs [--seconds 3]
//
// Run with VILAN_GFX_NODE_TEST_VSYNC_HZ set (60 or 280): under a virtual
// display nothing waits for a refresh, so the addon then waits after each
// present until the next tick of a clock at that rate, as a present with
// vertical sync does. With the animation running, beside it: a local TCP echo
// every 20 ms (its round trip) and a 10 ms timer (how late it fires). Then the
// animation stops, and the window idles: no pump but the measurement's own,
// no frame. One line `REPORT {...}`; the exit code is 0 when it ends.
"use strict";

const net = require("node:net");
const { gfx, sleep, until, open, square, stats } = require("./common.cjs");

const argument = (name, fallback) => {
    const index = process.argv.indexOf(`--${name}`);
    return index >= 0 ? Number(process.argv[index + 1]) : fallback;
};
const seconds = argument("seconds", 3);

function median(values) {
    if (values.length === 0) return null;
    const sorted = [...values].sort((left, right) => left - right);
    return Math.round(sorted[Math.floor(sorted.length / 2)] * 100) / 100;
}

function percentile(values, share) {
    if (values.length === 0) return null;
    const sorted = [...values].sort((left, right) => left - right);
    return Math.round(sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * share))] * 100) / 100;
}

const report = { rate: Number(process.env.VILAN_GFX_NODE_TEST_VSYNC_HZ || 0) };
let animating = false;
let frames = 0;
let windowId;

async function main() {
    const id = await open("vilan gfx node pacing", 320, 200);
    windowId = id;
    gfx.__gfx_on_frame(id, () => {
        frames += 1;
        const token = gfx.__gfx_frame_token();
        const width = gfx.__gfx_frame_number(1);
        square(token, 10 + ((frames * 3) % Math.max(1, width - 60)), 20, 40, 0.9, 0.1, 0.1);
        if (animating) gfx.__gfx_request_redraw(id);
    });
    await until("the first frame", () => frames >= 1);

    const server = net.createServer((socket) => {
        socket.on("error", () => {});
        socket.pipe(socket);
    });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const client = net.connect(server.address().port, "127.0.0.1");
    client.on("error", () => {});
    client.setNoDelay(true);
    await new Promise((resolve) => client.once("connect", resolve));

    // Measures for `milliseconds`: round trips and a timer's lateness.
    async function measure(milliseconds) {
        const roundTrips = [];
        const lateness = [];
        let sentAt = 0;
        const onData = () => roundTrips.push(performance.now() - sentAt);
        client.on("data", onData);
        const pinger = setInterval(() => {
            sentAt = performance.now();
            client.write("x");
        }, 20);
        let expected = performance.now() + 10;
        const ticker = setInterval(() => {
            const now = performance.now();
            lateness.push(now - expected);
            expected = now + 10;
        }, 10);
        const framesBefore = frames;
        const pumpsBefore = stats(windowId).pumps;
        const started = performance.now();
        await sleep(milliseconds);
        const took = performance.now() - started;
        clearInterval(pinger);
        clearInterval(ticker);
        await sleep(30);
        client.off("data", onData);
        return {
            roundTripMs: { median: median(roundTrips), p90: percentile(roundTrips, 0.9), count: roundTrips.length },
            timerLatenessMs: { median: median(lateness), p90: percentile(lateness, 0.9), count: lateness.length },
            framesPerSecond: Math.round(((frames - framesBefore) / took) * 10000) / 10,
            pumpsPerSecond: Math.round(((stats(windowId).pumps - pumpsBefore) / took) * 10000) / 10,
        };
    }

    report.still = await measure(1000);
    animating = true;
    gfx.__gfx_request_redraw(id);
    await sleep(300);
    report.animating = await measure(seconds * 1000);
    animating = false;
    client.end();
    server.close();

    // Idle: the host's wakes after the last present run out within about two
    // seconds; then nothing.
    await sleep(2500);
    const pumps = stats(id).pumps;
    const idleFrames = frames;
    const cpu = process.cpuUsage();
    await sleep(2000);
    const used = process.cpuUsage(cpu);
    report.idle = {
        pumps: stats(id).pumps - pumps,
        frames: frames - idleFrames,
        cpuMs: Math.round((used.user + used.system) / 100) / 10,
    };
    gfx.__gfx_close(id);
}

main()
    .catch((error) => {
        report.failure = String((error && error.stack) || error);
        process.exitCode = 1;
    })
    .finally(() => console.log(`REPORT ${JSON.stringify(report)}`));
