//! libuv: the handles the addon puts on node's own loop (design B of
//! gfx-dev-host.md 3.5), the other half of the binding beside `napi.rs`, and
//! the second of the two modules that allow `unsafe`.
//!
//! - A POLL on the window system's descriptor, where it has one (X11 and
//!   Wayland: `winit`'s loop is a `calloop` whose descriptor covers the
//!   display connection, the loop's wake and its redraw requests). Readable:
//!   the window system has something, and the driver pumps it.
//! - A PREPARE, run before node's loop sleeps: the driver pumps once more,
//!   for what a library read off the connection behind the descriptor's back
//!   (the host proper's contract asks for this pump), and, with no
//!   descriptor, for what the program asked since the last pump.
//!   Unreferenced: it never keeps node alive.
//! - A TIMER for the time the host wants to be pumped at (a program's timer,
//!   a wake after a present), and, where the window system has no descriptor
//!   (Windows, macOS), a short repeating one while a window is open.
//! - A second TIMER for the element timers' alarm (`std::ui`'s, the
//!   contract's third item), armed for the earliest due one. Armed, it keeps
//!   the program running, as natively, until the last window is closed: that
//!   ends a native program whatever timers it left, so from then on it holds
//!   nothing open.
//! - An ASYNC, which another thread signals: a clipboard read's answer, or
//!   the frame clock's (`pacing.rs`) time for an animation's next frame.
//!
//! The poll and the prepare run only while a window is open or opening (and
//! not while an animation is paced: its frames are the frame clock's), and
//! the async holds node's loop only while an answer is awaited, so a program
//! whose windows are all closed ends as any node program does. The handles
//! are made once, the first time a window is asked for, and never closed:
//! they last as long as the process.

#![allow(
    unsafe_code,
    reason = "the binding to node: every libuv call is foreign"
)]

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::napi::{self, HandleCallback, RawHandle};

/// `uv_handle_type`'s values for the handles made here.
const ASYNC: i32 = 1;
#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
const POLL: i32 = 8;
const PREPARE: i32 = 9;
const TIMER: i32 = 13;

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
const READABLE: i32 = 1;

/// What each handle runs: the driver's, set once.
pub(crate) struct Callbacks {
    /// The descriptor is readable, or the timer fired: the window system is
    /// pumped.
    pub(crate) pump: fn(),
    /// node's loop is about to sleep: the window system is pumped when it
    /// may have something.
    pub(crate) prepare: fn(),
    /// Another thread signalled.
    pub(crate) signalled: fn(),
    /// The alarm's time came.
    pub(crate) alarm: fn(),
}

static CALLBACKS: OnceLock<Callbacks> = OnceLock::new();

/// The async handle, for the threads that signal it.
static SIGNAL: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct Handles {
    poll: RawHandle,
    prepare: RawHandle,
    timer: RawHandle,
    alarm: RawHandle,
    signal: RawHandle,
}

