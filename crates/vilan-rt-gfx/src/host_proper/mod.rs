//! The HOST PROPER of `std::gfx` and `std::ui` (gfx-dev-host.md, slice S1):
//! the windows a program opened and their slots, the event queue, frames on
//! demand, the resize handled in step, window options (`options.rs`), the
//! report (`VILAN_GFX_REPORT`, `report.rs`), the clipboard, the
//! accessibility adapter, and the functions behind `std::gfx`'s `__gfx_*`
//! externs and `std::ui`'s `__ui_*` ([`ui`]). None of it depends on who the
//! program is, and nothing here names the native runtime (`vilan-rt`): the
//! functions take and return plain Rust types (numbers, `&str` and `String`,
//! bytes, window ids, the host values [`TextLayout`], [`Image`],
//! [`Path`](crate::Path), [`PathBuilder`] and [`ui::Node`]) and closures.
//!
//! Two hosts drive it. The NATIVE one (`crate::host`, behind the cargo
//! feature `native`, on by default) is what a program the Rust backend emits
//! links: the runtime's value types at each function's edge, and its
//! executor running the program's turns (native-ui.md R8). The second is the
//! node addon of gfx-dev-host.md (slice S2), where node's loop drives the
//! window system and JavaScript closures replace the runtime's. This crate
//! builds without the runtime (`--no-default-features`), and
//! `examples/second_host.rs` is a second driver built that way.
//!
//! # The contract a host implements
//!
//! THE one place it is written down. A host supplies four things:
//!
//! 1. **A turn** ([`Program::turn`]): run the program until it has nothing
//!    to do now, and answer [`Turn::Idle`] (with the earliest time it wants
//!    to run again, if any) or [`Turn::Finished`]. Program code runs only
//!    inside a turn, or before the first. A window's work in a turn (its
//!    open's answer, its queued events, a due frame) is [`window_work`]: a
//!    turn calls it for each window [`open`] made until it answers `false`,
//!    and lets the program's own continuations settle after each `true`
//!    before calling it again, so a frame is built after every reaction to
//!    the events before it. Natively each window is an I/O source of the
//!    executor whose poll IS `window_work`, so the executor's own turn does
//!    this.
//! 2. **What the last window's close does** ([`Program::last_window_closed`]):
//!    natively a termination request, as SIGTERM's. The host proper then
//!    turns the program again at once, and the turn that answers
//!    [`Turn::Finished`] ends the loop.
//! 3. **The alarm element timers wait on** ([`Alarms`], given with
//!    [`set_alarms`] on the thread that draws, before the program sets a
//!    timer): one call of a closure, inside a turn, a number of milliseconds
//!    from now, unless cancelled first. Natively an executor timer and the
//!    task that waits on it (`ui/timers.rs`).
//! 4. **Its callbacks, as plain closures**: a window's frame and event
//!    callbacks ([`on_frame`], [`on_event`]), an element's handlers and
//!    timers ([`ui::on`], [`ui::on_offset`], [`ui::timer`]) and an offscreen
//!    frame's drawing ([`offscreen`]) as `Rc<dyn Fn()>`; an open's answer as
//!    `Rc<dyn Fn(Result<u32, String>)>` ([`on_open`]); a clipboard read's
//!    answer as a `FnOnce(Option<String>) + Send`, called on the clipboard's
//!    own thread ([`clipboard::read`]: the host carries it to its loop and
//!    wakes it). Each `Rc` callback is called on the thread that draws,
//!    inside a turn, with none of the host's state borrowed: it may call any
//!    function here.
//!
//! A FAILURE crosses as a panic. A function here that the program called
//! wrongly (a code that is no code, a `Frame` drawn into after its callback
//! returned) fails the program by panicking with the reason as a `String`
//! payload, exactly what the native runtime's `panic_with` does; a
//! callback's own failure is a panic too. The driver catches a panic out of
//! a turn, ends the loop and raises it again once the loop has returned
//! ([`Shell::finish`]); a host whose program is not Rust catches panics at
//! its own boundary.
//!
//! What the host proper gives a host in return:
//!
//! - [`start`]: the window system's loop, opened on this thread (the one
//!   that will draw), or why it could not be (then every [`open`] answers
//!   that reason); [`waker`] wakes the loop from any thread.
//! - [`Shell`]: the loop's handler (`winit`'s `ApplicationHandler`). A
//!   DRIVER feeds it the window system's events: [`run`] is the native one
//!   (`run_app`, the loop owning the thread until the program finishes); a
//!   host whose thread is someone else's drives the same handler with
//!   `winit`'s `pump_app_events`, reading [`Shell::control_flow`] for when
//!   it next wants to be pumped and [`Shell::finished`] for its end. Either
//!   way every frame, the resize handled in step and every present happen
//!   inside the handler.
//! - [`input`]: window events as the program reads them (one table), and
//!   the host's clock ([`input::host_clock`]).
//! - [`TEXT_SCALE`]: the scale text is drawn at on top of the display's.
//!
//! # One thread
//!
//! The window system's loop (`winit`) and the program run ON ONE THREAD,
//! the program in turns inside the loop's handlers (R8, RULED, instead of
//! the second thread `std::window` (M2) uses). So a program's signals, scene
//! and text are on the thread that draws, a resize is handled in step (the
//! new size is recorded, a turn runs, the frame is presented, all inside the
//! one `Resized` handler), and nothing crosses threads but a wake.
//!
//! - program code runs ONLY inside a turn: a window event is queued on its
//!   window's slot and then a turn is run, and [`window_work`] hands it to
//!   the program;
//! - `Turn::Idle { deadline }` becomes `ControlFlow::WaitUntil(deadline)`, or
//!   `Wait` with no deadline: an idle program costs no CPU and draws nothing;
//! - `Turn::Finished` ends the window system's loop;
//! - a failure that raises out of a turn is caught in the handler, the loop
//!   exits, and the failure is raised again once the loop has returned.
//!
//! # Frames, on demand
//!
//! A frame is drawn when the window system asks for one (`RedrawRequested`),
//! which happens when the program asks ([`request_redraw`], or setting its
//! frame callback), when the window opens, resizes or changes scale, and
//! when the system exposes it. The frame callback runs INSIDE a turn, from
//! [`window_work`], filling a [`SceneBuilder`] through the drawing functions
//! ([`rectangle`] and the rest), and the host presents the finished scene
//! when the turn returns. Nothing draws on a timer.
//!
//! # Windows
//!
//! An open is ASYNC: the window is made by the host between turns, where the
//! window system's loop is at hand (winit makes windows only there), and the
//! answer — the window's id, or why it could not be made (no GPU adapter, a
//! surface the system refused) — reaches the program from [`window_work`]
//! in the next turn. A window crosses as its id; everything else crosses as
//! numbers, strings, and the host values.
//!
//! Closing the LAST window is the host's to act on
//! ([`Program::last_window_closed`]). A close request (the window's close
//! button) is delivered to the program as an event, and the window closes
//! after that turn.
//!
//! # Not here yet
//!
//! More than one window is not refused, but the first version is built and
//! proven for one (native-ui.md section 8). The user's text-scale setting is
//! not read: the text scale is 1. No input method (IME) composition.

