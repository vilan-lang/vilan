//! The program's side of the host proper's contract
//! (`vilan_rt_gfx::host_proper`'s module documentation), supplied by node,
//! and the DRIVER that feeds the window system's events to the host's
//! handler from node's own loop: design B of gfx-dev-host.md 3.5, RULED.
//!
//! # The loop
//!
//! node's loop owns the main thread. The window system's loop is pumped
//! (`winit`'s `pump_app_events`, never blocking) from the libuv handles of
//! `uv.rs`: when its descriptor is readable, before node's loop sleeps, and
//! at the time the host asked to be woken ([`Shell::control_flow`]). Where
//! the window system has no descriptor node's loop could wait on (Windows,
//! macOS), a timer pumps it every [`POLL_PERIOD`] while a window is open:
//! the window system's messages arrive in a queue of the thread's own, which
//! nothing outside that thread can wait on, and libuv waits on a completion
//! port. The cost is measured (about half a percent of a core on the spike's
//! machine) and paid only while a window is open.
//!
//! Every frame, the resize handled in step and every present happen inside
//! the host's handler, inside a pump (rule 3), and the program's callbacks
//! run there too, each in a callback scope of its own (`napi::into_js`), so
//! its promise continuations run before the frame is presented. The driver
//! never runs node's loop itself (rule 2), and never asks for a frame: the
//! program does, and the window system paces it (rule 1).
//!
//! # A turn
//!
//! [`NodeProgram::turn`] is the second host's turn of the contract: each due
//! element timer, then each window's work until there is none; continuations
//! settled after each piece of work, because each callback ran in its own
//! callback scope. Program code also runs OUTSIDE turns here, from node's own
//! timers and sockets, which a native program cannot do. What it asks of a
//! window there (an open, a close, a frame) wakes the loop ([`changed`]), and
//! the turn that follows settles it.
//!
//! # The end, and failures
//!
//! The last window's close ends the window system's side: the handler is
//! finished, its windows and surfaces dropped, and the handles stop holding
//! node's loop, so node ends when the program has nothing else to do, as any
//! node program does. (Natively the close is a termination request, as
//! SIGTERM's; how the emitted program asks for that under node is the
//! compiler's, S4.)
//!
//! Element timers do not count as something to do once the last window is
//! closed ([`finish`]): a text input's caret blinks for as long as its window
//! had the keyboard when it closed, and natively the close ends the program
//! whatever timers it left.
//!
//! A program's failure (a throw, `process.exit` inside a callback) unwinds
//! out of the turn into the host's handler, which ends the window system's
//! side; the driver finishes it, back on node's loop and outside the window
//! system, and only then hands the failure to node (rule 5). Nothing of the
//! window or the GPU is left for a thread-local's destructor at the process's
//! exit (rule 4): the loader tears it down on node's `exit` ([`teardown`]),
//! and what cannot be torn down then is leaked on purpose (the window
//! system's loop, held in a `ManuallyDrop` from the start).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vilan_rt_gfx::host_proper::{self as host, Alarms, HostWake, Program, Shell, Turn};
use vilan_rt_gfx::winit::event_loop::{ControlFlow, EventLoop};
use vilan_rt_gfx::winit::platform::pump_events::EventLoopExtPumpEvents;

use crate::napi::{self, Deferred, Out};
use crate::pacing;
use crate::uv;

/// How often the window system is pumped while a window is open, where it
/// has no descriptor to wait on: the spike's period (gfx-dev-host.md 3.5).
const POLL_PERIOD: u64 = 4;

/// The window system's side, on the main thread.
struct Driver {
    /// `None` when the window system did not start (no display), or while
    /// a pump has it.
    event_loop: Option<EventLoop<HostWake>>,
    /// Wakes the window system's loop.
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The host's handler, while a window is open or opening.
    shell: Option<Shell<'static>>,
    /// The window system has a descriptor node's loop watches.
    has_descriptor: bool,
}

