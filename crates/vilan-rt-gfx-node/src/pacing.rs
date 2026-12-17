//! Frame pacing of an animation (gfx-dev-host.md 3.5, rule 1): when a frame
//! asks for the next one, that next frame is begun shortly before the
//! display's next refresh, not by the next turn of node's loop.
//!
//! # Why
//!
//! Presenting with the display's vertical sync blocks the thread until the
//! display takes the frame. Natively that is the host's own loop, which has
//! nothing else to do. Here it is node's: a frame begun at every turn of node's
//! loop (each turn pumps the window system, and the frame asked for is drawn
//! in that pump) makes every turn wait for a refresh, so node's own timers and
//! sockets get one turn per refresh. With a present held to 60 Hz (the test
//! hook below), a local socket round trip took 33 ms and a 10 ms timer fired
//! 23 ms late; at 280 Hz, 14 ms and 4 ms.
//!
//! # How
//!
//! After a pump that presented a frame while the program had already asked
//! for the next, the driver stops pumping on node's own turns (the window
//! system's descriptor and the prepare handle) and sets the frame clock (a
//! thread, below) for `end + period - lead`: `end` is when the pump returned, which, for a frame
//! that waited for the refresh, IS the refresh, so the frames lock to the
//! display's phase; `period` is the monitor's refresh period; `lead` is how
//! long before the next refresh the frame is begun, the time it takes to
//! build and draw one. Between frames node's loop turns freely, and the
//! window's events wait for the next frame's pump: at most one period, the
//! same wait natively where the loop is blocked in the present.
//!
//! The lead adapts. It starts small (1 ms), grows by a sixteenth of a period
//! each time a frame came later than a period and a twentieth after the one
//! before (it was begun too late, or the frames do not block and come slower
//! than the display), and shrinks by a thirty-second of a period after every
//! 30 frames on time, down to half a millisecond. The first frames of an animation do not count (the first is
//! begun by whatever asked for it, not by this timer). The lead stays half a
//! millisecond under a period, which node's loop always has.
//!
//! Only the time between frames changes. Every frame is still drawn and
//! presented inside the window system's handler, a resize still in step
//! inside its own handler, and the native host behaves as it did (the host
//! proper only answers two more questions: whether a window's frame asked for
//! the next, and its monitor's refresh rate).