mod access;
pub mod clipboard;
pub mod input;
pub(crate) mod options;
mod paths;
mod report;
pub(crate) mod shell;
pub mod ui;

pub use options::{open_option, open_refusal, open_unfocused};
pub use paths::{
    PathBuilder, path, path_builder, path_finish, path_number, path_parse, path_segment,
};
pub use shell::{Shell, run};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use winit::event_loop::EventLoop;
use winit::window::Window;

use crate::color::{Color, Fill, LinearGradient};
use crate::geometry::{Corners, Edges, Point, Rect, Transform};
use crate::gpu::{AdapterPreference, GpuContext};
use crate::offscreen::OffscreenRenderer;
use crate::scene::{Border, Image, Rectangle, Scene, SceneBuilder, Shadow, Underline};
use crate::text::{FontFamily, TextLayout, TextStyle, TextSystem};
use crate::units::Units;

pub(crate) use input::RawEvent;

/// What a turn of the program left (the contract's first item).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    /// Nothing can run now: turn again when the loop is woken ([`waker`]),
    /// or at `deadline`, whichever comes first.
    Idle { deadline: Option<Instant> },
    /// The program is over: the loop ends.
    Finished,
}

/// The program's side, as the driver ([`Shell`]) sees it: the contract's
/// first two items (the module documentation).
pub trait Program {
    /// Runs the program until it has nothing to do now.
    fn turn(&self) -> Turn;

    /// The last open window closed. Called once per time it happens, inside
    /// the loop's handler and outside any turn; a turn follows at once.
    fn last_window_closed(&self);
}

/// The alarm element timers wait on: the contract's third item.
pub trait Alarms {
    /// Calls `fire` once, inside a turn, `milliseconds` from now (never
    /// sooner), unless the answer is called first: the answer cancels it.
    fn arm(&self, milliseconds: i32, fire: Box<dyn FnOnce()>) -> Box<dyn FnOnce()>;
}

/// Gives this thread's element timers their alarm ([`Alarms`]), replacing
/// the one before. Before any is given, setting a timer fails.
pub fn set_alarms(alarms: Rc<dyn Alarms>) {
    ui::set_alarms(alarms);
}

/// The user event the window system's loop is woken with, from any thread:
/// the program's wake ([`waker`]), or an accessibility adapter's
/// (`access.rs`). Opaque: a host names it only as the loop's type,
/// `EventLoop<HostWake>`.
#[derive(Debug)]
pub struct HostWake(pub(crate) Wake);

/// What a [`HostWake`] carries.
#[derive(Debug)]
pub(crate) enum Wake {
    Program,
    /// An assistive tool started listening to program window `0`: a whole
    /// tree is owed.
    AccessActivated(u32),
    /// An assistive tool asks program window `0` for an action.
    Action(u32, accesskit::ActionRequest),
}

/// The text scale every frame is drawn at in the first version, on top of
/// the display's scale factor: the user's setting is not read yet. A second
/// host makes its `Units` with it, as the host proper does.
pub const TEXT_SCALE: f64 = 1.0;

/// How an open's answer reaches the program (the contract's fourth item).
type Answer = Rc<dyn Fn(Result<u32, String>)>;

/// Fails the program with `message`: the contract's failure, a panic whose
/// payload is the message as a `String` (the native runtime's `panic_with`
/// is exactly this, and its `main` guard prints the payload).
pub(crate) fn fail(message: &str) -> ! {
    std::panic::panic_any(message.to_string())
}

/// Whether the window system started, decided once by [`start`].
pub(crate) enum WindowSystem {
    /// [`start`] has not run on this thread: a program whose `main` was not
    /// emitted for `std::gfx` (a unit test, the leak census's thread).
    NotInstalled,
    Unavailable(String),
    Ready,
}