thread_local! {
    /// Never dropped: the window system's loop must outlive everything, and
    /// winit allows one per process (rule 2); a destructor at the process's
    /// exit is exactly what rule 4 forbids.
    static DRIVER: ManuallyDrop<RefCell<Driver>> = const {
        ManuallyDrop::new(RefCell::new(Driver {
            event_loop: None,
            waker: None,
            shell: None,
            has_descriptor: false,
        }))
    };
    static PROGRAM: Cell<Option<&'static NodeProgram>> = const { Cell::new(None) };
    /// A pump is running: the handler and the loop are taken out of
    /// [`DRIVER`].
    static PUMPING: Cell<bool> = const { Cell::new(false) };
    /// The counts `__gfx_node_stats` answers.
    static STATS: Cell<Stats> = const { Cell::new(Stats::ZERO) };
    /// Frames are checked against the window system's size.
    static PROBING: Cell<bool> = const { Cell::new(false) };
    /// Clipboard reads awaiting their answer, by number.
    static READS: RefCell<BTreeMap<u64, Deferred>> = const { RefCell::new(BTreeMap::new()) };
    static NEXT_READ: Cell<u64> = const { Cell::new(1) };
}

/// Clipboard answers on their way from the clipboard's thread.
static ANSWERS: Mutex<Vec<(u64, Option<String>)>> = Mutex::new(Vec::new());

#[derive(Clone, Copy)]
struct Stats {
    pumps: u64,
    frames_checked: u64,
    stale_frames: u64,
}

impl Stats {
    const ZERO: Stats = Stats {
        pumps: 0,
        frames_checked: 0,
        stale_frames: 0,
    };
}

fn stats(change: impl FnOnce(&mut Stats)) {
    STATS.with(|stats| {
        let mut now = stats.get();
        change(&mut now);
        stats.set(now);
    });
}

fn program() -> &'static NodeProgram {
    PROGRAM
        .with(Cell::get)
        .expect("the program's side is made when node loads the addon")
}

// ------------------------------------------------------------ the program ---

/// The program's side of the contract, as node supplies it: the windows a
/// turn works for, the element timers' alarm, and the last window's close.
struct NodeProgram {
    windows: RefCell<Vec<u32>>,
    alarms: ListAlarms,
    ended: Cell<bool>,
}

impl Program for NodeProgram {
    fn turn(&self) -> Turn {
        loop {
            let mut worked = false;
            for fire in self.alarms.take_due(Instant::now()) {
                fire();
                worked = true;
            }
            let windows = self.windows.borrow().clone();
            for id in windows {
                while host::window_work(id) {
                    worked = true;
                }
            }
            self.windows
                .borrow_mut()
                .retain(|id| host::window_live(*id));
            if !worked {
                break;
            }
        }
        // The last window closed and none was asked for since: the window
        // system's side is over, until the program asks for another.
        if self.ended.replace(false) && self.windows.borrow().is_empty() {
            return Turn::Finished;
        }
        Turn::Idle {
            deadline: self.alarms.earliest(),
        }
    }

    fn last_window_closed(&self) {
        self.ended.set(true);
    }
}

/// One alarm an element timer armed.
struct Pending {
    due: Instant,
    fire: Option<Box<dyn FnOnce()>>,
    cancelled: Rc<Cell<bool>>,
}

/// The alarm element timers wait on (the contract's third item): due times,
/// the earliest of which is the turn's deadline, so the host is pumped then.
#[derive(Clone, Default)]
struct ListAlarms {
    pending: Rc<RefCell<Vec<Pending>>>,
}

impl Alarms for ListAlarms {
    fn arm(&self, milliseconds: i32, fire: Box<dyn FnOnce()>) -> Box<dyn FnOnce()> {
        let cancelled = Rc::new(Cell::new(false));
        self.pending.borrow_mut().push(Pending {
            due: Instant::now() + Duration::from_millis(u64::try_from(milliseconds).unwrap_or(0)),
            fire: Some(fire),
            cancelled: Rc::clone(&cancelled),
        });
        Box::new(move || cancelled.set(true))
    }
}

impl ListAlarms {
    fn take_due(&self, now: Instant) -> Vec<Box<dyn FnOnce()>> {
        let mut pending = self.pending.borrow_mut();
        pending.retain(|alarm| !alarm.cancelled.get() && alarm.fire.is_some());
        pending
            .iter_mut()
            .filter(|alarm| alarm.due <= now)
            .filter_map(|alarm| alarm.fire.take())
            .collect()
    }

    fn earliest(&self) -> Option<Instant> {
        let mut pending = self.pending.borrow_mut();
        pending.retain(|alarm| alarm.fire.is_some() && !alarm.cancelled.get());
        pending.iter().map(|alarm| alarm.due).min()
    }
}

// ------------------------------------------------------------------- load ---

