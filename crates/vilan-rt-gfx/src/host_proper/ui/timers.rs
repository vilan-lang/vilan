//! `std::ui`'s element timers in the host (F176): the `__ui_timer` and
//! `__ui_cancel_timer` functions over the tree's timers (`ui/timers.rs`,
//! where the rules are), and the WAIT for them.
//!
//! # One alarm
//!
//! The tree keeps every element's timers; the host keeps at most ONE alarm
//! of the program's side armed ([`Alarms`], the contract's third item: the
//! host's module documentation), for the earliest due time of them all, and
//! arms it again whenever that time changes (a timer set, cancelled, fired,
//! or gone with its element). Its firing runs a pass ([`fire`]) inside a
//! turn. Natively the alarm is a timer of the executor's
//! (`vilan_rt::executor::timer`) and the task that waits on it, as a
//! `std::time::Timer` would be: so element timers fire in the program's own
//! loop on both of its loops — the window system's (the host's `shell.rs`),
//! where the executor's earliest deadline is the turn's `Turn::Idle {
//! deadline }` and so already one of `wait_for`'s, and the owned loop of a
//! program with no display.
//! Built on the executor's deadline rather than beside it, the wake rules
//! hold without a second wait in the shell: with no timer nothing is armed
//! and an idle window wakes zero times; many timers are one deadline; and the
//! shell turns the program at a deadline only when the deadline is reached
//! (`shell.rs`'s `deadline_reached`).
//!
//! # Time
//!
//! Due times are read from the host's one clock (`input::host_clock`, the
//! clock a press's time is stamped by). The alarm is armed for
//! the WHOLE milliseconds that cover the wait (rounded up), so when it fires
//! the clock has reached the due time and the pass finds the timer due.
//! An alarm never fires early on that clock: the contract asks it of a host.
//!
//! An armed timer keeps the program running, as a pending `std::time::Timer`
//! does: a repeating timer on an element that stays is a program that does
//! not end by itself (a window's is ended by its close; a termination ends it
//! whatever is armed).
//!
//! # A stopped clock
//!
//! A program that drives its tree itself (`deliver`, a `--check` listing) can
//! STOP the timers' clock (`__ui_advance_clock`, `std::ui::advance_clock`):
//! from its first call the clock moves only by that call, which steps it to
//! each due time in turn and runs that time's pass, so what fires, and in
//! which order, follows from the program alone, never from the machine's
//! speed. While it is stopped no alarm is armed: no timer wakes the
//! program, and a timer left pending does not keep it running. Presses keep
//! the host's clock (a delivered press carries no time anyway).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use super::{Node, with_tree};
use crate::host_proper::input::host_clock;
use crate::host_proper::{Alarms, fail};
use crate::ui::{Handler, TimerId};