use std::cell::Cell;
use std::sync::{Condvar, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use crate::uv;

/// The lead's floor.
const MINIMUM_LEAD: Duration = Duration::from_micros(500);

/// The lead's start.
const FIRST_LEAD: Duration = Duration::from_millis(1);

/// Frames on time before the lead shrinks a step.
const STEADY_FRAMES: u32 = 30;

/// The first frames of an animation, whose timing is not the lead's.
const WARM_UP_FRAMES: u32 = 4;

/// What the lead stays under a period by: node's loop always has this much
/// of a period to itself.
const HEADROOM: Duration = Duration::from_micros(500);

/// The refresh rate when the window system does not know the monitor's.
pub(crate) const FALLBACK_MILLIHERTZ: u32 = 60_000;

#[derive(Clone, Copy)]
struct Pacer {
    /// When the next paced frame is begun, while an animation runs.
    next: Option<Instant>,
    /// When the last paced frame's pump returned.
    last_end: Option<Instant>,
    lead: Option<Duration>,
    /// Frames on time since the lead last changed.
    steady: u32,
    /// Frames of this animation so far.
    frames: u32,
}

thread_local! {
    static PACER: Cell<Pacer> = const {
        Cell::new(Pacer {
            next: None,
            last_end: None,
            lead: None,
            steady: 0,
            frames: 0,
        })
    };
}

/// When the next frame of a running animation is begun, if one runs.
pub(crate) fn next_frame() -> Option<Instant> {
    PACER.with(Cell::get).next
}

/// The refresh period of a rate in millihertz.
pub(crate) fn period_of(millihertz: u32) -> Duration {
    Duration::from_secs_f64(1000.0 / f64::from(millihertz.max(1_000)))
}

/// A pump returned at `end`. `animating` is the display's refresh period
/// when the pump presented a frame and the program has asked for the next;
/// `None` otherwise, and the animation (if one ran) is over.
pub(crate) fn pumped(end: Instant, animating: Option<Duration>) {
    PACER.with(|cell| {
        let mut pacer = cell.get();
        match animating {
            None => {
                pacer.next = None;
                pacer.last_end = None;
                pacer.frames = 0;
            }
            Some(period) => {
                let most = period.saturating_sub(HEADROOM).max(MINIMUM_LEAD);
                let lead = pacer.lead.unwrap_or(FIRST_LEAD).min(most);
                pacer.frames = pacer.frames.saturating_add(1);
                let lead = match pacer.last_end {
                    _ if pacer.frames <= WARM_UP_FRAMES => lead,
                    Some(last) if end.saturating_duration_since(last) > period * 21 / 20 => {
                        pacer.steady = 0;
                        (lead + period / 16).min(most)
                    }
                    Some(_) => {
                        pacer.steady += 1;
                        if pacer.steady >= STEADY_FRAMES {
                            pacer.steady = 0;
                            lead.saturating_sub(period / 32).max(MINIMUM_LEAD)
                        } else {
                            lead
                        }
                    }
                    None => lead,
                };
                pacer.lead = Some(lead);
                pacer.last_end = Some(end);
                pacer.next = Some(end + period.saturating_sub(lead));
            }
        }
        cell.set(pacer);
    });
}

/// The frame clock: a thread that wakes node's loop at a frame's time.
/// libuv's timers count whole milliseconds of a clock read in whole
/// milliseconds, so one fires up to a millisecond or two from its time: at
/// 280 Hz, half a period. The thread sleeps to the time itself and signals
/// the loop's async.
struct Clock {
    at: Mutex<Option<Instant>>,
    changed: Condvar,
}

static CLOCK: Clock = Clock {
    at: Mutex::new(None),
    changed: Condvar::new(),
};

/// The clock's thread is started, on the first animation.
static STARTED: Once = Once::new();

/// Sets the frame clock to signal node's loop at `at`, or stops it.
pub(crate) fn wake_at(at: Option<Instant>) {
    if at.is_some() {
        STARTED.call_once(|| {
            // Without the thread, the backstop timer begins each frame.
            let _ = std::thread::Builder::new()
                .name("vilan gfx frame clock".to_owned())
                .spawn(run_clock);
        });
    }
    *CLOCK.at.lock().unwrap_or_else(PoisonError::into_inner) = at;
    CLOCK.changed.notify_one();
}

fn run_clock() {
    let mut at = CLOCK.at.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        match *at {
            None => {
                at = CLOCK
                    .changed
                    .wait(at)
                    .unwrap_or_else(PoisonError::into_inner)
            }
            Some(time) => {
                let now = Instant::now();
                if time <= now {
                    *at = None;
                    uv::signal();
                } else {
                    // A sleep, not a wait on the condition: a timed wait
                    // counts milliseconds of the system's timer on Windows.
                    // The time moves only after the frame it was set for,
                    // so the sleep is not cut short.
                    drop(at);
                    std::thread::sleep(time - now);
                    at = CLOCK.at.lock().unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }
}

/// The test-only stand-in for a present that waits for the display
/// (`VILAN_GFX_NODE_TEST_VSYNC_HZ`): there is no vertical sync under a
/// virtual display, so the measurement of this module's effect sets a rate,
/// and the driver waits after each pump that presented until the next tick
/// of a clock at that rate, as a present at that rate would. Also the rate
/// pacing then uses, in place of the monitor's. Unset (always, outside the
/// addon's own tests), nothing waits.
pub(crate) fn test_vsync() -> Option<u32> {
    static RATE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        std::env::var("VILAN_GFX_NODE_TEST_VSYNC_HZ")
            .ok()
            .and_then(|hertz| hertz.parse::<u32>().ok())
            .filter(|hertz| *hertz > 0)
            .map(|hertz| hertz * 1000)
    })
}

/// Waits until the next tick of the test clock ([`test_vsync`]).
pub(crate) fn wait_for_test_vsync(millihertz: u32) {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    let period = period_of(millihertz).as_secs_f64();
    let since = Instant::now().duration_since(epoch).as_secs_f64();
    let tick = ((since / period).floor() + 1.0) * period;
    let wait = tick - since;
    if wait > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(wait));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        pumped(Instant::now(), None);
        PACER.with(|cell| {
            let mut pacer = cell.get();
            pacer.lead = None;
            pacer.steady = 0;
            pacer.frames = 0;
            cell.set(pacer);
        });
    }

    #[test]
    fn the_next_frame_is_begun_the_lead_before_the_next_refresh() {
        reset();
        let period = period_of(60_000);
        let end = Instant::now();
        pumped(end, Some(period));
        assert_eq!(next_frame(), Some(end + period - FIRST_LEAD));
        // At 1000 Hz the lead is held under the period by the headroom.
        reset();
        let fast = period_of(1_000_000);
        pumped(end, Some(fast));
        assert_eq!(next_frame(), Some(end + fast - (fast - HEADROOM)));
    }

    #[test]
    fn a_late_frame_grows_the_lead_and_frames_on_time_shrink_it() {
        reset();
        let period = period_of(60_000);
        let mut end = Instant::now();
        // The warm-up's frames do not count, late or not.
        for _ in 0..WARM_UP_FRAMES {
            end += period * 2;
            pumped(end, Some(period));
        }
        assert_eq!(next_frame(), Some(end + period - FIRST_LEAD));
        // A frame two periods after the last: begun too late.
        end += period * 2;
        pumped(end, Some(period));
        let grown = FIRST_LEAD + period / 16;
        assert_eq!(next_frame(), Some(end + period - grown));
        // A hundred and twenty on time: one step back.
        for _ in 0..STEADY_FRAMES {
            end += period;
            pumped(end, Some(period));
        }
        assert_eq!(
            next_frame(),
            Some(end + period - (grown - period / 32)),
            "the lead shrinks after {STEADY_FRAMES} frames on time"
        );
    }

    #[test]
    fn the_lead_stays_half_a_millisecond_under_a_period() {
        reset();
        let period = period_of(280_000);
        let mut end = Instant::now();
        for _ in 0..40 {
            end += period * 2;
            pumped(end, Some(period));
        }
        assert_eq!(next_frame(), Some(end + HEADROOM));
    }

    #[test]
    fn the_end_of_an_animation_ends_the_pacing() {
        reset();
        pumped(Instant::now(), Some(period_of(60_000)));
        assert!(next_frame().is_some());
        pumped(Instant::now(), None);
        assert_eq!(next_frame(), None);
    }
}