/// When node loads the addon: the program's side, the window system's loop
/// (`host::start`, which also reads `VILAN_GFX_REPORT`), and the handles on
/// node's loop, all stopped until a window is asked for.
pub(crate) fn loaded() {
    let program: &'static NodeProgram = Box::leak(Box::new(NodeProgram {
        windows: RefCell::new(Vec::new()),
        alarms: ListAlarms::default(),
        ended: Cell::new(false),
    }));
    PROGRAM.with(|cell| cell.set(Some(program)));
    host::set_alarms(Rc::new(program.alarms.clone()));
    let descriptor = match host::start() {
        Ok(event_loop) => {
            let descriptor = descriptor(&event_loop);
            DRIVER.with(|driver| {
                let mut driver = driver.borrow_mut();
                driver.waker = Some(host::waker(&event_loop));
                driver.has_descriptor = descriptor.is_some();
                driver.event_loop = Some(event_loop);
            });
            descriptor
        }
        // No window system: every open answers why, and nothing is pumped.
        Err(_) => None,
    };
    uv::install(
        descriptor,
        uv::Callbacks {
            pump,
            prepare,
            signalled,
            alarm: fire_alarms,
        },
    );
}

/// The window system loop's descriptor, where it has one: X11 and Wayland.
/// `VILAN_GFX_NODE_TEST_NO_DESCRIPTOR` (the addon's own tests only) drives
/// X11 as Windows and macOS are driven, by the short timer alone, so their
/// path is measured where it can be run.
#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
fn descriptor(event_loop: &EventLoop<HostWake>) -> Option<i32> {
    use std::os::fd::{AsFd, AsRawFd};
    if std::env::var_os("VILAN_GFX_NODE_TEST_NO_DESCRIPTOR").is_some() {
        return None;
    }
    Some(event_loop.as_fd().as_raw_fd())
}

#[cfg(not(all(unix, not(target_vendor = "apple"), not(target_os = "android"))))]
fn descriptor(_event_loop: &EventLoop<HostWake>) -> Option<i32> {
    None
}

// ---------------------------------------------------------------- windows ---

/// Window `id` was asked for ([`host::open`]): a turn works for it from now.
pub(crate) fn opened(id: u32) {
    program().windows.borrow_mut().push(id);
    changed();
}

/// The program asked something of a window. Inside a pump the turn that is
/// running settles it; from node's loop, the window system is woken and the
/// turn that follows does.
pub(crate) fn changed() {
    if PUMPING.with(Cell::get) {
        return;
    }
    let waker = DRIVER.with(|driver| {
        let mut driver = driver.borrow_mut();
        if driver.shell.is_none() && !program().windows.borrow().is_empty() {
            let event_loop = driver.event_loop.as_ref()?;
            let shell = Shell::pumped(event_loop, program());
            driver.shell = Some(shell);
            uv::hold_for_timers(true);
        }
        driver.shell.as_ref()?;
        driver.waker.clone()
    });
    if let Some(waker) = waker {
        waker();
        schedule();
    }
}

/// Pumps the window system once, without waiting, from node's loop.
fn pump() {
    if PUMPING.with(Cell::get) || !napi::alive() {
        return;
    }
    let taken = DRIVER.with(|driver| {
        let mut driver = driver.borrow_mut();
        let shell = driver.shell.take()?;
        match driver.event_loop.take() {
            Some(event_loop) => Some((event_loop, shell)),
            None => {
                driver.shell = Some(shell);
                None
            }
        }
    });
    let Some((mut event_loop, mut shell)) = taken else {
        return;
    };
    stats(|stats| stats.pumps += 1);
    let presented_before = presented();
    PUMPING.with(|pumping| pumping.set(true));
    napi::start_episode();
    let pumped = catch_unwind(AssertUnwindSafe(|| {
        event_loop.pump_app_events(Some(Duration::ZERO), &mut shell)
    }));
    let presented_now = presented();
    if let Some(rate) = pacing::test_vsync()
        && presented_now != presented_before
    {
        pacing::wait_for_test_vsync(rate);
    }
    napi::end_episode();
    // What the program asked of the window system during the pump, the
    // pump's own turn settled.
    napi::take_called();
    PUMPING.with(|pumping| pumping.set(false));
    DRIVER.with(|driver| driver.borrow_mut().event_loop = Some(event_loop));
    let ended = match pumped {
        // A panic out of the window system's own loop, past the handler: the
        // handler's state is unknown, so it is leaked, not dropped.
        Err(payload) => {
            std::mem::forget(shell);
            Some(napi::host_failure_message(&*payload))
        }
        Ok(_) if !shell.finished() => {
            DRIVER.with(|driver| driver.borrow_mut().shell = Some(shell));
            pacing::pumped(Instant::now(), animating(&presented_before, &presented_now));
            None
        }
        // The handler is done: its windows and surfaces go now, here, on
        // node's loop; a failure raised out of a turn is raised again by
        // `finish`, and kept.
        Ok(_) => Some(finish(shell)),
    };
    napi::release_dropped();
    alarms_changed();
    match ended {
        None => schedule(),
        Some(message) => {
            pacing::pumped(Instant::now(), None);
            uv::watch(false);
            uv::wake_in(None, None);
            report(message);
        }
    }
}

