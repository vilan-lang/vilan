//! The host's handler of the window system's loop (`winit`), turning the
//! program inside its handlers (native-ui.md R8), and the native DRIVER of
//! that loop ([`run`]). See the module above for the arrangement and the
//! contract; this file is its mechanics.
//!
//! # Drivers
//!
//! [`Shell`] is the loop's `ApplicationHandler`: everything the host does
//! happens inside its handlers, whoever feeds it the window system's events.
//! [`run`] feeds it through `run_app`, which owns the thread until the
//! program finishes. A host whose thread belongs to another loop (node's)
//! feeds the SAME handler through `winit`'s `pump_app_events`: it pumps when
//! the window system has something (its descriptor is readable, or its own
//! wake fired), when [`Shell::control_flow`] says a time was reached, and
//! once more before its loop sleeps; it stops pumping once
//! [`Shell::finished`], and then calls [`Shell::finish`]. One loop per
//! process: a driver never drops the window system's loop to make another.
//!
//! Every handler that has something for the program queues it and either
//! turns at once (a frame asked for, a resize, a close request: work that
//! ends in a presented frame or a closed window, done in step) or notes that
//! a turn is owed, which `about_to_wait` pays once for the whole batch of
//! events the system delivered (pointer motion, keys, the program's wake, a
//! deadline reached). After every turn [`Shell::settle`] does what only the
//! host can: make the windows asked for, close the windows closed, present
//! the frames built.
//!
//! # The wakes after a present (F169)
//!
//! On X11 the window and its GPU surface share ONE connection to the X server
//! (`winit`'s, handed to `wgpu` as the surface's display), and the driver may
//! read that connection from a thread of its own while it finishes a present:
//! Mesa's swapchain thread ("WSI swapchain q") asks the server for the
//! window's geometry and waits for the reply, and every event that arrives
//! meanwhile — a key, the window manager's close — is read off the socket
//! into the client-side queue on that thread. `winit` checks that queue only
//! when its loop wakes, and its loop sleeps on the socket, which then has
//! nothing to read: the event waits for the next one to arrive. Observed
//! under xvfb with Mesa's software Vulkan (about 5 runs in 100 of the 10,000-
//! row list lost a key or the close); traced to the thread by reading which
//! thread took each event off the socket.
//!
//! So after every presented frame the loop wakes a few times on its own, on
//! [`PresentDrain`]'s schedule, and each wake has `winit` drain the queue: an
//! event the driver's thread read in that time reaches the program within the
//! next step of the schedule. The schedule ends two seconds after the last
//! present, and the loop sleeps as before — an idle window costs no wake.
//!
//! # Accessibility
//!
//! Each window is made HIDDEN, given its accessibility adapter
//! (`access.rs`), and then shown: the adapter must exist before the window is
//! first shown. Every window event reaches the adapter first, and after every
//! turn each window's tree is published if a tool listens and it may have
//! changed. An adapter's wakes arrive as user events, like the program's.

use std::any::Any;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{Ime, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use super::access::{self, WindowAccess};
use super::input::{RawEvent, enqueue};
use super::options::{self, Placement, WindowOptions};
use super::{HostWake, Program, STATE, TEXT_SCALE, Turn, Wake, fail, report, with_text};
use crate::units::Units;
use crate::window::{FrameOutcome, Presentation, WindowRenderer};

/// The native driver: runs the window system's loop until the program
/// finishes (or fails), turning it with `program`. A failure raised out of a
/// turn is raised again here, after the loop has ended.
pub fn run(event_loop: EventLoop<HostWake>, program: &dyn Program) {
    let mut shell = Shell::new(&event_loop, program);
    let ran = event_loop.run_app(&mut shell);
    shell.finish();
    if let Err(error) = ran {
        fail(&format!("the window system's loop failed: {error}"));
    }
}

/// Whether the loop is `winit`'s X11 one, whose connection the GPU surface
/// shares (the module's "The wakes after a present"). Wayland's client
/// library is built for several readers (a reader announces itself and the
/// others are woken with what it read), and Windows and macOS deliver window
/// events through a queue of the thread's own: none of them needs the wakes.
#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
fn shares_x_connection(event_loop: &EventLoop<HostWake>) -> bool {
    use winit::platform::x11::EventLoopExtX11;
    event_loop.is_x11()
}

#[cfg(not(all(unix, not(target_vendor = "apple"), not(target_os = "android"))))]
fn shares_x_connection(_event_loop: &EventLoop<HostWake>) -> bool {
    false
}

/// The window system loop's handler: the host's whole side of the loop (the
/// module documentation). Made by a driver for `event_loop` and fed that
/// loop's events until [`Shell::finished`]; then [`Shell::finish`].
pub struct Shell<'program> {
    program: &'program dyn Program,
    /// The loop is X11's: every present starts [`PresentDrain`]'s schedule.
    shares_x_connection: bool,
    /// Each open window's surface and renderer, by the program's id.
    renderers: HashMap<u32, WindowRenderer>,
    /// The program's id of each open window.
    ids: HashMap<WindowId, u32>,
    /// What the accessibility adapters wake the loop through.
    proxy: EventLoopProxy<HostWake>,
    /// Each open window's accessibility adapter, by the program's id.
    access: HashMap<u32, WindowAccess>,
    started: bool,
    /// The loop is asked to exit when the handler is done; not a
    /// [`Shell::pumped`]'s.
    exits: bool,
    /// Something was queued for the program, or it was woken, since its last
    /// turn.
    owes_a_turn: bool,
    /// The last turn's deadline: turn again then, if nothing comes first.
    deadline: Option<Instant>,
    /// The wakes owed after the last presented frame (F169).
    drain: PresentDrain,
    finished: bool,
    failure: Option<Box<dyn Any + Send>>,
    /// What the handler last asked the loop to wait with.
    control_flow: ControlFlow,
}

