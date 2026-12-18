//! The NATIVE program's side of `std::gfx` and `std::ui` (cargo feature
//! `native`, on by default): the functions the emitted Rust of a program
//! that reaches `std::gfx` calls (`vilan/std/src/gfx.vl` binds each as an
//! `__gfx_*` extern, `ui.vl` each `__ui_*` one), at the paths the Rust
//! backend writes (`vilan-rust`'s `gfx_host_function`), over the host proper
//! ([`crate::host_proper`]). gfx-dev-host.md S1 split the two.
//!
//! This side is the contract of [`crate::host_proper`]'s documentation,
//! supplied by the native runtime (`vilan-rt`), and nothing more:
//!
//! - **The runtime's values at each function's edge.** A string crosses as
//!   the runtime's `Str`, bytes as its `Bytes`, an error as `Err(Str)`; the
//!   host proper's `&str`, `String` and `Vec<u8>` are converted here. The
//!   functions whose signature names none of them are the host proper's own,
//!   re-exported. The host values' printing and JSON faces (`Js`, `Json`)
//!   are the runtime's traits, so they are here too.
//! - **The executor running the program's turns** (native-ui.md R8, RULED:
//!   the window system's loop owns the main thread and the program runs on
//!   it, driven through the executor's hosted turn,
//!   [`vilan_rt::executor::turn`] and [`Program::turn`]). [`install`] opens
//!   the window system's loop and makes the executor a hosted one whose wake
//!   is that loop's (`vilan_rt_poll::install_hosted`, so sockets are waited
//!   on by a helper thread only while there are sockets); [`run_pending`] /
//!   [`block_on`] run the host proper's native driver ([`host_proper::run`])
//!   with the executor's turn in place of the executor's owned loops. Each
//!   window is an I/O source of the executor whose poll is the host proper's
//!   [`host_proper::window_work`], so a turn hands the program its window's
//!   work. An `open` is a promise its window's source resolves. Element
//!   timers wait on an executor timer (`ui.rs`). Closing the LAST window
//!   stops the program the way SIGTERM does
//!   ([`vilan_rt::executor::request_termination`]): servers drain, the loop
//!   ends, `main` returns, exit code 0, as `std::window` does.
//!
//! The emitted `main` of such a program is the usual one with three changes
//! (`vilan-rust`): [`install`] first, and the loop functions [`run_pending`]
//! / [`block_on`] in place of the executor's owned ones. A root failure that
//! raises out of a turn is caught in the loop's handler, the loop exits, and
//! the failure is raised again once the loop has returned, into the emitted
//! `main`'s guard (exit code 1, node's message). When the window system
//! cannot start (no display), [`install`] records why, every `open` answers
//! that reason as an `Err`, and the loop functions are the owned ones: the
//! program runs as it would without `std::gfx`.

pub mod clipboard;
pub mod ui;

pub use crate::host_proper::{
    PathBuilder, close, event_current, event_integer, event_next, event_number, frame_number,
    frame_token, layout_number, on_event, on_frame, open_option, path, path_builder, path_finish,
    path_number, path_segment, pop, push_clip, push_layer, push_transform, rectangle,
    request_redraw, shadow, text, texture, texture_size, underline, window_number,
};

use std::cell::RefCell;
use std::rc::Rc;

use vilan_rt::bytes::Bytes;
use vilan_rt::executor::{self, Interest, IoSource, Task, promise, register_io};
use vilan_rt::{Js, Json, Str, panic_with, str_new};
use winit::event_loop::EventLoop;

use crate::host_proper::{self, HostWake, Turn};
use crate::path::Path;
use crate::scene::Image;
use crate::text::TextLayout;

thread_local! {
    /// The window system's loop, from [`install`] until a loop function runs
    /// it.
    static EVENT_LOOP: RefCell<Option<EventLoop<HostWake>>> = const { RefCell::new(None) };
}

/// `vilan_rt_gfx::host::install()` — the first line of a `std::gfx`
/// program's `main`: opens the window system's loop on this (the main)
/// thread ([`host_proper::start`]) and makes the executor's loop a hosted
/// one woken through it. With no window system, installs the owned loop's
/// readiness wait instead.
pub fn install() {
    match host_proper::start() {
        Ok(event_loop) => {
            vilan_rt_poll::install_hosted(host_proper::waker(&event_loop));
            EVENT_LOOP.with(|slot| *slot.borrow_mut() = Some(event_loop));
        }
        Err(_) => vilan_rt_poll::install(),
    }
}