/// Ends the window system's side once the handler is done, the last window
/// closed or the program failed: its surfaces and windows go now. Answers the
/// message of a failure raised out of a turn, which `Shell::finish` raises
/// again. node may live on (a server, a timer of its own), so nothing here
/// may count on the process's end:
///
/// - element timers stop holding node's loop open. They still fire while
///   something else does, and the next window makes them hold it again;
/// - the windows are really gone ([`let_windows_go`]).
fn finish(shell: Shell<'static>) -> Option<String> {
    let message = catch_unwind(AssertUnwindSafe(|| shell.finish()))
        .err()
        .and_then(|payload| napi::host_failure_message(&*payload));
    uv::hold_for_timers(false);
    let_windows_go();
    message
}

/// On Windows, dropping a window only POSTS the message that destroys it, to
/// be handled by the loop that nobody pumps any more: left there, the window
/// stays on the screen and answers nothing. One more pump handles it.
#[cfg(windows)]
fn let_windows_go() {
    use vilan_rt_gfx::winit::application::ApplicationHandler;
    use vilan_rt_gfx::winit::event::WindowEvent;
    use vilan_rt_gfx::winit::event_loop::ActiveEventLoop;
    use vilan_rt_gfx::winit::window::WindowId;

    /// A handler for a loop with no program behind it.
    struct Nobody;
    impl ApplicationHandler<HostWake> for Nobody {
        fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}
        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    let Some(mut event_loop) = DRIVER.with(|driver| driver.borrow_mut().event_loop.take()) else {
        return;
    };
    PUMPING.with(|pumping| pumping.set(true));
    let _ = catch_unwind(AssertUnwindSafe(|| {
        event_loop.pump_app_events(Some(Duration::ZERO), &mut Nobody)
    }));
    PUMPING.with(|pumping| pumping.set(false));
    DRIVER.with(|driver| driver.borrow_mut().event_loop = Some(event_loop));
}

/// Elsewhere a dropped window is gone.
#[cfg(not(windows))]
fn let_windows_go() {}

/// The frames each window has presented, by window.
fn presented() -> Vec<(u32, u64)> {
    program()
        .windows
        .borrow()
        .iter()
        .map(|id| (*id, host::window_presented(*id)))
        .collect()
}

/// Whether a pump ran an animation (`pacing.rs`): a window presented a frame
/// in it and its program has asked for the next. Answers the display's
/// refresh period, the shortest of such windows'.
fn animating(before: &[(u32, u64)], after: &[(u32, u64)]) -> Option<Duration> {
    after
        .iter()
        .filter(|(id, count)| {
            before
                .iter()
                .any(|(was, earlier)| was == id && earlier != count)
                && host::window_frame_asked(*id)
        })
        .map(|(id, _)| {
            pacing::period_of(
                pacing::test_vsync()
                    .or_else(|| host::window_refresh_millihertz(*id))
                    .unwrap_or(pacing::FALLBACK_MILLIHERTZ),
            )
        })
        .min()
}

/// The prepare handle's pump, before node's loop sleeps. Where the window
/// system has a descriptor, always: a library may have read its connection
/// behind the descriptor's back. Where it has none, a 4 ms timer pumps anyway
/// while a window is open, and this pump earns its cost only when the program
/// asked something of the window system since the last pump (a frame, from
/// one of node's timers): without that check each of the timer's wakes was
/// two pumps, the timer's and this one (Windows measured 4573 pumps in 10 s
/// of an idle window, from 2500 wakes).
fn prepare() {
    let has_descriptor = DRIVER.with(|driver| driver.borrow().has_descriptor);
    if has_descriptor || napi::take_called() {
        pump();
    }
}