/// When the loop wakes after a presented frame, though nothing asked it to,
/// so `winit` reads events a driver's thread took off the shared X
/// connection (the module's "The wakes after a present"). A wake runs no turn:
/// it only lets `winit` look at its queue again.
#[derive(Default)]
pub(crate) struct PresentDrain {
    /// The last present, while some step of the schedule is still ahead.
    presented: Option<Instant>,
    /// The first step of [`PresentDrain::STEPS`] not yet passed.
    step: usize,
}

impl PresentDrain {
    /// The wakes, as times after the last present: doubling from one frame at
    /// 60 Hz, so an event read off the socket while the driver finishes a
    /// present waits at most as long again as it had been since that present,
    /// and the last a little over two seconds on. A present that takes the
    /// driver longer than that (a machine stalled for seconds) is the one
    /// case left uncovered; the next event of any kind still delivers it.
    pub(crate) const STEPS: [Duration; 8] = [
        Duration::from_millis(16),
        Duration::from_millis(32),
        Duration::from_millis(64),
        Duration::from_millis(128),
        Duration::from_millis(256),
        Duration::from_millis(512),
        Duration::from_millis(1024),
        Duration::from_millis(2048),
    ];

    /// A frame was presented at `now`: the schedule starts again from it.
    pub(crate) fn presented(&mut self, now: Instant) {
        self.presented = Some(now);
        self.step = 0;
    }

    /// The next wake still ahead of `now`, passing the ones `now` has
    /// reached; `None` once the schedule is over (and until a present).
    pub(crate) fn next_wake(&mut self, now: Instant) -> Option<Instant> {
        let presented = self.presented?;
        while let Some(step) = Self::STEPS.get(self.step) {
            let wake = presented + *step;
            if wake > now {
                return Some(wake);
            }
            self.step += 1;
        }
        self.presented = None;
        None
    }
}

/// The control flow to wait with: until the earlier of the program's
/// deadline and the host's own next wake (a drain wake, or buffers to fit to
/// a window that was resized), or for an event when there is neither.
/// Never `Poll`: an idle loop sleeps.
pub(crate) fn wait_for(deadline: Option<Instant>, host_wake: Option<Instant>) -> ControlFlow {
    match (deadline, host_wake) {
        (Some(deadline), Some(wake)) => ControlFlow::WaitUntil(deadline.min(wake)),
        (Some(at), None) | (None, Some(at)) => ControlFlow::WaitUntil(at),
        (None, None) => ControlFlow::Wait,
    }
}

/// Whether a wait that ended at its time owes the program a turn: only when
/// the program's deadline — natively its earliest executor timer, element timers
/// (`host/ui/timers.rs`) included — has been reached at `now`. A drain wake
/// ([`PresentDrain`]) reaches no deadline, and an idle program has none.
pub(crate) fn deadline_reached(deadline: Option<Instant>, now: Instant) -> bool {
    deadline.is_some_and(|deadline| deadline <= now)
}

