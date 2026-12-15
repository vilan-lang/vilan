//! A SECOND HOST of the host proper (gfx-dev-host.md S1's exit test): a
//! window opened, drawn and driven through `vilan_rt_gfx::host_proper` with
//! no runtime crate at all, every callback a plain Rust closure, and the
//! window system's loop driven by `winit`'s `pump_app_events` from a loop of
//! this program's own: the shape node's addon takes (S2), where node's loop
//! owns the thread and pumps the window system's when it has something.
//!
//!     cargo run --no-default-features --example second_host                # until you close it
//!     cargo run --no-default-features --example second_host -- --self-test # tests/second_host.rs
//!
//! It supplies the contract of the host proper's module documentation and
//! nothing else: a TURN ([`Plain`]: each due alarm, then each window's work
//! until there is none), what the LAST WINDOW'S CLOSE does (the program
//! ends), the ALARM element timers wait on (a list of due times, whose
//! earliest is the turn's deadline), and its callbacks as closures.
//!
//! The program: a column holding a 200 x 100 dp button (a `std::ui` stack)
//! whose click handler counts the click and sets a 30 ms element timer. Each
//! frame and each resize the window's event callback hears prints one line
//! naming the pump it happened in (`frame WxH pump=N`, `event resized WxH
//! pump=N`, in device pixels), so a test can see a resize presented in step:
//! the resized event and the frame at its size inside ONE pump.
//!
//! `--self-test` (X11 only) drives it through the X server, a step after
//! each pump that reached the step's condition: after the first frame it
//! clicks the button with XTEST (a real pointer's motion, press and
//! release); after the click and its timer it resizes the window to 400 x
//! 260; after the frame at that size it sends the window the
//! WM_DELETE_WINDOW message a window manager sends, and the program ends
//! when the window closes: exit code 0, `exited` printed. A watchdog exits 2
//! if the script stalls for 30 s.
//!
//! Between pumps the driver waits at most 100 ms (`pump_app_events`'s
//! timeout, cut shorter by the handler's own `control_flow`): the stand-in
//! for node's loop, which would instead wake on the window system's
//! descriptor and its own timers, and pump zero times while idle.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use vilan_rt_gfx::host_proper::{self as host, Alarms, Program, Shell, Turn, input, ui};
use vilan_rt_gfx::winit::event_loop::ControlFlow;
use vilan_rt_gfx::winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};

const TITLE: &str = "vilan second host";
const OPENING: (f64, f64) = (320.0, 200.0);
const RESIZED: (f64, f64) = (400.0, 260.0);
const BUTTON: (f64, f64) = (200.0, 100.0);
const TIMER_MS: f64 = 30.0;
const PUMP_AT_MOST: Duration = Duration::from_millis(100);
const WATCHDOG: Duration = Duration::from_secs(30);

thread_local! {
    /// The pump running now, counted from 1: what every printed line names.
    static PUMP: Cell<u64> = const { Cell::new(0) };
}

fn pump() -> u64 {
    PUMP.with(Cell::get)
}

/// One alarm armed by the host proper's element timers.
struct Pending {
    due: Instant,
    fire: Option<Box<dyn FnOnce()>>,
    cancelled: Rc<Cell<bool>>,
}

/// The alarms, as a list of due times: the contract's third item.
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
    /// Takes every alarm due at `now`, in arming order.
    fn take_due(&self, now: Instant) -> Vec<Box<dyn FnOnce()>> {
        let mut pending = self.pending.borrow_mut();
        pending.retain(|alarm| !alarm.cancelled.get());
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

/// The program's side, in plain Rust: the contract's first two items.
struct Plain {
    windows: RefCell<Vec<u32>>,
    alarms: ListAlarms,
    ended: Cell<bool>,
}

impl Program for Plain {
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
        if self.ended.get() {
            return Turn::Finished;
        }
        Turn::Idle {
            deadline: self.alarms.earliest(),
        }
    }

    fn last_window_closed(&self) {
        println!("last-window-closed pump={}", pump());
        self.ended.set(true);
    }
}

/// What the program has seen, for the script.
#[derive(Default)]
struct Seen {
    frames: Cell<u32>,
    /// The device size of the last frame built.
    last_frame: Cell<(u32, u32)>,
    clicks: Cell<u32>,
    timer_fired: Cell<bool>,
    scale_factor: Cell<f64>,
}

fn device(dp: f64, scale_factor: f64) -> u32 {
    (dp * scale_factor).round() as u32
}