/// What an open (or opening) window is, as the program and the host share
/// it. The GPU half — the surface and its renderer — is the host's alone
/// ([`shell`]), because no extern ever needs it.
pub(crate) struct WindowSlot {
    pub(crate) title: String,
    /// The size asked for, in dp, until the window exists.
    pub(crate) requested: (f64, f64),
    pub(crate) background: Color,
    /// The options it was asked to open with (F198), and its size limits and
    /// resizability as they stand since.
    pub(crate) options: options::WindowOptions,
    /// `None` until the host has made the window.
    pub(crate) window: Option<Arc<Window>>,
    /// The open's answer, once the host has one, for [`window_work`] to
    /// deliver.
    pub(crate) answer: Option<Result<u32, String>>,
    pub(crate) resolve: Option<Answer>,
    /// The window's size in device pixels and its scale factor.
    pub(crate) device_size: (u32, u32),
    pub(crate) scale_factor: f64,
    /// Where the pointer was last seen, in dp: a button event carries no
    /// position of its own.
    pub(crate) pointer: (f64, f64),
    pub(crate) modifiers: winit::keyboard::ModifiersState,
    /// Whether the window has the system's keyboard focus (winit's
    /// `Focused`; F176): `false` until the system says it has.
    pub(crate) focused: bool,
    pub(crate) on_frame: Option<Rc<dyn Fn()>>,
    pub(crate) on_event: Option<Rc<dyn Fn()>>,
    /// The `std::ui` tree mounted in the window (`ui::mount`): its events
    /// are routed into it before `on_event` hears them.
    pub(crate) ui_root: Option<ui::Node>,
    /// How long the last presented frame took to draw (encode, submit,
    /// present), in microseconds.
    pub(crate) last_draw_us: f64,
    /// Frames asked for (`request_redraw`) since the window was asked for:
    /// what the pins of "a change asks for a frame" read.
    pub(crate) redraw_requests: u64,
    /// Frames presented in the window: what a second host's checks read
    /// ([`window_presented`]).
    pub(crate) presented: u64,
    /// The program asked for a frame, and none was begun since.
    pub(crate) redraw_asked: bool,
    pub(crate) events: VecDeque<RawEvent>,
    /// A frame is due: the source builds it in the next turn.
    pub(crate) frame_due: bool,
    /// A frame built and not yet presented.
    pub(crate) scene: Option<Scene>,
    /// The program closed the window, or its close request was delivered:
    /// the host closes it after this turn.
    pub(crate) closing: bool,
    /// Actions an assistive tool asked for, carried out in turns
    /// (`access.rs`).
    pub(crate) access_requests: VecDeque<accesskit::ActionRequest>,
}

impl WindowSlot {
    /// Device pixels per dp: the scale factor times the text scale, the
    /// scale every frame of this window is drawn at.
    pub(crate) fn content_scale(&self) -> f64 {
        self.scale_factor * TEXT_SCALE
    }

    /// Whether the window system's request for a repaint owes a frame, when
    /// the screen still shows the last one (`frame_kept`). The program's own
    /// requests come the same way, and they always do.
    pub(crate) fn repaint_owes_a_frame(&self, frame_kept: bool) -> bool {
        self.redraw_asked || !frame_kept
    }

    /// The window's size in dp.
    fn size(&self) -> (f64, f64) {
        if self.window.is_none() {
            return self.requested;
        }
        let scale = self.content_scale();
        (
            f64::from(self.device_size.0) / scale,
            f64::from(self.device_size.1) / scale,
        )
    }
}

/// Everything the program's externs and the host share, on the main thread.
pub(crate) struct State {
    pub(crate) system: WindowSystem,
    next_window: u32,
    pub(crate) windows: BTreeMap<u32, WindowSlot>,
    /// The event `__gfx_event_next` took last, read by the number and text
    /// externs.
    current_event: Option<RawEvent>,
}

/// A frame being filled: the token the program's `Frame` holds, the
/// builder, and what the frame callback may ask of it.
struct FrameInProgress {
    token: u32,
    builder: SceneBuilder,
    size: (f64, f64),
    scale_factor: f64,
}

thread_local! {
    pub(crate) static STATE: RefCell<State> = const {
        RefCell::new(State {
            system: WindowSystem::NotInstalled,
            next_window: 1,
            windows: BTreeMap::new(),
            current_event: None,
        })
    };
    static FRAME: RefCell<Option<FrameInProgress>> = const { RefCell::new(None) };
    static NEXT_FRAME_TOKEN: Cell<u32> = const { Cell::new(1) };
    /// The program's fonts: one text system per program (font discovery is
    /// not free), made on first use.
    static TEXT: RefCell<Option<TextSystem>> = const { RefCell::new(None) };
    /// The device offscreen frames are drawn with, per adapter preference,
    /// made on the first offscreen frame and kept: making one costs a
    /// hundred milliseconds and more. NEVER DROPPED: `wgpu` reads thread-local
    /// storage of its own when a device or queue drops, and at thread exit
    /// that storage may already be gone (the process aborted, "cannot access
    /// a Thread Local Storage value during or after destruction", in
    /// `wgpu_core::snatch` under a debug build). The thread is the program's
    /// main thread, so its end is the process's, and the system takes the
    /// device back.
    static OFFSCREEN_DEVICES: std::mem::ManuallyDrop<RefCell<Vec<(AdapterPreference, GpuContext)>>> =
        const { std::mem::ManuallyDrop::new(RefCell::new(Vec::new())) };
}

/// Runs `body` with the program's text system.
pub(crate) fn with_text<R>(body: impl FnOnce(&mut TextSystem) -> R) -> R {
    TEXT.with(|text| body(text.borrow_mut().get_or_insert_with(TextSystem::new)))
}

/// Opens the window system's loop on this thread, the thread that will
/// draw: the first thing a host does, before the program runs. Without a
/// window system (no display), records why, and every [`open`] from then on
/// answers that reason; the program runs as it would without `std::gfx`.
/// Either way the report (`VILAN_GFX_REPORT`) is read here.
pub fn start() -> Result<EventLoop<HostWake>, String> {
    match EventLoop::<HostWake>::with_user_event().build() {
        Ok(event_loop) => {
            STATE.with(|state| state.borrow_mut().system = WindowSystem::Ready);
            report::install(None);
            Ok(event_loop)
        }
        Err(error) => {
            let reason = format!("cannot open a window: the window system did not start ({error})");
            report::install(Some(&reason));
            STATE.with(|state| {
                state.borrow_mut().system = WindowSystem::Unavailable(reason.clone())
            });
            Err(reason)
        }
    }
}

/// Wakes `event_loop` from any thread: the loop's handler then owes the
/// program a turn. The native host hands it to its executor as the hosted
/// loop's wake.
pub fn waker(event_loop: &EventLoop<HostWake>) -> Arc<dyn Fn() + Send + Sync> {
    let proxy = Mutex::new(event_loop.create_proxy());
    Arc::new(move || {
        // The loop is gone only once the program is ending.
        let _ = proxy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_event(HostWake(Wake::Program));
    })
}