impl<'program> Shell<'program> {
    /// The handler for a driver that pumps `event_loop` itself, and may give
    /// it another handler after this one (a second host, whose process lives
    /// on when its last window closes). The loop is never asked to exit:
    /// `winit`'s X11 and Wayland loops, once asked, end every later pump at
    /// once. The driver reads [`Shell::finished`] instead. The first turn is
    /// owed from the start, since a loop says `resumed` to its first handler
    /// only.
    pub fn pumped(event_loop: &EventLoop<HostWake>, program: &'program dyn Program) -> Self {
        Shell {
            exits: false,
            started: true,
            owes_a_turn: true,
            ..Shell::new(event_loop, program)
        }
    }

    /// The handler for `event_loop`, turning `program`. Sets the loop to
    /// wait for events: an idle loop sleeps.
    pub fn new(event_loop: &EventLoop<HostWake>, program: &'program dyn Program) -> Self {
        event_loop.set_control_flow(ControlFlow::Wait);
        Shell {
            shares_x_connection: shares_x_connection(event_loop),
            proxy: event_loop.create_proxy(),
            access: HashMap::new(),
            program,
            renderers: HashMap::new(),
            ids: HashMap::new(),
            started: false,
            exits: true,
            owes_a_turn: false,
            deadline: None,
            drain: PresentDrain::default(),
            finished: false,
            failure: None,
            control_flow: ControlFlow::Wait,
        }
    }

    /// Whether the program finished, or failed: the loop has been asked to
    /// exit (but not a [`Shell::pumped`]'s), and a driver feeds the handler
    /// nothing more.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// What the handler asked the loop to wait with after its last batch of
    /// events: `WaitUntil` the earlier of the program's deadline and the next
    /// wake after a present (F169), or `Wait` for an event. Never `Poll`. A
    /// driver that pumps the loop itself pumps again at that time.
    pub fn control_flow(&self) -> ControlFlow {
        self.control_flow
    }

    /// Ends the host's side of the loop, once it has stopped: the report's
    /// exit, every window's surface and then the windows the program's slots
    /// still hold (a SIGTERM ends the loop with a window open), and a failure
    /// raised out of a turn raised again, here.
    pub fn finish(mut self) {
        report::finish();
        let failure = self.failure.take();
        // The windows go before the loop function returns: their surfaces
        // first, then the windows the program's slots still hold.
        drop(self);
        STATE.with(|state| state.borrow_mut().windows.clear());
        if let Some(payload) = failure {
            resume_unwind(payload);
        }
    }

    /// Turns the program until it has nothing left to do now, settling after
    /// each turn — a settle that answers an open or closes the last window
    /// owes the program another turn at once.
    fn turn_now(&mut self, event_loop: &ActiveEventLoop) {
        while !self.finished {
            self.owes_a_turn = false;
            let program = self.program;
            match catch_unwind(AssertUnwindSafe(|| program.turn())) {
                Err(payload) => return self.fail(event_loop, payload),
                Ok(Turn::Finished) => {
                    self.finish_loop(event_loop);
                    return;
                }
                Ok(Turn::Idle { deadline }) => self.deadline = deadline,
            }
            if let Err(message) = self.settle(event_loop) {
                // A failure the host found (a frame it could not present) is
                // raised as the program's: the guard's hook prints it in the
                // program's own failure shape, and the loop ends with it.
                let payload =
                    catch_unwind(|| fail(&message)).expect_err("`panic_with` always panics");
                return self.fail(event_loop, payload);
            }
            if !self.owes_a_turn {
                break;
            }
        }
        self.publish_access();
    }