/// The window's contents, once its open answered: a column holding the
/// button, mounted; the frame callback replaced by one that draws the
/// mounted tree as the host proper's own would, and prints the frame; the
/// event callback prints each resize.
fn build(window: u32, seen: &Rc<Seen>) {
    let root = ui::node(1);
    ui::set_length(&root, 0, 2, 1.0);
    ui::set_length(&root, 1, 2, 1.0);
    let button = ui::node(2);
    ui::set_length(&button, 0, 1, BUTTON.0);
    ui::set_length(&button, 1, 1, BUTTON.1);
    let group = ui::style_group(&button, -1);
    let layer = ui::style_layer(&button, group, false, 0, -1.0, -1.0);
    ui::style_color(&button, layer, 0, 0.2, 0.4, 0.9, 1.0);
    ui::style_end(&button);
    ui::add_child(&root, &button);
    let clicked = Rc::clone(seen);
    let timed = button.clone();
    ui::on(
        &button,
        5,
        Rc::new(move || {
            clicked.clicks.set(clicked.clicks.get() + 1);
            println!(
                "clicked at {},{} pump={}",
                host::event_number(0),
                host::event_number(1),
                pump()
            );
            let fired = Rc::clone(&clicked);
            ui::timer(
                &timed,
                TIMER_MS,
                -1.0,
                Rc::new(move || {
                    println!("timer fired pump={}", pump());
                    fired.timer_fired.set(true);
                }),
            );
        }),
    );
    ui::mount(window, &root);
    let drawn = Rc::clone(seen);
    host::on_frame(
        window,
        Rc::new(move || {
            let token = host::frame_token();
            let (width, height, scale) = (
                host::frame_number(1),
                host::frame_number(2),
                host::frame_number(3),
            );
            ui::layout(&root, width, height, scale);
            ui::paint(token, &root);
            let size = (device(width, scale), device(height, scale));
            drawn.frames.set(drawn.frames.get() + 1);
            drawn.last_frame.set(size);
            drawn.scale_factor.set(scale);
            println!("frame {}x{} pump={}", size.0, size.1, pump());
        }),
    );
    host::on_event(
        window,
        Rc::new(move || {
            loop {
                let kind = host::event_next(window);
                if kind < 0 {
                    break;
                }
                if kind == input::RESIZED {
                    let scale = host::window_number(window, 2);
                    println!(
                        "event resized {}x{} pump={}",
                        device(host::event_number(0), scale),
                        device(host::event_number(1), scale),
                        pump()
                    );
                }
            }
        }),
    );
}

/// What the self-test waits for next.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    FirstFrame,
    ClickAndTimer,
    ResizedFrame,
    Exit,
}

fn main() {
    let self_test = std::env::args().any(|argument| argument == "--self-test");
    let mut event_loop = match host::start() {
        Ok(event_loop) => event_loop,
        Err(reason) => {
            println!("failure: {reason}");
            std::process::exit(1);
        }
    };
    let program = Plain {
        windows: RefCell::new(Vec::new()),
        alarms: ListAlarms::default(),
        ended: Cell::new(false),
    };
    host::set_alarms(Rc::new(program.alarms.clone()));
    let seen = Rc::new(Seen::default());

    // The program's `main`, before the first pump: it asks for its window.
    let window = match host::open(TITLE, OPENING.0, OPENING.1, 1.0, 1.0, 1.0, 1.0) {
        Ok(window) => window,
        Err(reason) => {
            println!("failure: {reason}");
            std::process::exit(1);
        }
    };
    program.windows.borrow_mut().push(window);
    let built = Rc::clone(&seen);
    host::on_open(
        window,
        Rc::new(move |answer| match answer {
            Ok(id) => {
                println!("opened {id} pump={}", pump());
                build(id, &built);
            }
            Err(reason) => println!("failure: the open answered {reason}"),
        }),
    );

    let started = Instant::now();
    let mut step = Step::FirstFrame;
    let mut shell = Shell::new(&event_loop, &program);
    loop {
        PUMP.with(|count| count.set(count.get() + 1));
        let timeout = match shell.control_flow() {
            ControlFlow::WaitUntil(at) => at
                .saturating_duration_since(Instant::now())
                .min(PUMP_AT_MOST),
            ControlFlow::Wait | ControlFlow::Poll => PUMP_AT_MOST,
        };
        let status = event_loop.pump_app_events(Some(timeout), &mut shell);
        if matches!(status, PumpStatus::Exit(_)) || shell.finished() {
            break;
        }
        if !self_test {
            continue;
        }
        if started.elapsed() > WATCHDOG {
            println!("failure: the self-test stalled at {step:?}");
            std::process::exit(2);
        }
        step = match script(step, &seen) {
            Ok(next) => next,
            Err(reason) => {
                println!("failure: {reason}");
                std::process::exit(2);
            }
        };
    }
    shell.finish();
    host::clipboard::shut_down();
    println!(
        "exited pumps={} frames={} clicks={}",
        pump(),
        seen.frames.get(),
        seen.clicks.get()
    );
}