// ------------------------------------------------------------- windows ---

/// `__gfx_open(title, width, height, red, green, blue, alpha)` —
/// `WindowBuilder::open`: a window `width` x `height` dp, titled `title`,
/// cleared to the background colour every frame, with the options
/// [`open_option`] set since the last open (taken at this call). Answers once
/// the host has made the window, or why it could not: an impossible size or
/// option is refused at once (`options.rs`).
///
/// Here, the request: `Err` is the refusal, at once; `Ok` is the window's
/// id, whose answer [`window_work`] delivers in a later turn to the closure
/// [`on_open`] gives it.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn open(
    title: &str,
    width: f64,
    height: f64,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
) -> Result<u32, String> {
    // Taken NOW, at the call, whatever the answer: a refused open takes its
    // options with it, and the next open starts from none (`options.rs`).
    let window_options = options::take_pending();
    let refusal = STATE.with(|state| match &state.borrow().system {
        WindowSystem::Ready => None,
        WindowSystem::Unavailable(reason) => Some(reason.clone()),
        WindowSystem::NotInstalled => Some(
            "cannot open a window: this program's `main` did not start the window system"
                .to_string(),
        ),
    });
    let refusal = refusal.or_else(|| window_options.refusal(width, height));
    if let Some(reason) = refusal {
        return Err(reason);
    }
    let id = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let id = state.next_window;
        state.next_window += 1;
        state.windows.insert(
            id,
            WindowSlot {
                title: title.to_string(),
                requested: (width, height),
                background: Color::new(red as f32, green as f32, blue as f32, alpha as f32),
                options: window_options,
                window: None,
                answer: None,
                resolve: None,
                device_size: (0, 0),
                scale_factor: 1.0,
                pointer: (0.0, 0.0),
                modifiers: winit::keyboard::ModifiersState::empty(),
                focused: false,
                on_frame: None,
                on_event: None,
                ui_root: None,
                last_draw_us: 0.0,
                redraw_requests: 0,
                presented: 0,
                redraw_asked: false,
                events: VecDeque::new(),
                frame_due: false,
                scene: None,
                closing: false,
                access_requests: VecDeque::new(),
            },
        );
        id
    });
    // No wake: program code runs only inside a turn (or before the first),
    // and the host makes every window asked for when the turn returns.
    Ok(id)
}

/// Where window `id`'s open answers: `answer` is called once, from
/// [`window_work`], with the window's id or why it could not be made.
pub fn on_open(id: u32, answer: Rc<dyn Fn(Result<u32, String>)>) {
    with_window(id, |slot| slot.resolve = Some(answer));
}

/// Runs `body` on window `id`'s slot, if it is open.
pub(crate) fn with_window<R>(id: u32, body: impl FnOnce(&mut WindowSlot) -> R) -> Option<R> {
    STATE.with(|state| state.borrow_mut().windows.get_mut(&id).map(body))
}

/// `__gfx_close(id)` — `Window::close`. Closing a closed window does
/// nothing; closing the last one stops the program.
pub fn close(id: u32) {
    with_window(id, |slot| slot.closing = true);
}

/// `__gfx_request_redraw(id)` — a frame, soon. Many requests before the frame
/// is drawn are one frame.
pub fn request_redraw(id: u32) {
    report::requested(id);
    with_window(id, |slot| {
        slot.redraw_requests += 1;
        slot.redraw_asked = true;
        if let Some(window) = &slot.window {
            window.request_redraw();
        }
    });
}

/// `__gfx_on_frame(id, callback)` — the window's frame callback, replacing
/// the one before; a frame is requested, so the new callback is seen.
pub fn on_frame(id: u32, callback: Rc<dyn Fn()>) {
    with_window(id, |slot| slot.on_frame = Some(callback));
    request_redraw(id);
}

/// `__gfx_on_event(id, callback)` — called, inside a turn, whenever events
/// are waiting for the window; it reads them with [`event_next`].
pub fn on_event(id: u32, callback: Rc<dyn Fn()>) {
    with_window(id, |slot| slot.on_event = Some(callback));
}

/// `__gfx_window_number(id, which)` — the window's width (0) and height (1)
/// in dp, its scale factor (2), whether it has the system's keyboard focus
/// (3: 1 or 0), whether the platform can say where it is (4: 1 or 0; never on
/// Wayland), its outer top-left corner in the virtual desktop in dp (5: x, 6:
/// y; 0 where 4 is 0), and whether it is maximised (7: 1 or 0). A closed
/// window answers 0.
pub fn window_number(id: u32, which: i32) -> f64 {
    if (4..=7).contains(&which) {
        // Asked of the window system with the state not borrowed.
        let Some(window) = with_window(id, |slot| slot.window.clone()).flatten() else {
            return 0.0;
        };
        let position = options::position(&window);
        return match which {
            4 => f64::from(u8::from(position.is_some())),
            5 => position.map_or(0.0, |(x, _)| x),
            6 => position.map_or(0.0, |(_, y)| y),
            _ => f64::from(u8::from(window.is_maximized())),
        };
    }
    with_window(id, |slot| match which {
        0 => slot.size().0,
        1 => slot.size().1,
        2 => slot.scale_factor,
        3 => f64::from(u8::from(slot.focused)),
        _ => fail(&format!("{which} is not a `std::gfx` window number")),
    })
    .unwrap_or(0.0)
}

/// The size the window system gives window `id`'s inside NOW, in device
/// pixels, asked of the system rather than read from the last resize the
/// host handled; `None` until the window exists, and once it is closed. No
/// extern reads it: a second host's own checks do (the node addon counts the
/// frames built at a size other than this one, gfx-dev-host.md S2).
pub fn window_inner_size(id: u32) -> Option<(u32, u32)> {
    // Asked of the window system with the state not borrowed.
    let window = with_window(id, |slot| slot.window.clone()).flatten()?;
    let size = window.inner_size();
    Some((size.width, size.height))
}

