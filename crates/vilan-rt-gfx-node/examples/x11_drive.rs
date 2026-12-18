//! The window system's side of the addon's tests (`tests/node.rs`): what a
//! person or a window manager does to a window, through the X server, so the
//! JavaScript drivers in `tests/js/` can do it from inside the virtual
//! display they run in. The window is found by its title.
//!
//!     x11_drive click <title> <x> <y>    move the pointer there, press, release
//!     x11_drive resize <title> <w> <h>   ask for the inside to be w x h pixels
//!     x11_drive focus <title>            give the window the keyboard, as a window
//!                                        manager does (the display has none, and a
//!                                        window there is never focused by itself)
//!     x11_drive close <title>            the close message a window manager sends
//!
//! Prints `done` once the server has handled the requests.

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match x11::run(&words) {
        Ok(()) => println!("done"),
        Err(error) => {
            eprintln!("x11_drive {}: {error}", words.join(" "));
            std::process::exit(2);
        }
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, InputFocus,
        MapState, Window,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;

    type Failure = Box<dyn std::error::Error>;

    const BUTTON_PRESS: u8 = 4;
    const BUTTON_RELEASE: u8 = 5;
    const MOTION_NOTIFY: u8 = 6;
    const LEFT_BUTTON: u8 = 1;

    fn number<T: std::str::FromStr>(text: &str) -> Result<T, Failure> {
        text.parse()
            .map_err(|_| format!("{text:?} is not a number").into())
    }

    pub fn run(words: &[&str]) -> Result<(), Failure> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        match words {
            ["click", title, x, y] => {
                let window = find_window(&connection, root, title)?;
                let on_root = connection
                    .translate_coordinates(window, root, number(x)?, number(y)?)?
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
            }
            ["resize", title, width, height] => {
                let window = find_window(&connection, root, title)?;
                connection.configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .width(number::<u32>(width)?)
                        .height(number::<u32>(height)?),
                )?;
            }
            ["focus", title] => {
                let window = find_window(&connection, root, title)?;
                connection.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?;
            }
            ["close", title] => {
                let window = find_window(&connection, root, title)?;
                let protocols = connection
                    .intern_atom(false, b"WM_PROTOCOLS")?
                    .reply()?
                    .atom;
                let delete_window = connection
                    .intern_atom(false, b"WM_DELETE_WINDOW")?
                    .reply()?
                    .atom;
                let message =
                    ClientMessageEvent::new(32, window, protocols, [delete_window, 0, 0, 0, 0]);
                connection.send_event(false, window, EventMask::NO_EVENT, message)?;
            }
            _ => {
                return Err(
                    "expected click, resize, focus or close (see the file's header)".into(),
                );
            }
        }
        // A round trip: the server has handled every request before this
        // connection closes.
        connection.get_input_focus()?.reply()?;
        Ok(())
    }

    /// The viewable child of the root window titled `title`.
    fn find_window(
        connection: &impl Connection,
        root: Window,
        title: &str,
    ) -> Result<Window, Failure> {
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
                if named.value == title.as_bytes() {
                    return Ok(child);
                }
            }
        }
        Err(format!("no viewable window titled {title:?}").into())
    }
}

/// X11 is Linux's here.
#[cfg(not(target_os = "linux"))]
mod x11 {
    pub fn run(_words: &[&str]) -> Result<(), String> {
        Err("the drive is through X11, which is Linux's here".to_string())
    }
}