fn take_event_loop() -> Option<EventLoop<HostWake>> {
    EVENT_LOOP.with(|slot| slot.borrow_mut().take())
}

/// The executor, as the host proper's driver sees the program: a turn is a
/// hosted turn of the executor's loop (`turn`), and the last window's close
/// is a termination request.
struct Native<F: Fn() -> executor::Turn> {
    turn: F,
}

impl<F: Fn() -> executor::Turn> host_proper::Program for Native<F> {
    fn turn(&self) -> Turn {
        match (self.turn)() {
            executor::Turn::Finished(_) => Turn::Finished,
            executor::Turn::Idle { deadline, .. } => Turn::Idle { deadline },
        }
    }

    fn last_window_closed(&self) {
        // Unless a stop is already under way: a second request ends the
        // process at once, with exit code 1.
        if !executor::termination_requested() {
            executor::request_termination();
        }
    }
}

/// [`crate::host_proper::clipboard::shut_down`] when it is dropped: held by
/// the loop functions across the loop, so the clipboard goes when the loop
/// does, a failure raised out of it included.
struct ShutDownClipboardAfter;

impl Drop for ShutDownClipboardAfter {
    fn drop(&mut self) {
        host_proper::clipboard::shut_down();
    }
}

/// `vilan_rt::executor::run_pending`'s place in a `std::gfx` program with a
/// synchronous `main`: the window system's loop, turning the executor's loop
/// until it finishes. The owned loop when there is no window system.
pub fn run_pending() {
    let _clipboard = ShutDownClipboardAfter;
    match take_event_loop() {
        Some(event_loop) => host_proper::run(
            event_loop,
            &Native {
                turn: executor::turn,
            },
        ),
        None => executor::run_pending(),
    }
}

/// `vilan_rt::executor::block_on`'s place in a `std::gfx` program with an
/// `async` `main`: the root task started, the window system's loop turning
/// it until the loop finishes, and the root's value. The owned loop when
/// there is no window system.
pub fn block_on<T: Clone + 'static>(body: impl Future<Output = T> + 'static) -> T {
    let _clipboard = ShutDownClipboardAfter;
    match take_event_loop() {
        Some(event_loop) => {
            let program = executor::Program::start(body);
            host_proper::run(
                event_loop,
                &Native {
                    turn: || program.turn(),
                },
            );
            program.finish()
        }
        None => executor::block_on(body),
    }
}

// ------------------------------------------------------------- windows ---

/// How an open's answer reaches the program: the promise's resolve.
type Answer = Rc<dyn Fn(Result<u32, Str>)>;

/// `__gfx_open(title, width, height, red, green, blue, alpha)` —
/// `WindowBuilder::open` ([`host_proper::open`]): a promise of the window's
/// id, or of why it could not be made. A refusal resolves it at once; else
/// the window's I/O source ([`WindowSource`]) resolves it in a later turn.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn open(
    title: &Str,
    width: f64,
    height: f64,
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
) -> Task<Result<u32, Str>> {
    let id = match host_proper::open(title, width, height, red, green, blue, alpha) {
        Ok(id) => id,
        Err(reason) => {
            return promise(Rc::new(move |resolve: Answer| {
                resolve(Err(str_new(&reason)))
            }));
        }
    };
    register_io(Rc::new(WindowSource { id }));
    promise(Rc::new(move |resolve: Answer| {
        host_proper::on_open(
            id,
            Rc::new(move |answer: Result<u32, String>| {
                resolve(answer.map_err(|reason| str_new(&reason)))
            }),
        );
    }))
}

/// A window's events and frames, as the executor sees them: an I/O source
/// live from the moment the window is asked for until it is closed,
/// watching nothing. The host queues the window's events and runs a turn,
/// and its poll ([`host_proper::window_work`]) hands them to the program,
/// inside that turn.
pub(crate) struct WindowSource {
    pub(crate) id: u32,
}

impl IoSource for WindowSource {
    /// One kind of work per poll ([`host_proper::window_work`]). A `true`
    /// sends the loop back through the microtasks before the next poll, so a
    /// frame is built after every reaction to the events before it has
    /// settled.
    fn poll(&self) -> bool {
        host_proper::window_work(self.id)
    }