thread_local! {
    /// The alarm the program's side gave ([`set_alarms`]).
    static ALARMS: RefCell<Option<Rc<dyn Alarms>>> = const { RefCell::new(None) };
    /// The alarm armed for the earliest due time, if any.
    static ARMED: RefCell<Option<Armed>> = const { RefCell::new(None) };
    /// The timers' clock once the program stopped it (the module's "A
    /// stopped clock").
    static STOPPED: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// The timers' clock: the host's, until the program stops it.
fn clock() -> Duration {
    STOPPED.with(Cell::get).unwrap_or_else(host_clock)
}

struct Armed {
    due: Duration,
    /// Cancels it.
    cancel: Box<dyn FnOnce()>,
}

/// This thread's alarm, from now on: the host's `set_alarms`.
pub(crate) fn set_alarms(alarms: Rc<dyn Alarms>) {
    ALARMS.with(|slot| *slot.borrow_mut() = Some(alarms));
}

/// Arms this thread's alarm for `milliseconds`, to [`fire`].
fn arm(milliseconds: i32) -> Box<dyn FnOnce()> {
    let alarms = ALARMS
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(|| {
            fail(
                "a `std::ui` timer was set before the host gave its alarm: a host calls \
             `set_alarms` on the thread that draws before the program runs",
            )
        });
    alarms.arm(milliseconds, Box::new(fire))
}

/// `__ui_timer(node, delay, period, handler)` — a timer on the element:
/// `handler` called `delay` milliseconds from now, and again every `period`
/// milliseconds after that when `period` is not negative (at least
/// `ui::MIN_PERIOD`). Answers the timer's id for `__ui_cancel_timer`.
pub fn timer(node: &Node, delay: f64, period: f64, handler: Rc<dyn Fn()>) -> f64 {
    let delay = milliseconds(delay, "delay");
    let period = (period >= 0.0 || period.is_nan()).then(|| milliseconds(period, "period"));
    let added = with_tree(|tree| {
        tree.add_timer(node.id(), clock(), delay, period, Handler::from_rc(handler))
    });
    let id = match added {
        Ok(id) => id.number(),
        // A gone element's: dropped here, with the tree released.
        Err(handler) => {
            drop(handler);
            0.0
        }
    };
    rearm();
    id
}

/// `__ui_cancel_timer(id)` — the timer never fires again. A timer that
/// already fired, was cancelled, or went with its element: nothing happens.
pub fn cancel_timer(id: f64) {
    let handler = TimerId::from_number(id).and_then(|id| with_tree(|tree| tree.cancel_timer(id)));
    drop(handler);
    rearm();
}

/// A number of milliseconds as a duration: a negative one is none (a delay
/// already past fires at the next pass, as `std::time` does); one that is no
/// number at all is the program's mistake.
fn milliseconds(value: f64, what: &str) -> Duration {
    if !value.is_finite() {
        fail(&format!(
            "a `std::ui` timer's {what} must be a finite number of milliseconds, not {value}"
        ));
    }
    Duration::from_secs_f64(value.max(0.0) / 1000.0)
}

/// `__ui_advance_clock(milliseconds)` — stops the timers' clock (at its
/// first call, where it is then), and moves it by `milliseconds`: to each
/// due time on the way in turn, running that time's pass, then to the end.
/// A timer set by a handler on the way fires on the way when it is due by
/// the end.
pub fn advance_clock(by: f64) {
    let by = milliseconds(by, "clock step");
    let start = clock();
    STOPPED.with(|stopped| stopped.set(Some(start)));
    // Stopped: nothing stays armed.
    rearm();
    let end = start + by;
    while let Some(due) = with_tree(|tree| tree.next_timer_due()).filter(|due| *due <= end) {
        // An overdue timer (set before the clock stopped) fires now: the
        // clock never goes back.
        let now = due.max(clock());
        STOPPED.with(|stopped| stopped.set(Some(now)));
        pass(now);
    }
    STOPPED.with(|stopped| stopped.set(Some(end)));
    rearm();
}

/// `__ui_timer_count()` — how many element timers are live.
pub fn timer_count() -> i32 {
    with_tree(|tree| i32::try_from(tree.timer_count()).unwrap_or(i32::MAX))
}

/// Arms the alarm for the earliest due time of the tree's timers,
/// when that is not the time it is armed for: cancelling the one armed
/// before, and arming none when no timer is left or the clock is stopped.
pub(crate) fn rearm() {
    let stopped = STOPPED.with(Cell::get).is_some();
    let due = with_tree(|tree| tree.next_timer_due()).filter(|_| !stopped);
    let old = ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        if armed.as_ref().map(|armed| armed.due) == due {
            return None;
        }
        let old = armed.take();
        if let Some(due) = due {
            let cancel = arm(covering_milliseconds(due, clock()));
            *armed = Some(Armed { due, cancel });
        }
        old
    });
    // Cancelled with nothing borrowed (natively, its waiting task ends with
    // `false`).
    if let Some(old) = old {
        (old.cancel)();
    }
}

/// The whole milliseconds from `now` that reach `due`: rounded UP, so a
/// timer armed for them never fires before `due` on the same clock.
pub(crate) fn covering_milliseconds(due: Duration, now: Duration) -> i32 {
    let wait = due.saturating_sub(now).as_nanos().div_ceil(1_000_000);
    i32::try_from(wait).unwrap_or(i32::MAX)
}

/// The alarm fired: one pass over the tree's timers due now (the
/// rules are `ui/timers.rs`'s), each handler called with nothing of the tree
/// borrowed, and the next due time armed — on the way out of a failing
/// handler too.
fn fire() {
    struct ArmAfter;
    impl Drop for ArmAfter {
        fn drop(&mut self) {
            rearm();
        }
    }
    // This is the armed timer firing: nothing is armed now.
    ARMED.with(|armed| armed.borrow_mut().take());
    let _arm_after = ArmAfter;
    pass(clock());
}

/// One pass over the tree's timers due at `now`, each handler called with
/// nothing of the tree borrowed.
fn pass(now: Duration) {
    let mark = with_tree(|tree| tree.timer_mark());
    while let Some(handler) = with_tree(|tree| tree.pop_due_timer(now, mark)) {
        handler.call();
        drop(handler);
    }
}