/// The size window `id`'s frames are drawn at now, in device pixels: the
/// last size the host handled. A second host compares it with
/// [`window_inner_size`].
pub fn window_device_size(id: u32) -> Option<(u32, u32)> {
    with_window(id, |slot| slot.window.as_ref().map(|_| slot.device_size)).flatten()
}

/// How many frames window `id` has presented; 0 once it is closed. No extern
/// reads it: a second host's own checks do (that a frame callback's promise
/// continuations ran before its frame was presented, gfx-dev-host.md S2).
pub fn window_presented(id: u32) -> u64 {
    with_window(id, |slot| slot.presented).unwrap_or(0)
}

/// Whether window `id`'s program has asked for a frame that has not begun
/// yet: after a frame is presented, that the program asked for the next one
/// while building it (an animation). No extern reads it: the node addon
/// paces such frames by the display (gfx-dev-host.md 3.5, rule 1).
pub fn window_frame_asked(id: u32) -> bool {
    with_window(id, |slot| slot.redraw_asked).unwrap_or(false)
}

/// The refresh rate of the monitor window `id` is on, in millihertz, where
/// the window system knows it; `None` before the window exists and once it
/// is closed. No extern reads it: the node addon paces an animation's frames
/// by it.
pub fn window_refresh_millihertz(id: u32) -> Option<u32> {
    // Asked of the window system with the state not borrowed.
    let window = with_window(id, |slot| slot.window.clone()).flatten()?;
    window.current_monitor()?.refresh_rate_millihertz()
}

/// The monitors window `id` could be on, each as its top-left corner and
/// size in physical pixels in the virtual desktop; empty before the window
/// exists, once it is closed, and where the window system lists none. No
/// extern reads it: the dev host does, to drop a remembered position that
/// is no longer on a monitor (gfx-dev-host.md section 4, stage 1).
pub fn window_monitors(id: u32) -> Vec<(i32, i32, u32, u32)> {
    // Asked of the window system with the state not borrowed.
    let Some(window) = with_window(id, |slot| slot.window.clone()).flatten() else {
        return Vec::new();
    };
    window
        .available_monitors()
        .map(|monitor| {
            let (position, size) = (monitor.position(), monitor.size());
            (position.x, position.y, size.width, size.height)
        })
        .collect()
}

/// `__gfx_window_set(id, which, a, b)` — changes an open window: its
/// decorations (0), resizability (1), minimum (2) and maximum (3) size in dp,
/// position in dp (4), no minimum (8) or maximum (9), minimised (10),
/// maximised or not (11), a move (12) or a resize from edge `a` (13) by the
/// held pointer — `options.rs`'s [`which`](options::which) table, shared with
/// [`open_option`]. Answers `""`, or why the request is impossible (a limit
/// under 1 dp or not finite, a minimum over the maximum, a position that is
/// not finite). A closed window takes any request and does nothing.
pub fn window_set(id: u32, which: i32, a: f64, b: f64) -> String {
    // The state is not borrowed while the window system runs the request: a
    // platform may deliver a window event from inside it.
    let open = with_window(id, |slot| (slot.options.clone(), slot.window.clone()));
    let refusal = match open {
        Some((mut window_options, window)) => {
            let refusal = options::apply(&mut window_options, window.as_deref(), which, a, b);
            with_window(id, |slot| slot.options = window_options);
            refusal
        }
        // Closed: nothing to change, but an index that is no request at all
        // is still the program's mistake, and fails it.
        None => {
            let _ = options::apply(&mut options::WindowOptions::default(), None, which, a, b);
            None
        }
    };
    refusal.unwrap_or_default()
}

/// `__gfx_set_title(id, title)` — `Window::set_title`: the title bar's text.
pub fn set_title(id: u32, title: &str) {
    let window = with_window(id, |slot| {
        slot.title = title.to_string();
        slot.window.clone()
    })
    .flatten();
    if let Some(window) = window {
        window.set_title(title);
    }
}

/// `__gfx_event_next(id)` — takes window `id`'s next event, answering its
/// kind (the table in `input.rs`), or -1 when none is waiting.
pub fn event_next(id: u32) -> i32 {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let next = state
            .windows
            .get_mut(&id)
            .and_then(|slot| slot.events.pop_front());
        let kind = next.as_ref().map_or(-1, |event| event.kind);
        state.current_event = next;
        kind
    })
}

/// `__gfx_event_number(index)` — a number of the event `event_next` took.
pub fn event_number(index: i32) -> f64 {
    STATE.with(|state| {
        let state = state.borrow();
        let event = state
            .current_event
            .as_ref()
            .unwrap_or_else(|| fail("no `std::gfx` event is being read"));
        usize::try_from(index)
            .ok()
            .and_then(|index| event.numbers.get(index).copied())
            .unwrap_or_else(|| fail(&format!("{index} is not a `std::gfx` event number")))
    })
}

/// `__gfx_event_integer(index)` — a number of the event `event_next` took
/// that is a whole number (a button, the modifier bits, a flag).
pub fn event_integer(index: i32) -> i32 {
    event_number(index) as i32
}

/// `__gfx_event_current()` — the kind of the event being delivered (the one
/// `event_next` took last, or the one a `std::ui` handler runs for), or -1.
pub fn event_current() -> i32 {
    STATE.with(|state| {
        state
            .borrow()
            .current_event
            .as_ref()
            .map_or(-1, |event| event.kind)
    })
}

/// `__gfx_event_text()` — the string of the event `event_next` took (a key's
/// name, typed text), or "" for an event that carries none.
pub fn event_text() -> String {
    STATE.with(|state| {
        state
            .borrow()
            .current_event
            .as_ref()
            .and_then(|event| event.text.clone())
            .unwrap_or_default()
    })
}