    /// Publishes each window's accessibility tree, where a tool listens and
    /// it may have changed (`access.rs`).
    fn publish_access(&mut self) {
        for (id, access) in &mut self.access {
            access.publish(*id);
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, payload: Box<dyn Any + Send>) {
        self.failure = Some(payload);
        self.finish_loop(event_loop);
    }

    /// The handler is done, and the loop with it unless a driver pumps it.
    fn finish_loop(&mut self, event_loop: &ActiveEventLoop) {
        self.finished = true;
        if self.exits {
            event_loop.exit();
        }
    }

    /// The host's half of a turn: windows made, windows closed, frames
    /// presented.
    fn settle(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        self.make_windows(event_loop);
        self.close_windows();
        self.present()
    }

    /// Makes every window the program asked for since the last settle, and
    /// leaves each answer for [`super::window_work`] to deliver.
    fn make_windows(&mut self, event_loop: &ActiveEventLoop) {
        let asked: Vec<(u32, String, (f64, f64), WindowOptions)> = STATE.with(|state| {
            state
                .borrow()
                .windows
                .iter()
                .filter(|(_, slot)| slot.window.is_none() && slot.answer.is_none())
                .map(|(id, slot)| {
                    (
                        *id,
                        slot.title.clone(),
                        slot.requested,
                        slot.options.clone(),
                    )
                })
                .collect()
        });
        for (id, title, size, window_options) in asked {
            let made = make_window(event_loop, &title, size, &window_options, id, &self.proxy);
            STATE.with(|state| {
                let mut state = state.borrow_mut();
                let Some(slot) = state.windows.get_mut(&id) else {
                    return;
                };
                match made {
                    Ok((renderer, access)) => {
                        report::window_ready(id, &renderer, &window_options);
                        let window = Arc::clone(renderer.window());
                        self.access.insert(id, access);
                        let size = renderer.size();
                        slot.device_size = (size.width, size.height);
                        slot.scale_factor = window.scale_factor();
                        slot.answer = Some(Ok(id));
                        self.ids.insert(window.id(), id);
                        window.request_redraw();
                        slot.window = Some(window);
                        self.renderers.insert(id, renderer);
                    }
                    Err(reason) => slot.answer = Some(Err(reason)),
                }
            });
            self.owes_a_turn = true;
        }
    }

    /// Closes every window the program closed or whose close request it was
    /// handed; closing the last window stops the program as SIGTERM does.
    fn close_windows(&mut self) {
        let (closed, none_left) = STATE.with(|state| {
            let mut state = state.borrow_mut();
            let closing: Vec<u32> = state
                .windows
                .iter()
                .filter(|(_, slot)| slot.closing)
                .map(|(id, _)| *id)
                .collect();
            for id in &closing {
                state.windows.remove(id);
            }
            (closing, state.windows.is_empty())
        });
        if closed.is_empty() {
            return;
        }
        for id in closed {
            if let Some(renderer) = self.renderers.remove(&id) {
                self.ids.remove(&renderer.window().id());
            }
            self.access.remove(&id);
        }
        if none_left {
            self.program.last_window_closed();
            self.owes_a_turn = true;
        }
    }

    /// Fits the buffers of each window that was resized and has been still since
    /// (`window.rs`), and owes it a frame in the new ones.
    fn fit_buffers(&mut self) {
        for (id, renderer) in &mut self.renderers {
            if renderer.fit() {
                report::buffers_made();
                report::requested(*id);
                super::with_window(*id, |slot| slot.frame_due = true);
                self.owes_a_turn = true;
            }
        }
    }

    /// Presents every frame the last turn built.
    fn present(&mut self) -> Result<(), String> {
        let built: Vec<(u32, crate::Scene, crate::Color, f64)> = STATE.with(|state| {
            state
                .borrow_mut()
                .windows
                .iter_mut()
                .filter_map(|(id, slot)| {
                    let scene = slot.scene.take()?;
                    Some((*id, scene, slot.background, slot.scale_factor))
                })
                .collect()
        });
        for (id, scene, background, scale_factor) in built {
            let Some(renderer) = self.renderers.get_mut(&id) else {
                continue;
            };
            let units = Units::new(scale_factor as f32, TEXT_SCALE as f32)
                .map_err(|error| error.to_string())?;
            let surface_before = renderer.surface_counts();
            let started = Instant::now();
            let rendered = with_text(|text| renderer.render(&scene, units, text, background));
            let finished = Instant::now();
            let took = finished.duration_since(started).as_secs_f64() * 1.0e6;
            let surface_after = renderer.surface_counts();
            if surface_after != surface_before {
                let size = renderer.size();
                report::surface(id, surface_before, surface_after, (size.width, size.height));
            }
            match rendered {
                Ok(FrameOutcome::Presented(stats)) => {
                    super::with_window(id, |slot| {
                        slot.last_draw_us = took;
                        slot.presented += 1;
                    });
                    report::presented(id, &stats, finished);
                    if self.shares_x_connection {
                        self.drain.presented(Instant::now());
                    }
                }
                // A minimised or covered window, or a surface that had to be
                // reconfigured: the system asks for a frame again when the
                // window changes.
                Ok(FrameOutcome::Skipped) => report::skipped(),
                Err(error) => return Err(format!("a `std::gfx` window's frame failed: {error}")),
            }
        }
        Ok(())
    }

    /// Queues `event` for window `id`, and notes that the program is owed a
    /// turn.
    fn queue(&mut self, id: u32, event: RawEvent) {
        STATE.with(|state| {
            if let Some(slot) = state.borrow_mut().windows.get_mut(&id) {
                enqueue(&mut slot.events, event);
            }
        });
        self.owes_a_turn = true;
    }
}

/// Program window `id`: the window, its accessibility adapter, and the
/// renderer on its surface; or why not.
///
/// The adapter must exist before the window is first shown, so the window is
/// made hidden and shown once it has one — and only then given its surface.
/// With the surface made while the window was still hidden, the counter's
/// xvfb proof saw a frame drawing what the frame before it showed in 5 runs
/// of 8 (an extra redraw from the window system, its cause not traced);
/// made after the window is shown, in none of 8.
///
/// The options (F198, `options.rs`) are the window system's attributes, but
/// for `centered`: the window is centred while still hidden, on the monitor
/// it was made on, by its outer size as the window system knows it then.
/// (On X11 a window manager adds its frame only when the window is shown, so
/// there the frame is not counted; under xvfb there is no frame to count.)
///
/// On Windows how frames are presented decides how the window is made
/// (`window.rs`), so a window that cannot be drawn in the first way is closed
/// and made again for the next.
fn make_window(
    event_loop: &ActiveEventLoop,
    title: &str,
    size: (f64, f64),
    window_options: &WindowOptions,
    id: u32,
    proxy: &EventLoopProxy<HostWake>,
) -> Result<(WindowRenderer, WindowAccess), String> {
    let mut refusal = String::new();
    for presentation in Presentation::to_try() {
        match make_window_presenting(
            event_loop,
            title,
            size,
            window_options,
            id,
            proxy,
            presentation,
        ) {
            Ok(made) => return Ok(made),
            Err(reason) => refusal = reason,
        }
    }
    Err(refusal)
}

fn make_window_presenting(
    event_loop: &ActiveEventLoop,
    title: &str,
    (width, height): (f64, f64),
    window_options: &WindowOptions,
    id: u32,
    proxy: &EventLoopProxy<HostWake>,
    presentation: Presentation,
) -> Result<(WindowRenderer, WindowAccess), String> {
    let attributes = window_options.attributes(
        Window::default_attributes()
            .with_visible(false)
            .with_title(title)
            .with_inner_size(LogicalSize::new(width, height)),
    );
    #[cfg(target_os = "windows")]
    let attributes = {
        use winit::platform::windows::WindowAttributesExtWindows;
        attributes.with_no_redirection_bitmap(presentation.composition)
    };
    let window = event_loop
        .create_window(attributes)
        .map_err(|error| format!("cannot open a window: {error}"))?;
    if window_options.placement == Placement::Centered {
        options::center(&window, event_loop.primary_monitor());
    }
    let access = WindowAccess::new(event_loop, &window, id, proxy);
    window.set_visible(true);
    let renderer = WindowRenderer::presenting(event_loop, Arc::new(window), presentation)
        .map_err(|error| format!("cannot draw in a window: {error}"))?;
    Ok((renderer, access))
}

impl ApplicationHandler<HostWake> for Shell<'_> {
    /// A wait that ended at its time owes the program a turn only when the
    /// time was the program's deadline: a drain wake ([`PresentDrain`]) is
    /// for `winit`'s queue alone, and turns the program only if that queue
    /// held an event for it.
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::ResumeTimeReached { .. })
            && deadline_reached(self.deadline, Instant::now())
        {
            self.owes_a_turn = true;
        }
    }

    /// The first turn: the program's `main` has run to its first wait (and
    /// asked for its window, usually), before the loop started.
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.started {
            self.started = true;
            self.turn_now(event_loop);
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, HostWake(event): HostWake) {
        match event {
            Wake::Program => self.owes_a_turn = true,
            // A tool started listening: its whole tree now, though no turn
            // is owed.
            Wake::AccessActivated(id) => {
                if let Some(access) = self.access.get_mut(&id) {
                    access.publish(id);
                }
            }
            Wake::Action(id, request) => {
                access::request(id, request);
                self.owes_a_turn = true;
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(&id) = self.ids.get(&window_id) else {
            return;
        };
        if let (Some(access), Some(renderer)) = (self.access.get_mut(&id), self.renderers.get(&id))
        {
            access.process_event(renderer.window(), &event);
        }
        let content_scale = STATE.with(|state| {
            state
                .borrow()
                .windows
                .get(&id)
                .map_or(1.0, super::WindowSlot::content_scale)
        });
        match event {
            WindowEvent::RedrawRequested => {
                let kept = self
                    .renderers
                    .get(&id)
                    .is_some_and(WindowRenderer::keeps_its_frame);
                if super::with_window(id, |slot| slot.repaint_owes_a_frame(kept)) != Some(true) {
                    return;
                }
                report::requested(id);
                super::with_window(id, |slot| slot.frame_due = true);
                self.turn_now(event_loop);
            }
            WindowEvent::Resized(size) => {
                // In step: the surface follows, the program hears the new
                // size, and the frame at that size is presented before this
                // handler returns.
                if let Some(renderer) = self.renderers.get_mut(&id) {
                    // The size as the system gave it: 0 x 0 is a minimised
                    // window on Windows (the surface keeps 1 x 1).
                    let surface = (size.width.max(1), size.height.max(1));
                    if (renderer.size().width, renderer.size().height) != surface {
                        report::resized(id, size.width, size.height);
                    }
                    if renderer.resize(size) {
                        report::buffers_made();
                    }
                }
                report::requested(id);
                let scale = super::with_window(id, |slot| {
                    slot.device_size = (size.width.max(1), size.height.max(1));
                    slot.frame_due = true;
                    slot.content_scale()
                })
                .unwrap_or(1.0);
                self.queue(
                    id,
                    RawEvent::resized(
                        f64::from(size.width.max(1)) / scale,
                        f64::from(size.height.max(1)) / scale,
                    ),
                );
                self.turn_now(event_loop);
                if let Some(renderer) = self.renderers.get(&id) {
                    renderer.wait_for_the_screen();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(renderer) = self.renderers.get(&id) {
                    report::scale_changed(id, scale_factor, renderer.window());
                }
                report::requested(id);
                super::with_window(id, |slot| {
                    slot.scale_factor = scale_factor;
                    slot.frame_due = true;
                });
                self.queue(id, RawEvent::scale_changed(scale_factor));
            }
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                // Delivered, then closed when the turn returns.
                self.queue(id, RawEvent::close_requested());
                super::with_window(id, |slot| slot.closing = true);
                self.turn_now(event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = (position.x / content_scale, position.y / content_scale);
                super::with_window(id, |slot| slot.pointer = (x, y));
                self.queue(id, RawEvent::pointer_moved(x, y));
            }
            WindowEvent::CursorLeft { .. } => self.queue(id, RawEvent::pointer_left()),
            WindowEvent::MouseInput { state, button, .. } => {
                let ((x, y), modifiers) =
                    super::with_window(id, |slot| (slot.pointer, slot.modifiers))
                        .unwrap_or_default();
                self.queue(
                    id,
                    RawEvent::pointer_button(
                        state,
                        x,
                        y,
                        button,
                        modifiers,
                        super::input::since_start(),
                    ),
                );
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let ((x, y), modifiers) =
                    super::with_window(id, |slot| (slot.pointer, slot.modifiers))
                        .unwrap_or_default();
                self.queue(
                    id,
                    RawEvent::scrolled(x, y, delta, content_scale, modifiers),
                );
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                super::with_window(id, |slot| slot.modifiers = modifiers.state());
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let modifiers = super::with_window(id, |slot| slot.modifiers).unwrap_or_default();
                for raw in RawEvent::key(&event, modifiers) {
                    self.queue(id, raw);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => self.queue(id, RawEvent::text_input(text)),
            WindowEvent::Focused(focused) => {
                let was =
                    super::with_window(id, |slot| std::mem::replace(&mut slot.focused, focused));
                // Told to the program only when it changed (F176).
                if was == Some(!focused) {
                    self.queue(id, RawEvent::focus_changed(focused));
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.fit_buffers();
        if self.owes_a_turn {
            self.turn_now(event_loop);
        }
        if !self.finished {
            let drain_wake = self.drain.next_wake(Instant::now());
            let fit_wake = self.renderers.values().filter_map(WindowRenderer::fit_at);
            let host_wake = drain_wake.into_iter().chain(fit_wake).min();
            self.control_flow = wait_for(self.deadline, host_wake);
            event_loop.set_control_flow(self.control_flow);
        }
    }
}