/// Hands the program's failure, if there is one, to node: from node's loop,
/// with the window system's side already finished.
fn report(message: Option<String>) {
    let failure = napi::take_failure();
    if matches!(failure, napi::Failure::None) && message.is_none() {
        return;
    }
    napi::report_failure(failure, message);
}

/// Sets node's loop to watch the window system as the host asked after its
/// last batch of events, or stops watching once there is no handler.
fn schedule() {
    let watched = DRIVER.with(|driver| {
        let driver = driver.borrow();
        driver
            .shell
            .as_ref()
            .map(|shell| (shell.control_flow(), driver.has_descriptor))
    });
    let Some((control_flow, has_descriptor)) = watched else {
        uv::watch(false);
        uv::wake_in(None, None);
        return;
    };
    // An animation runs: node's own turns do not pump, and the next frame's
    // pump is the frame clock's (`pacing.rs`). The timer is its backstop, a
    // millisecond after the frame's time, and what holds node's loop open
    // meanwhile.
    if let Some(at) = pacing::next_frame() {
        uv::watch(false);
        pacing::wake_at(Some(at));
        let backstop = at
            .saturating_duration_since(Instant::now())
            .as_micros()
            .div_ceil(1000) as u64
            + 1;
        uv::wake_in(Some(backstop), None);
        return;
    }
    pacing::wake_at(None);
    uv::watch(true);
    let deadline = match control_flow {
        // Rounded up: a pump before the time reaches nothing.
        ControlFlow::WaitUntil(at) => Some(
            at.saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000) as u64,
        ),
        ControlFlow::Wait | ControlFlow::Poll => None,
    };
    if has_descriptor {
        uv::wake_in(deadline, None);
    } else {
        let first = deadline.map_or(POLL_PERIOD, |deadline| deadline.min(POLL_PERIOD));
        uv::wake_in(Some(first), Some(POLL_PERIOD));
    }
}

// --------------------------------------------------------------- callbacks ---

/// A frame callback: the program's function, after the frame's size is
/// checked against the window system's when the check is on.
pub(crate) fn frame_callback(id: u32, function: napi::Function) -> Rc<dyn Fn()> {
    Rc::new(move || {
        if PROBING.with(Cell::get) {
            probe(id);
        }
        function.call();
    })
}

/// Counts a frame built at a size other than the one the window system
/// gives the window now: the size it would be presented at stale. A window
/// with no area (minimised) is not counted.
fn probe(id: u32) {
    let (Some(inside), Some(drawn)) = (host::window_inner_size(id), host::window_device_size(id))
    else {
        return;
    };
    if inside.0 == 0 || inside.1 == 0 {
        return;
    }
    stats(|stats| {
        stats.frames_checked += 1;
        if inside != drawn {
            stats.stale_frames += 1;
        }
    });
}

/// `__gfx_node_probe(on)`: frames checked against the window system's size
/// from now (a cost: on X11 each check is a round trip to the server).
pub(crate) fn set_probing(probing: bool) {
    PROBING.with(|cell| cell.set(probing));
}

/// `__gfx_node_stats(id)`: pumps so far, frames checked, frames at a stale
/// size, and the frames window `id` has presented.
pub(crate) fn stats_list(id: u32) -> Out {
    let now = STATS.with(Cell::get);
    Out::List(vec![
        Out::Number(now.pumps as f64),
        Out::Number(now.frames_checked as f64),
        Out::Number(now.stale_frames as f64),
        Out::Number(host::window_presented(id) as f64),
    ])
}

// --------------------------------------------------------------- clipboard ---

/// `__gfx_clipboard_text()`: a read, whose answer comes on the clipboard's
/// own thread; it is carried to node's loop (the async handle) and resolves
/// the promise there.
pub(crate) fn read_clipboard() -> Out {
    let (promise, deferred) = napi::promise();
    let number = NEXT_READ.with(|next| next.replace(next.get() + 1));
    READS.with(|reads| reads.borrow_mut().insert(number, deferred));
    uv::hold_for_answers(true);
    host::clipboard::read(move |text| {
        ANSWERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((number, text));
        uv::signal();
    });
    Out::Promise(promise)
}

/// The async handle's callback: another thread signalled. A clipboard read's
/// answer came, or the frame clock says an animation's next frame is due.
fn signalled() {
    answer_reads();
    if pacing::next_frame().is_some_and(|at| at <= Instant::now()) {
        pump();
    }
}