/// What [`window_work`] has to do next, decided with the state borrowed
/// and done without it (the program's callbacks call back into the state).
enum Work {
    Answer(Answer, Result<u32, String>),
    Events(Rc<dyn Fn()>),
    /// A mounted tree's events, then (if the program listens too) its
    /// callback, which reads the same events again.
    UiEvents(ui::Node, Vec<RawEvent>, Option<Rc<dyn Fn()>>),
    Frame(Option<Rc<dyn Fn()>>, (f64, f64), f64),
    /// An assistive tool's action in a mounted tree (`access.rs`).
    Access(ui::Node, accesskit::ActionRequest),
    Nothing,
}

/// Window `id`'s work in a turn (the contract's first item): its events and
/// frames, as the program's loop sees them, from the moment it is asked for
/// ([`open`]) until it is closed. The host queues the window's events and
/// runs a turn, and this hands them to the program inside that turn. Natively
/// it is the poll of the window's I/O source.
///
/// One kind of work per call, in order: the open's answer, then the waiting
/// events, then a due frame; answers whether it did any. After a `true` the
/// program's continuations settle before the next call, so a frame is built
/// after every reaction to the events before it has settled.
pub fn window_work(id: u32) -> bool {
    let work = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(slot) = state.windows.get_mut(&id) else {
            return Work::Nothing;
        };
        if let Some(answer) = slot.answer.take() {
            let resolve = slot.resolve.take();
            if answer.is_err() {
                // A window that could not be made never existed: its
                // slot goes with the answer, and its work with it.
                state.windows.remove(&id);
            }
            return match resolve {
                Some(resolve) => Work::Answer(resolve, answer),
                None => Work::Nothing,
            };
        }
        // An assistive tool's action, when no window event waits: one
        // at a time, since it may queue window input of its own.
        if slot.events.is_empty() && !slot.access_requests.is_empty() {
            match &slot.ui_root {
                Some(root) => {
                    let request = slot.access_requests.pop_front().expect("one waits");
                    return Work::Access(root.clone(), request);
                }
                // Nothing mounted: nothing can act.
                None => slot.access_requests.clear(),
            }
        }
        if !slot.events.is_empty()
            && let Some(root) = &slot.ui_root
        {
            let events: Vec<RawEvent> = slot.events.iter().cloned().collect();
            if slot.on_event.is_none() {
                slot.events.clear();
            }
            return Work::UiEvents(root.clone(), events, slot.on_event.clone());
        }
        if !slot.events.is_empty() {
            match &slot.on_event {
                Some(callback) => return Work::Events(Rc::clone(callback)),
                // Nobody listens: the events are dropped, as a browser
                // drops an event with no listener — and the poll goes on
                // to a due frame. Answering `Nothing` here left that
                // frame due with no turn owed for it: a window with no
                // event callback that the pointer entered (a crossing
                // event is queued with the frame's request) never drew.
                None => slot.events.clear(),
            }
        }
        if slot.frame_due && slot.window.is_some() {
            slot.frame_due = false;
            // Before the callback runs: what it asks for is the next frame.
            slot.redraw_asked = false;
            return Work::Frame(slot.on_frame.clone(), slot.size(), slot.scale_factor);
        }
        Work::Nothing
    });
    match work {
        Work::Answer(resolve, answer) => {
            resolve(answer);
            true
        }
        Work::Events(callback) => {
            callback();
            true
        }
        Work::UiEvents(root, events, callback) => {
            for event in &events {
                ui::dispatch(&root, event);
            }
            if let Some(callback) = callback {
                callback();
            }
            true
        }
        Work::Frame(callback, size, scale_factor) => {
            let started = report::active().then(std::time::Instant::now);
            let scene = build_frame(size, scale_factor, callback.as_deref());
            if let Some(started) = started {
                report::frame_built(id, started.elapsed());
            }
            with_window(id, |slot| slot.scene = Some(scene));
            true
        }
        Work::Access(root, request) => {
            access::perform(id, &root, &request);
            true
        }
        Work::Nothing => false,
    }
}

/// Whether window `id` is open or opening: from [`open`] until it is closed,
/// or its answer said it could not be made. Natively, whether the window's
/// I/O source is live.
pub fn window_live(id: u32) -> bool {
    STATE.with(|state| state.borrow().windows.contains_key(&id))
}

// --------------------------------------------------------------- frames ---

/// Runs `draw` (a frame callback, which reads [`frame_number`] and calls the
/// drawing externs) with a fresh builder, and answers the scene it built.
/// Nests: a frame drawn while another is being filled (an offscreen frame
/// from inside a window's frame callback) keeps the outer one aside.
pub(crate) fn build_frame(size: (f64, f64), scale_factor: f64, draw: Option<&dyn Fn()>) -> Scene {
    let token = NEXT_FRAME_TOKEN.with(|next| {
        let token = next.get();
        next.set(token.wrapping_add(1).max(1));
        token
    });
    let outer = FRAME.with(|frame| {
        frame.borrow_mut().replace(FrameInProgress {
            token,
            builder: SceneBuilder::new(),
            size,
            scale_factor,
        })
    });
    // Restores the outer frame whatever the road out — a panic in the
    // callback included, which the host re-raises as the program's failure.
    struct Restore(Option<Option<FrameInProgress>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(outer) = self.0.take() {
                FRAME.with(|frame| *frame.borrow_mut() = outer);
            }
        }
    }
    let mut restore = Restore(Some(outer));
    if let Some(draw) = draw {
        draw();
    }
    let finished = FRAME.with(|frame| {
        let mut frame = frame.borrow_mut();
        let built = frame.take().expect("the frame being built");
        *frame = restore.0.take().expect("the outer frame");
        built
    });
    finished
        .builder
        .finish()
        .unwrap_or_else(|error| fail(&format!("a `std::gfx` frame's scene: {error}")))
}

/// Runs `body` on the frame `token` names — the one being filled — or fails
/// the program: a `Frame` drawn into after its callback returned.
fn with_frame(token: u32, body: impl FnOnce(&mut SceneBuilder)) {
    let drawn = FRAME.with(|frame| match frame.borrow_mut().as_mut() {
        Some(frame) if frame.token == token => {
            body(&mut frame.builder);
            true
        }
        _ => false,
    });
    if !drawn {
        fail(
            "a `std::gfx` `Frame` was drawn into after its frame callback returned: a frame \
             is filled only while its callback runs",
        );
    }
}