/// The self-test's next step, after a pump.
fn script(step: Step, seen: &Seen) -> Result<Step, String> {
    let scale = seen.scale_factor.get();
    Ok(match step {
        Step::FirstFrame if seen.frames.get() >= 1 => {
            let at = (
                device(BUTTON.0 / 2.0, scale) as i16,
                device(BUTTON.1 / 2.0, scale) as i16,
            );
            println!("injecting a click at {},{} pump={}", at.0, at.1, pump());
            x11::click(at).map_err(|error| format!("the click: {error}"))?;
            Step::ClickAndTimer
        }
        Step::ClickAndTimer if seen.clicks.get() >= 1 && seen.timer_fired.get() => {
            let size = (device(RESIZED.0, scale), device(RESIZED.1, scale));
            println!("resizing to {}x{} pump={}", size.0, size.1, pump());
            x11::resize(size).map_err(|error| format!("the resize: {error}"))?;
            Step::ResizedFrame
        }
        Step::ResizedFrame
            if seen.last_frame.get() == (device(RESIZED.0, scale), device(RESIZED.1, scale)) =>
        {
            println!("closing pump={}", pump());
            x11::close().map_err(|error| format!("the close: {error}"))?;
            Step::Exit
        }
        other => other,
    })
}

/// The window system's side of the script: real input through the X server
/// (XTEST), a resize the way a window manager would ask for one, and the
/// close message. The window is found by its title.
#[cfg(target_os = "linux")]
mod x11 {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, MapState,
        Window,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;

    type Failure = Box<dyn std::error::Error>;

    const BUTTON_PRESS: u8 = 4;
    const BUTTON_RELEASE: u8 = 5;
    const MOTION_NOTIFY: u8 = 6;
    const LEFT_BUTTON: u8 = 1;

    fn connect() -> Result<(x11rb::rust_connection::RustConnection, Window, Window), Failure> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let window = find_window(&connection, root)?;
        Ok((connection, root, window))
    }

    /// Moves the pointer to device pixel `at` of the window's inside, then
    /// presses and releases the left button.
    pub fn click(at: (i16, i16)) -> Result<(), Failure> {
        let (connection, root, window) = connect()?;
        let on_root = connection
            .translate_coordinates(window, root, at.0, at.1)?
            .reply()?;
        connection.xtest_fake_input(
            MOTION_NOTIFY,
            0,
            x11rb::CURRENT_TIME,
            root,
            on_root.dst_x,
            on_root.dst_y,
            0,
        )?;
        for kind in [BUTTON_PRESS, BUTTON_RELEASE] {
            connection.xtest_fake_input(
                kind,
                LEFT_BUTTON,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )?;
        }
        // A round trip: the server has handled every request before this
        // connection closes.
        connection.get_input_focus()?.reply()?;
        Ok(())
    }

    /// Asks for the window's inside to be `size` device pixels.
    pub fn resize(size: (u32, u32)) -> Result<(), Failure> {
        let (connection, _, window) = connect()?;
        connection.configure_window(
            window,
            &ConfigureWindowAux::new().width(size.0).height(size.1),
        )?;
        connection.get_input_focus()?.reply()?;
        Ok(())
    }

    /// What a window manager sends when the user clicks the close button.
    pub fn close() -> Result<(), Failure> {
        let (connection, _, window) = connect()?;
        let protocols = connection
            .intern_atom(false, b"WM_PROTOCOLS")?
            .reply()?
            .atom;
        let delete_window = connection
            .intern_atom(false, b"WM_DELETE_WINDOW")?
            .reply()?
            .atom;
        let message = ClientMessageEvent::new(32, window, protocols, [delete_window, 0, 0, 0, 0]);
        connection.send_event(false, window, EventMask::NO_EVENT, message)?;
        connection.get_input_focus()?.reply()?;
        Ok(())
    }

    /// The viewable child of the root window titled [`super::TITLE`].
    fn find_window(connection: &impl Connection, root: Window) -> Result<Window, Failure> {
        let net_name = connection
            .intern_atom(false, b"_NET_WM_NAME")?
            .reply()?
            .atom;
        let utf8 = connection.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
        for child in connection.query_tree(root)?.reply()?.children {
            if connection.get_window_attributes(child)?.reply()?.map_state != MapState::VIEWABLE {
                continue;
            }
            for (property, kind) in [
                (net_name, utf8),
                (AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()),
            ] {
                let named = connection
                    .get_property(false, child, property, kind, 0, 1024)?
                    .reply()?;
                if named.value == super::TITLE.as_bytes() {
                    return Ok(child);
                }
            }
        }
        Err(format!("no viewable window titled {:?}", super::TITLE).into())
    }
}

/// X11 is Linux's here: the self-test fails elsewhere, by name.
#[cfg(not(target_os = "linux"))]
mod x11 {
    const NOT_HERE: &str = "the self-test drives the window through X11, which is Linux's here";

    pub fn click(_at: (i16, i16)) -> Result<(), String> {
        Err(NOT_HERE.to_string())
    }

    pub fn resize(_size: (u32, u32)) -> Result<(), String> {
        Err(NOT_HERE.to_string())
    }

    pub fn close() -> Result<(), String> {
        Err(NOT_HERE.to_string())
    }
}