thread_local! {
    static HANDLES: Cell<Option<Handles>> = const { Cell::new(None) };
    /// The poll and the prepare are started.
    static WATCHING: Cell<bool> = const { Cell::new(false) };
    /// The async holds node's loop.
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

/// Memory for a handle of `kind`, at the size node's libuv gives. Never
/// freed: the handles last as long as the process.
fn allocate(kind: i32) -> RawHandle {
    // SAFETY: `uv_handle_size` only reads its argument.
    let bytes = unsafe { (napi::api().uv_handle_size)(kind) };
    let words = vec![0u64; bytes.div_ceil(8)].into_boxed_slice();
    Box::leak(words).as_mut_ptr().cast()
}

/// Makes the handles on node's loop, once: the poll on `descriptor` where
/// there is one. Started stopped; [`watch`] and [`wake_in`] start them.
pub(crate) fn install(descriptor: Option<i32>, callbacks: Callbacks) {
    if HANDLES.with(Cell::get).is_some() {
        return;
    }
    let _ = CALLBACKS.set(callbacks);
    let event_loop = napi::uv_loop();
    let api = napi::api();
    let prepare = allocate(PREPARE);
    let timer = allocate(TIMER);
    let alarm = allocate(TIMER);
    let signal = allocate(ASYNC);
    // SAFETY: each handle is fresh memory of its kind's size, initialized
    // once on the loop node runs this thread on, and never freed.
    unsafe {
        status((api.uv_prepare_init)(event_loop, prepare));
        (api.uv_unref)(prepare);
        status((api.uv_timer_init)(event_loop, timer));
        status((api.uv_timer_init)(event_loop, alarm));
        status((api.uv_async_init)(event_loop, signal, on_signal));
        (api.uv_unref)(signal);
    }
    SIGNAL.store(signal as usize, Ordering::Release);
    let poll = descriptor.map_or(null_mut(), poll_handle);
    HANDLES.with(|handles| {
        handles.set(Some(Handles {
            poll,
            prepare,
            timer,
            alarm,
            signal,
        }))
    });
}

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
fn poll_handle(descriptor: i32) -> RawHandle {
    let poll = allocate(POLL);
    // SAFETY: as `install`'s handles; `descriptor` is the window system's,
    // open for the process's life (its loop is never dropped).
    unsafe {
        status((napi::poll_api().uv_poll_init)(
            napi::uv_loop(),
            poll,
            descriptor,
        ))
    };
    poll
}

#[cfg(not(all(unix, not(target_vendor = "apple"), not(target_os = "android"))))]
fn poll_handle(_descriptor: i32) -> RawHandle {
    null_mut()
}

/// A libuv call that cannot fail but by a bug here.
fn status(code: i32) {
    if code != 0 {
        std::panic::panic_any(format!(
            "the `std::gfx` dev host: a libuv call failed with {code}"
        ));
    }
}

/// Starts (or stops) the poll and the prepare: while a window is open or
/// opening, node's loop watches the window system.
pub(crate) fn watch(watching: bool) {
    let Some(handles) = HANDLES.with(Cell::get) else {
        return;
    };
    if WATCHING.with(|cell| cell.replace(watching)) == watching {
        return;
    }
    let api = napi::api();
    // SAFETY: the handles were initialized by `install`, on this thread.
    unsafe {
        if watching {
            status((api.uv_prepare_start)(handles.prepare, on_prepare));
        } else {
            status((api.uv_prepare_stop)(handles.prepare));
        }
    }
    if !handles.poll.is_null() {
        watch_poll(handles.poll, watching);
    }
}

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
fn watch_poll(poll: RawHandle, watching: bool) {
    let api = napi::poll_api();
    // SAFETY: as `watch`'s.
    unsafe {
        if watching {
            status((api.uv_poll_start)(poll, READABLE, on_readable));
        } else {
            status((api.uv_poll_stop)(poll));
        }
    }
}

#[cfg(not(all(unix, not(target_vendor = "apple"), not(target_os = "android"))))]
fn watch_poll(_poll: RawHandle, _watching: bool) {}

/// Fires the timer in `milliseconds` (and every `repeat` milliseconds after,
/// when given), or stops it with `None`.
pub(crate) fn wake_in(milliseconds: Option<u64>, repeat: Option<u64>) {
    let Some(handles) = HANDLES.with(Cell::get) else {
        return;
    };
    let api = napi::api();
    // SAFETY: as `watch`'s.
    unsafe {
        if milliseconds.is_some() {
            now();
        }
        match milliseconds {
            Some(milliseconds) => status((api.uv_timer_start)(
                handles.timer,
                on_timer,
                milliseconds,
                repeat.unwrap_or(0),
            )),
            None => status((api.uv_timer_stop)(handles.timer)),
        }
    }
}

/// Brings the loop's clock to now. libuv times a timer from the time its
/// loop read at the start of its turn, and a pump inside that turn may have
/// taken a frame's time since (a present that waits for the display): a timer
/// started after it, unread, would fire that much early, at once for a wait
/// shorter than the pump.
fn now() {
    // SAFETY: node's loop, on its own thread; it only reads the clock.
    unsafe { (napi::api().uv_update_time)(napi::uv_loop()) };
}

/// Arms the alarm's timer to fire in `milliseconds`, or stops it with
/// `None`.
pub(crate) fn alarm_in(milliseconds: Option<u64>) {
    let Some(handles) = HANDLES.with(Cell::get) else {
        return;
    };
    let api = napi::api();
    // SAFETY: as `watch`'s.
    unsafe {
        if milliseconds.is_some() {
            now();
        }
        match milliseconds {
            Some(milliseconds) => status((api.uv_timer_start)(
                handles.alarm,
                on_alarm,
                milliseconds,
                0,
            )),
            None => status((api.uv_timer_stop)(handles.alarm)),
        }
    }
}

/// Whether an armed element timer holds node's loop open: from the start, and
/// not once the last window is closed (until another is asked for).
pub(crate) fn hold_for_timers(holding: bool) {
    let Some(handles) = HANDLES.with(Cell::get) else {
        return;
    };
    // SAFETY: as `watch`'s.
    unsafe {
        if holding {
            (napi::api().uv_ref)(handles.alarm);
        } else {
            (napi::api().uv_unref)(handles.alarm);
        }
    }
}

/// Whether the async holds node's loop open: while an answer from another
/// thread is awaited.
pub(crate) fn hold_for_answers(holding: bool) {
    let Some(handles) = HANDLES.with(Cell::get) else {
        return;
    };
    if HOLDING.with(|cell| cell.replace(holding)) == holding {
        return;
    }
    // SAFETY: as `watch`'s.
    unsafe {
        if holding {
            (napi::api().uv_ref)(handles.signal);
        } else {
            (napi::api().uv_unref)(handles.signal);
        }
    }
}

/// Signals the async from any thread: its callback runs on node's loop.
pub(crate) fn signal() {
    let signal = SIGNAL.load(Ordering::Acquire);
    if signal != 0 {
        // SAFETY: `uv_async_send` is the one libuv call any thread may make,
        // on a handle that is never closed.
        unsafe { (napi::api().uv_async_send)(signal as RawHandle) };
    }
}

/// Runs a driver callback from a libuv one. A panic must not cross into C;
/// the driver catches the program's, so one here is a bug of the addon's.
fn run(pick: fn(&Callbacks) -> fn()) {
    if let Some(callbacks) = CALLBACKS.get()
        && catch_unwind(AssertUnwindSafe(pick(callbacks))).is_err()
    {
        std::process::abort();
    }
}

unsafe extern "C" fn on_prepare(_handle: RawHandle) {
    run(|callbacks| callbacks.prepare);
}

unsafe extern "C" fn on_timer(_handle: RawHandle) {
    run(|callbacks| callbacks.pump);
}

unsafe extern "C" fn on_alarm(_handle: RawHandle) {
    run(|callbacks| callbacks.alarm);
}

unsafe extern "C" fn on_signal(_handle: RawHandle) {
    run(|callbacks| callbacks.signalled);
}

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
unsafe extern "C" fn on_readable(_handle: RawHandle, _status: i32, _events: i32) {
    run(|callbacks| callbacks.pump);
}

/// The kept type of a libuv callback: named so the declarations in
/// `napi.rs` and the functions here agree.
const _: HandleCallback = on_prepare;