/// `__gfx_frame_token()` — the token of the frame being filled, which the
/// program's `Frame` carries into every drawing call.
pub fn frame_token() -> u32 {
    frame_number(0) as u32
}

/// `__gfx_frame_number(which)` — the frame being filled: its token (0), its
/// width (1) and height (2) in dp, and its scale factor (3).
pub fn frame_number(which: i32) -> f64 {
    FRAME.with(|frame| {
        let frame = frame.borrow();
        let frame = frame
            .as_ref()
            .unwrap_or_else(|| fail("no `std::gfx` frame is being filled"));
        match which {
            0 => f64::from(frame.token),
            1 => frame.size.0,
            2 => frame.size.1,
            3 => frame.scale_factor,
            _ => fail(&format!("{which} is not a `std::gfx` frame number")),
        }
    })
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect::new(x as f32, y as f32, width as f32, height as f32)
}

fn corners(top_left: f64, top_right: f64, bottom_right: f64, bottom_left: f64) -> Corners {
    Corners {
        top_left: top_left as f32,
        top_right: top_right as f32,
        bottom_right: bottom_right as f32,
        bottom_left: bottom_left as f32,
    }
}

fn color(red: f64, green: f64, blue: f64, alpha: f64) -> Color {
    Color::new(red as f32, green as f32, blue as f32, alpha as f32)
}

/// `__gfx_rectangle(frame, ...)` — `Frame::rectangle`: bounds, corner radii
/// clockwise from the top left, the fill (`fill` 0: solid in the first
/// colour; 1: a linear gradient from the first colour at `start` to the
/// second at `end`), border widths clockwise from the top and the border's
/// colour. Every length in dp.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each: a rectangle crosses as \
              numbers so nothing is allocated per primitive"
)]
pub fn rectangle(
    frame: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius_top_left: f64,
    radius_top_right: f64,
    radius_bottom_right: f64,
    radius_bottom_left: f64,
    fill: i32,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
    end_red: f64,
    end_green: f64,
    end_blue: f64,
    end_alpha: f64,
    start_x: f64,
    start_y: f64,
    end_x: f64,
    end_y: f64,
    border_top: f64,
    border_right: f64,
    border_bottom: f64,
    border_left: f64,
    border_red: f64,
    border_green: f64,
    border_blue: f64,
    border_alpha: f64,
) {
    let first = color(red, green, blue, alpha);
    let fill = match fill {
        0 => Fill::Solid(first),
        1 => Fill::LinearGradient(LinearGradient {
            start: Point::new(start_x as f32, start_y as f32),
            end: Point::new(end_x as f32, end_y as f32),
            start_color: first,
            end_color: color(end_red, end_green, end_blue, end_alpha),
        }),
        _ => fail(&format!("{fill} is not a `std::gfx` fill code")),
    };
    let rectangle = Rectangle {
        bounds: rect(x, y, width, height),
        corner_radii: corners(
            radius_top_left,
            radius_top_right,
            radius_bottom_right,
            radius_bottom_left,
        ),
        fill,
        border: Border {
            widths: Edges {
                top: border_top as f32,
                right: border_right as f32,
                bottom: border_bottom as f32,
                left: border_left as f32,
            },
            color: color(border_red, border_green, border_blue, border_alpha),
        },
    };
    with_frame(frame, |builder| builder.rectangle(rectangle));
}

/// `__gfx_shadow(frame, x, y, width, height, radius, blur, colour)`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn shadow(
    frame: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    corner_radius: f64,
    blur: f64,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
) {
    let shadow = Shadow {
        bounds: rect(x, y, width, height),
        corner_radius: corner_radius as f32,
        blur: blur as f32,
        color: color(red, green, blue, alpha),
    };
    with_frame(frame, |builder| builder.shadow(shadow));
}

/// `__gfx_text(frame, layout, x, y, colour)` — a shaped paragraph with its
/// top-left corner at `(x, y)`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn text(
    frame: u32,
    layout: &TextLayout,
    x: f64,
    y: f64,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
) {
    with_frame(frame, |builder| {
        builder.text(
            layout,
            Point::new(x as f32, y as f32),
            color(red, green, blue, alpha),
        )
    });
}

/// `__gfx_underline(frame, x, y, width, thickness, colour)`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn underline(
    frame: u32,
    x: f64,
    y: f64,
    width: f64,
    thickness: f64,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
) {
    let underline = Underline {
        origin: Point::new(x as f32, y as f32),
        width: width as f32,
        thickness: thickness as f32,
        color: color(red, green, blue, alpha),
    };
    with_frame(frame, |builder| builder.underline(underline));
}

/// `__gfx_texture(frame, texture, x, y, width, height, radii)` — pixels
/// stretched over the bounds, clipped to the corner radii.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn texture(
    frame: u32,
    image: &Image,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius_top_left: f64,
    radius_top_right: f64,
    radius_bottom_right: f64,
    radius_bottom_left: f64,
) {
    let bounds = rect(x, y, width, height);
    let radii = corners(
        radius_top_left,
        radius_top_right,
        radius_bottom_right,
        radius_bottom_left,
    );
    with_frame(frame, |builder| builder.image(image, bounds, radii));
}

/// `__gfx_push_clip(frame, x, y, width, height, radii)`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn push_clip(
    frame: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius_top_left: f64,
    radius_top_right: f64,
    radius_bottom_right: f64,
    radius_bottom_left: f64,
) {
    let bounds = rect(x, y, width, height);
    let radii = corners(
        radius_top_left,
        radius_top_right,
        radius_bottom_right,
        radius_bottom_left,
    );
    with_frame(frame, |builder| builder.push_clip(bounds, radii));
}