/// Every answer in, each read's promise resolved (an `Option<str>`).
fn answer_reads() {
    if !napi::alive() {
        return;
    }
    let answers = std::mem::take(
        &mut *ANSWERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    napi::start_episode();
    for (number, text) in answers {
        let Some(deferred) = READS.with(|reads| reads.borrow_mut().remove(&number)) else {
            continue;
        };
        let answer = match text {
            Some(text) => Out::List(vec![Out::Number(0.0), Out::Text(text)]),
            None => Out::List(vec![Out::Number(1.0)]),
        };
        if catch_unwind(AssertUnwindSafe(|| deferred.resolve(answer))).is_err() {
            break;
        }
    }
    napi::end_episode();
    if READS.with(|reads| reads.borrow().is_empty()) {
        uv::hold_for_answers(false);
    }
    napi::release_dropped();
    if napi::failed() {
        end_for_failure(None);
    }
}

/// A failure outside a pump: the window system's side is finished first,
/// then the failure is reported.
fn end_for_failure(message: Option<String>) {
    let shell = DRIVER.with(|driver| driver.borrow_mut().shell.take());
    if let Some(shell) = shell {
        let _ = finish(shell);
    }
    uv::watch(false);
    uv::wake_in(None, None);
    uv::alarm_in(None);
    report(message);
}

// ---------------------------------------------------------- element timers ---

/// The element timers' alarm changed (a timer set, cancelled or fired, the
/// clock stopped): node's alarm timer is armed for the earliest due one, or
/// stopped when none is left. Rounded up, so it never fires before the due
/// time (the contract's "never sooner").
pub(crate) fn alarms_changed() {
    if PUMPING.with(Cell::get) || !napi::alive() {
        return;
    }
    let due = program().alarms.earliest().map(|due| {
        due.saturating_duration_since(Instant::now())
            .as_micros()
            .div_ceil(1000) as u64
    });
    uv::alarm_in(due);
}

/// The program changed its element timers from node's loop (`ui.rs`): with
/// a window open the host's handler owes it a turn, whose deadline is then
/// the new earliest timer's (a pump at a deadline turns the program only
/// when that deadline is the turn's own); with none, the alarm's timer is
/// armed again.
pub(crate) fn timers_changed() {
    changed();
    alarms_changed();
}

/// The alarm's time came. With a window open the host's handler turns the
/// program, which fires what is due inside the turn, as natively; with none
/// (a program that drives its tree itself, natively the owned loop), the due
/// alarms fire here, on node's loop, each call into the program in a
/// callback scope of its own.
fn fire_alarms() {
    if !napi::alive() || PUMPING.with(Cell::get) {
        return;
    }
    if DRIVER.with(|driver| driver.borrow().shell.is_some()) {
        pump();
        return;
    }
    napi::start_episode();
    let fired = catch_unwind(AssertUnwindSafe(|| {
        for fire in program().alarms.take_due(Instant::now()) {
            fire();
        }
    }));
    napi::end_episode();
    napi::release_dropped();
    let message = fired
        .err()
        .and_then(|payload| napi::host_failure_message(&*payload));
    if napi::failed() || message.is_some() {
        end_for_failure(message);
        return;
    }
    alarms_changed();
}

// ------------------------------------------------------------------- end ---

/// node is exiting (the loader's `exit` listener) or its environment is
/// going: every window and surface is dropped NOW, while node and the
/// process are whole, and the clipboard's thread ends. When something of the
/// addon's is still on the stack (an exit from inside a callback that was
/// not deferred), nothing is dropped: it is all left to the process's end,
/// on purpose.
pub(crate) fn teardown() {
    // Twice at most: the loader's `exit` listener, then node's environment
    // cleanup. The first ends it.
    if !napi::alive() {
        return;
    }
    if PUMPING.with(Cell::get) || napi::depth() > 1 {
        napi::trace("left to the process's end: exiting from inside a callback");
        napi::shut();
        return;
    }
    let shell = DRIVER.with(|driver| driver.borrow_mut().shell.take());
    let open = shell.is_some();
    if let Some(shell) = shell {
        let _ = catch_unwind(AssertUnwindSafe(|| shell.finish()));
    }
    napi::trace(&format!(
        "torn down at exit{}",
        if open { ", a window open" } else { "" }
    ));
    uv::watch(false);
    uv::wake_in(None, None);
    uv::alarm_in(None);
    uv::hold_for_answers(false);
    host::clipboard::shut_down();
    napi::release_dropped();
    napi::shut();
}