    fn interest(&self, _interest: &mut Interest) -> bool {
        true
    }

    fn is_live(&self) -> bool {
        host_proper::window_live(self.id)
    }
}

/// `__gfx_window_set(id, which, a, b)` ([`host_proper::window_set`]).
pub fn window_set(id: u32, which: i32, a: f64, b: f64) -> Str {
    str_new(&host_proper::window_set(id, which, a, b))
}

/// `__gfx_set_title(id, title)` ([`host_proper::set_title`]).
pub fn set_title(id: u32, title: &Str) {
    host_proper::set_title(id, title);
}

/// `__gfx_event_text()` ([`host_proper::event_text`]).
pub fn event_text() -> Str {
    str_new(&host_proper::event_text())
}

// ----------------------------------------------------------------- text ---

/// `__gfx_text_layout(text, family, name, size, line_height, weight, italic,
/// max_width)` ([`host_proper::text_layout`]).
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn text_layout(
    text: &Str,
    family: i32,
    name: &Str,
    size: f64,
    line_height: f64,
    weight: f64,
    italic: bool,
    max_width: f64,
) -> TextLayout {
    host_proper::text_layout(
        text,
        family,
        name,
        size,
        line_height,
        weight,
        italic,
        max_width,
    )
}

/// `__gfx_register_font(data)` ([`host_proper::register_font`]).
pub fn register_font(data: &Bytes) -> Result<Vec<Str>, Str> {
    host_proper::register_font(data.to_vec())
        .map(|families| families.iter().map(|family| str_new(family)).collect())
        .map_err(|error| str_new(&error))
}

// ------------------------------------------------------------- textures ---

/// `__gfx_texture_from_rgba(width, height, pixels)`
/// ([`host_proper::texture_from_rgba`]): the pixels COPIED in, so the caller
/// may write the `Bytes` it gave.
pub fn texture_from_rgba(width: u32, height: u32, pixels: &Bytes) -> Result<Image, Str> {
    host_proper::texture_from_rgba(width, height, pixels.to_vec()).map_err(|error| str_new(&error))
}

// ------------------------------------------------------------ offscreen ---

/// `__gfx_offscreen(width, height, scale_factor, software, background,
/// draw)` ([`host_proper::offscreen`]).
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
) -> Result<Bytes, Str> {
    host_proper::offscreen(
        width,
        height,
        scale_factor,
        software,
        red,
        green,
        blue,
        alpha,
        draw,
    )
    .map(Bytes::from_vec)
    .map_err(|error| str_new(&error))
}

// ----------------------------------------------------------------- paths ---

/// `__gfx_path_parse(data)` ([`host_proper::path_parse`]).
pub fn path_parse(data: &Str) -> Result<Path, Str> {
    host_proper::path_parse(data).map_err(|error| str_new(&error))
}

// ------------------------------------------- the host values' faces ---

impl Js for TextLayout {
    fn js(&self) -> String {
        panic_with(
            "printing a `TextLayout` is a host object's own inspection, which has no text form \
             (print its `size()` or `line_count()`)",
        )
    }
}

impl Json for TextLayout {
    fn json(&self) -> String {
        panic_with("a `TextLayout` is a host object, which has no JSON form")
    }
}

impl Js for Image {
    fn js(&self) -> String {
        panic_with(
            "printing a `Texture` is a host object's own inspection, which has no text form \
             (print its `width()` and `height()`)",
        )
    }
}

impl Json for Image {
    fn json(&self) -> String {
        panic_with("a `Texture` is a host object, which has no JSON form")
    }
}

impl Js for Path {
    fn js(&self) -> String {
        panic_with(
            "printing a `Path` is a host object's own inspection, which has no text form (print \
             its `bounds()`)",
        )
    }
}

impl Json for Path {
    fn json(&self) -> String {
        panic_with("a `Path` is a host object, which has no JSON form")
    }
}

impl Js for PathBuilder {
    fn js(&self) -> String {
        panic_with(
            "printing a `PathBuilder` is a host object's own inspection, which has no text form \
             (finish it and print the path's `bounds()`)",
        )
    }
}

impl Json for PathBuilder {
    fn json(&self) -> String {
        panic_with("a `PathBuilder` is a host object, which has no JSON form")
    }
}

#[cfg(test)]
mod tests;