/// `__gfx_push_transform(frame, x, y, scale)` — translate, then scale
/// uniformly, what follows until its `pop`.
pub fn push_transform(frame: u32, x: f64, y: f64, scale: f64) {
    let transform = Transform {
        translation: Point::new(x as f32, y as f32),
        scale: scale as f32,
    };
    with_frame(frame, |builder| builder.push_transform(transform));
}

/// `__gfx_push_layer(frame, opacity)`.
pub fn push_layer(frame: u32, opacity: f64) {
    with_frame(frame, |builder| builder.push_layer(opacity as f32));
}

/// `__gfx_pop(frame)`.
pub fn pop(frame: u32) {
    with_frame(frame, SceneBuilder::pop);
}

// ----------------------------------------------------------------- text ---

/// `__gfx_text_layout(text, family, name, size, line_height, weight, italic,
/// max_width)` — `TextLayout::new` / `wrapped`: `text` shaped in the style,
/// on one line, or wrapped at `max_width` dp when it is not negative.
/// `family` is 0 sans-serif, 1 serif, 2 monospace, 3 the family `name`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn text_layout(
    text: &str,
    family: i32,
    name: &str,
    size: f64,
    line_height: f64,
    weight: f64,
    italic: bool,
    max_width: f64,
) -> TextLayout {
    let family = match family {
        0 => FontFamily::SansSerif,
        1 => FontFamily::Serif,
        2 => FontFamily::Monospace,
        3 => FontFamily::Named(name.to_string()),
        _ => fail(&format!("{family} is not a `std::gfx` font family code")),
    };
    let style = TextStyle {
        family,
        size: size as f32,
        line_height: line_height as f32,
        weight: weight as f32,
        italic,
    };
    let max_width = (max_width >= 0.0).then_some(max_width as f32);
    with_text(|system| system.layout(text, &style, max_width))
}

/// `__gfx_layout_number(layout, which)` — a layout's width (0) and height
/// (1) in dp, its first baseline in dp from its top (2), its line count (3).
pub fn layout_number(layout: &TextLayout, which: i32) -> f64 {
    match which {
        0 => f64::from(layout.size().width),
        1 => f64::from(layout.size().height),
        2 => f64::from(layout.first_baseline()),
        3 => layout.line_count() as f64,
        _ => fail(&format!("{which} is not a `std::gfx` layout number")),
    }
}

/// `__gfx_register_font(data)` — registers the faces in a font file, for
/// every later layout; answers the family names they registered under.
pub fn register_font(data: Vec<u8>) -> Result<Vec<String>, String> {
    with_text(|system| system.register_font(data)).map_err(|error| error.to_string())
}

// ------------------------------------------------------------- textures ---

/// `__gfx_texture_from_rgba(width, height, pixels)` — pixels COPIED in (the
/// caller may write the bytes it gave: they are taken as a copy), uploaded to
/// the GPU on the first frame that draws them.
pub fn texture_from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Result<Image, String> {
    Image::from_rgba(width, height, pixels).map_err(|error| error.to_string())
}

/// `__gfx_texture_size(texture, which)` — its width (0) or height (1) in
/// pixels.
pub fn texture_size(image: &Image, which: i32) -> u32 {
    match which {
        0 => image.width(),
        1 => image.height(),
        _ => fail(&format!("{which} is not a `std::gfx` texture number")),
    }
}

// ------------------------------------------------------------ offscreen ---

/// `__gfx_offscreen(width, height, scale_factor, software, background,
/// draw)` — `Offscreen::render`: draws one frame of `width` x `height` dp at
/// `scale_factor` into a texture and answers its pixels (RGBA, sRGB, rows top
/// to bottom; `round(width * scale_factor)` x `round(height * scale_factor)`
/// of them). `software` asks for a software adapter only, for output that is
/// the same on every machine that has one. Synchronous: it waits for the GPU.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn offscreen(
    width: f64,
    height: f64,
    scale_factor: f64,
    software: bool,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
    draw: Rc<dyn Fn()>,
) -> Result<Vec<u8>, String> {
    let units =
        Units::new(scale_factor as f32, TEXT_SCALE as f32).map_err(|error| error.to_string())?;
    let device_width = (width * scale_factor).round();
    let device_height = (height * scale_factor).round();
    if !(device_width >= 1.0 && device_height >= 1.0 && device_width <= f64::from(u32::MAX))
        || device_height > f64::from(u32::MAX)
    {
        return Err(format!(
            "an offscreen frame of {width} x {height} dp at {scale_factor} is {device_width} x \
             {device_height} device pixels: each side must be at least 1"
        ));
    }
    let preference = if software {
        AdapterPreference::Software
    } else {
        AdapterPreference::HighPerformance
    };
    let context = offscreen_device(preference).map_err(|error| error.to_string())?;
    let mut renderer = OffscreenRenderer::new(context, device_width as u32, device_height as u32)
        .map_err(|error| error.to_string())?;
    let scene = build_frame((width, height), scale_factor, Some(&*draw));
    let background = color(red, green, blue, alpha);
    with_text(|text| renderer.render(&scene, units, text, background))
        .map_err(|error| error.to_string())?;
    renderer.read_rgba().map_err(|error| error.to_string())
}

fn offscreen_device(preference: AdapterPreference) -> Result<GpuContext, crate::GfxError> {
    let cached = OFFSCREEN_DEVICES.with(|devices| {
        devices
            .borrow()
            .iter()
            .find(|(kept, _)| *kept == preference)
            .map(|(_, context)| context.clone())
    });
    if let Some(context) = cached {
        return Ok(context);
    }
    let context = GpuContext::headless(preference)?;
    OFFSCREEN_DEVICES.with(|devices| devices.borrow_mut().push((preference, context.clone())));
    Ok(context)
}

// ------------------------------------------- the two host values' faces ---

/// Identity, as a host object's is: two layouts are one when they are the
/// same shaped value.
impl PartialEq for TextLayout {
    fn eq(&self, other: &TextLayout) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }
}

/// Identity, as `std::image::Image`'s is.
impl PartialEq for Image {
    fn eq(&self, other: &Image) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }
}

#[cfg(test)]
mod tests;
