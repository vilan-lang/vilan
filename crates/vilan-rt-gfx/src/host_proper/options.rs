//! A window's options (F198): what `WindowBuilder` asks of the window system
//! beyond a title, a size and a background, and what an open `Window` may
//! change.
//!
//! # The boundary
//!
//! Every host function is a flat call over scalars, strings and ids (a second
//! host exports the same list), and `__gfx_open` already takes seven scalars,
//! so an option does not lengthen it. Two calls carry them instead, sharing
//! ONE table of `which` indices ([`which`]; `vilan/std/src/gfx.vl` keeps the
//! same table where the externs are declared):
//!
//! - `__gfx_open_option(which, a, b)` ([`open_option`]), before the open: the
//!   option is HELD by the host and taken by the next `__gfx_open` at the
//!   moment that open is CALLED — not when its window is made between turns,
//!   and not when its task first runs — so two builders opening in one turn
//!   each open with their own (a refused open takes its options too);
//! - `__gfx_window_set(window, which, a, b)` ([`window_set`]), on an open
//!   window: answers `""`, or why the request is impossible.
//!
//! The title is a string, so it has a call of its own (`__gfx_set_title`), and
//! the position is read through `__gfx_window_number` (4: whether the platform
//! can say, 5 and 6: x and y in dp).
//!
//! # The rules
//!
//! - An option the platform does not have is IGNORED (`std::gfx`'s doc
//!   comments say where each applies); a position the platform cannot read is
//!   `None`. Nothing is queried.
//! - Lengths and positions are dp. A position is the window's outer top-left
//!   corner in the virtual desktop's coordinates as `winit` reports them,
//!   converted with the window's scale factor (`winit`'s logical position).
//! - An impossible request is refused, in the voice of the size refusal
//!   `open` already had: a minimum or maximum side under 1 dp or not finite, a
//!   minimum larger than the maximum, a size outside the pair, a position that
//!   is not a finite number.
//! - While a window is not resizable its size limits are KEPT and applied
//!   when it is made resizable again. On X11 `winit` makes a window
//!   unresizable by setting its minimum and maximum to its size, and making it
//!   resizable again restores the limits `winit` itself recorded — which, for
//!   a window OPENED unresizable, are that same size: it stayed stuck. The
//!   host re-applies its own limits after every `set_resizable(true)`.

use std::cell::RefCell;

use super::fail;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::window::{ResizeDirection, Window, WindowAttributes};

/// The `which` indices of `__gfx_open_option` and `__gfx_window_set`: one
/// table for both, an index meaning the same thing in each call that takes
/// it. `a` and `b` are the call's two numbers; a flag is 1 or 0.
pub(crate) mod which {
    /// Both: the title bar and the border (`a`).
    pub(crate) const DECORATIONS: i32 = 0;
    /// Both: whether the person may resize the window (`a`).
    pub(crate) const RESIZABLE: i32 = 1;
    /// Both: the minimum inner size, `a` x `b` dp.
    pub(crate) const MIN_SIZE: i32 = 2;
    /// Both: the maximum inner size, `a` x `b` dp.
    pub(crate) const MAX_SIZE: i32 = 3;
    /// Both: the outer top-left corner at (`a`, `b`) dp.
    pub(crate) const POSITION: i32 = 4;
    /// Open only: centred on its monitor.
    pub(crate) const CENTERED: i32 = 5;
    /// Open only: kept out of the taskbar (`a`).
    pub(crate) const SKIP_TASKBAR: i32 = 6;
    /// Open only: an undecorated window's drop shadow (`a`).
    pub(crate) const SHADOW: i32 = 7;
    /// Window only: no minimum size.
    pub(crate) const CLEAR_MIN_SIZE: i32 = 8;
    /// Window only: no maximum size.
    pub(crate) const CLEAR_MAX_SIZE: i32 = 9;
    /// Window only: minimised.
    pub(crate) const MINIMIZE: i32 = 10;
    /// Window only: maximised (`a` 1) or restored from it (`a` 0).
    pub(crate) const MAXIMIZED: i32 = 11;
    /// Window only: the person's held pointer moves the window.
    pub(crate) const START_DRAG: i32 = 12;
    /// Window only: the held pointer resizes it from edge `a` (0 top, 1 bottom,
    /// 2 left, 3 right, 4 top left, 5 top right, 6 bottom left, 7 bottom
    /// right: `std::gfx`'s `WindowEdge` in its declared order).
    pub(crate) const START_RESIZE: i32 = 13;
}

/// Where a window opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Placement {
    /// Where the window system puts it.
    System,
    /// Its outer top-left corner at this point, in dp.
    At(f64, f64),
    /// Centred on the monitor it would open on (the primary one if none is
    /// known).
    Centered,
}

/// The options of one window: asked for before it opened, and, for the size
/// limits and resizability, kept up to date while it is open.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowOptions {
    pub(crate) decorations: bool,
    pub(crate) resizable: bool,
    /// In dp.
    pub(crate) min_size: Option<(f64, f64)>,
    /// In dp.
    pub(crate) max_size: Option<(f64, f64)>,
    pub(crate) placement: Placement,
    pub(crate) skip_taskbar: bool,
    /// `None`: the platform's default (none on Windows, a shadow on macOS).
    pub(crate) shadow: Option<bool>,
    /// Whether the window takes the keyboard focus when it opens. Always
    /// `true` but on the dev host, which reopens a window on every save and
    /// must not take the focus from the editor the save came from
    /// ([`open_unfocused`]). No std option sets it.
    pub(crate) active: bool,
}

impl Default for WindowOptions {
    fn default() -> WindowOptions {
        WindowOptions {
            decorations: true,
            resizable: true,
            min_size: None,
            max_size: None,
            placement: Placement::System,
            skip_taskbar: false,
            shadow: None,
            active: true,
        }
    }
}

thread_local! {
    /// The options `__gfx_open_option` has set since the last `__gfx_open`.
    static PENDING: RefCell<WindowOptions> = RefCell::new(WindowOptions::default());
}

fn flag(value: f64) -> bool {
    value != 0.0
}

/// `__gfx_open_option(which, a, b)` — an option for the next window opened
/// (the [`which`] table; open-only and shared indices). Held until the next
/// `__gfx_open` CALL takes it ([`take_pending`]); a later call for the same
/// option replaces the earlier, and `CENTERED` and `POSITION` replace each
/// other.
pub fn open_option(which: i32, a: f64, b: f64) {
    PENDING.with(|pending| {
        let mut options = pending.borrow_mut();
        match which {
            which::DECORATIONS => options.decorations = flag(a),
            which::RESIZABLE => options.resizable = flag(a),
            which::MIN_SIZE => options.min_size = Some((a, b)),
            which::MAX_SIZE => options.max_size = Some((a, b)),
            which::POSITION => options.placement = Placement::At(a, b),
            which::CENTERED => options.placement = Placement::Centered,
            which::SKIP_TASKBAR => options.skip_taskbar = flag(a),
            which::SHADOW => options.shadow = Some(flag(a)),
            _ => fail(&format!(
                "{which} is not a `std::gfx` window option to open with"
            )),
        }
    });
}

/// The next window opened does not take the keyboard focus, where the window
/// system can open one so (Windows and macOS; X11 and Wayland cannot, and
/// the window manager decides). For a second host only: the dev host reopens
/// a window that did not have the focus when the program was restarted
/// (gfx-dev-host.md section 4, stage 1). Held as the other options are.
pub fn open_unfocused() {
    PENDING.with(|pending| pending.borrow_mut().active = false);
}

/// Why an open of a `width` x `height` dp window would be refused with the
/// options set since the last open, or `None`; takes nothing. For a second
/// host that wants to change the size a program asked for (the dev host
/// restores a window's size after a restart) without making the open fail.
pub fn open_refusal(width: f64, height: f64) -> Option<String> {
    PENDING.with(|pending| pending.borrow().refusal(width, height))
}

/// The options set since the last open, leaving none: what `__gfx_open`
/// takes when it is called.
pub(crate) fn take_pending() -> WindowOptions {
    PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// `true` for a side `open` accepts: at least 1 dp, and finite.
fn side_ok(length: f64) -> bool {
    length >= 1.0 && length.is_finite()
}

/// Why a minimum or maximum size (`what`: "minimum" or "maximum") is
/// impossible on its own, or `None`.
pub(crate) fn limit_refusal(what: &str, (width, height): (f64, f64)) -> Option<String> {
    (!(side_ok(width) && side_ok(height))).then(|| {
        format!(
            "cannot give a window a {what} size of {width} x {height} dp: both sides must be at \
             least 1"
        )
    })
}

/// Why a minimum and a maximum cannot both hold, or `None`.
pub(crate) fn pair_refusal(min: (f64, f64), max: (f64, f64)) -> Option<String> {
    (min.0 > max.0 || min.1 > max.1).then(|| {
        format!(
            "cannot give a window a minimum size of {} x {} dp and a maximum of {} x {} dp: the \
             minimum is larger",
            min.0, min.1, max.0, max.1
        )
    })
}

/// Why a position is impossible, or `None`.
pub(crate) fn position_refusal(x: f64, y: f64) -> Option<String> {
    (!(x.is_finite() && y.is_finite()))
        .then(|| format!("cannot place a window at {x}, {y} dp: both must be finite numbers"))
}

impl WindowOptions {
    /// Why a window of `width` x `height` dp cannot open with these options,
    /// or `None`. The size's own refusal comes first, as it did before there
    /// were options.
    pub(crate) fn refusal(&self, width: f64, height: f64) -> Option<String> {
        if !(side_ok(width) && side_ok(height)) {
            return Some(format!(
                "cannot open a window of {width} x {height} dp: both sides must be at least 1"
            ));
        }
        if let Some(refusal) = self
            .min_size
            .and_then(|min| limit_refusal("minimum", min))
            .or_else(|| self.max_size.and_then(|max| limit_refusal("maximum", max)))
        {
            return Some(refusal);
        }
        if let (Some(min), Some(max)) = (self.min_size, self.max_size)
            && let Some(refusal) = pair_refusal(min, max)
        {
            return Some(refusal);
        }
        if let Some((min_width, min_height)) = self.min_size
            && (width < min_width || height < min_height)
        {
            return Some(format!(
                "cannot open a window of {width} x {height} dp: its minimum size is {min_width} \
                 x {min_height} dp"
            ));
        }
        if let Some((max_width, max_height)) = self.max_size
            && (width > max_width || height > max_height)
        {
            return Some(format!(
                "cannot open a window of {width} x {height} dp: its maximum size is {max_width} \
                 x {max_height} dp"
            ));
        }
        if let Placement::At(x, y) = self.placement {
            return position_refusal(x, y);
        }
        None
    }

    /// The window system's attributes for these options, on top of `base`.
    /// The size limits are given only to a resizable window (see the module's
    /// rules); an unresizable one keeps them for later.
    pub(crate) fn attributes(&self, base: WindowAttributes) -> WindowAttributes {
        let mut attributes = base
            .with_decorations(self.decorations)
            .with_resizable(self.resizable)
            .with_active(self.active);
        if self.resizable {
            if let Some((width, height)) = self.min_size {
                attributes = attributes.with_min_inner_size(LogicalSize::new(width, height));
            }
            if let Some((width, height)) = self.max_size {
                attributes = attributes.with_max_inner_size(LogicalSize::new(width, height));
            }
        }
        if let Placement::At(x, y) = self.placement {
            attributes = attributes.with_position(LogicalPosition::new(x, y));
        }
        platform_attributes(self, attributes)
    }

    /// One line for the hardware report: every option as asked, the
    /// platform's own default named as such.
    pub(crate) fn text(&self) -> String {
        let size = |size: Option<(f64, f64)>| {
            size.map_or_else(
                || "none".to_string(),
                |(width, height)| format!("{width}x{height} dp"),
            )
        };
        let placement = match self.placement {
            Placement::System => "the system's".to_string(),
            Placement::At(x, y) => format!("{x},{y} dp"),
            Placement::Centered => "centered".to_string(),
        };
        let shadow = self.shadow.map_or_else(
            || "the platform's default".to_string(),
            |shadow| shadow.to_string(),
        );
        format!(
            "decorations {}, resizable {}, min size {}, max size {}, position {placement}, skip \
             taskbar {}, shadow {shadow}",
            self.decorations,
            self.resizable,
            size(self.min_size),
            size(self.max_size),
            self.skip_taskbar
        )
    }
}

/// Windows: the taskbar and the undecorated shadow.
#[cfg(target_os = "windows")]
fn platform_attributes(options: &WindowOptions, attributes: WindowAttributes) -> WindowAttributes {
    use winit::platform::windows::WindowAttributesExtWindows;
    let attributes = attributes.with_skip_taskbar(options.skip_taskbar);
    match options.shadow {
        Some(shadow) => attributes.with_undecorated_shadow(shadow),
        None => attributes,
    }
}

/// macOS: the window's shadow. No per-window taskbar switch (the Dock entry
/// is the application's).
#[cfg(target_os = "macos")]
fn platform_attributes(options: &WindowOptions, attributes: WindowAttributes) -> WindowAttributes {
    use winit::platform::macos::WindowAttributesExtMacOS;
    match options.shadow {
        Some(shadow) => attributes.with_has_shadow(shadow),
        None => attributes,
    }
}

/// X11 and Wayland: neither the taskbar nor the shadow has a switch in
/// `winit` (an X11 window TYPE would change more than the taskbar).
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_attributes(_options: &WindowOptions, attributes: WindowAttributes) -> WindowAttributes {
    attributes
}

/// The outer top-left corner, in physical pixels, that centres a window of
/// outer size `outer` on a monitor at `monitor_position` of `monitor_size`.
/// A window larger than the monitor overhangs it equally on both sides.
pub(crate) fn centered(
    monitor_position: PhysicalPosition<i32>,
    monitor_size: PhysicalSize<u32>,
    outer: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let offset = |monitor: u32, window: u32| {
        let left_over = i64::from(monitor) - i64::from(window);
        // Toward negative infinity, so the overhang of an odd difference is
        // on the same side for a window larger than its monitor as for one
        // smaller.
        left_over.div_euclid(2)
    };
    let x = i64::from(monitor_position.x) + offset(monitor_size.width, outer.width);
    let y = i64::from(monitor_position.y) + offset(monitor_size.height, outer.height);
    let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    PhysicalPosition::new(clamp(x), clamp(y))
}

/// A position the platform reports in physical pixels, in dp at the window's
/// scale factor: what `winit`'s logical position is.
pub(crate) fn position_in_dp(physical: PhysicalPosition<i32>, scale_factor: f64) -> (f64, f64) {
    let logical: LogicalPosition<f64> = physical.to_logical(scale_factor);
    (logical.x, logical.y)
}

/// Centres `window` (made, still hidden) on its monitor, or on the primary
/// one when its own is not known; on a platform that cannot place a window
/// (Wayland) the request is ignored there.
pub(crate) fn center(window: &Window, primary: Option<winit::monitor::MonitorHandle>) {
    let Some(monitor) = window.current_monitor().or(primary) else {
        return;
    };
    window.set_outer_position(centered(
        monitor.position(),
        monitor.size(),
        window.outer_size(),
    ));
}

/// The resize direction of `std::gfx`'s `WindowEdge` code `edge`.
pub(crate) fn resize_direction(edge: f64) -> ResizeDirection {
    match edge as i32 {
        0 => ResizeDirection::North,
        1 => ResizeDirection::South,
        2 => ResizeDirection::West,
        3 => ResizeDirection::East,
        4 => ResizeDirection::NorthWest,
        5 => ResizeDirection::NorthEast,
        6 => ResizeDirection::SouthWest,
        7 => ResizeDirection::SouthEast,
        _ => fail(&format!("{edge} is not a `std::gfx` window edge")),
    }
}

/// Applies a change to an open window (`__gfx_window_set`'s window half),
/// keeping `options` up to date. Answers why it is impossible, or `None`.
/// `window` is `None` for a window not made yet, whose options are still
/// recorded for the make.
pub(crate) fn apply(
    options: &mut WindowOptions,
    window: Option<&Window>,
    which: i32,
    a: f64,
    b: f64,
) -> Option<String> {
    let limits = |window: &Window, options: &WindowOptions| {
        window.set_min_inner_size(
            options
                .min_size
                .map(|(width, height)| LogicalSize::new(width, height)),
        );
        window.set_max_inner_size(
            options
                .max_size
                .map(|(width, height)| LogicalSize::new(width, height)),
        );
    };
    match which {
        which::DECORATIONS => {
            options.decorations = flag(a);
            if let Some(window) = window {
                window.set_decorations(options.decorations);
            }
        }
        which::RESIZABLE => {
            options.resizable = flag(a);
            if let Some(window) = window {
                window.set_resizable(options.resizable);
                if options.resizable {
                    // The host's limits, never `winit`'s record of them (the
                    // module's rules: X11 restores a stale pair).
                    limits(window, options);
                }
            }
        }
        which::MIN_SIZE | which::MAX_SIZE | which::CLEAR_MIN_SIZE | which::CLEAR_MAX_SIZE => {
            let (mut min, mut max) = (options.min_size, options.max_size);
            match which {
                which::MIN_SIZE => {
                    if let Some(refusal) = limit_refusal("minimum", (a, b)) {
                        return Some(refusal);
                    }
                    min = Some((a, b));
                }
                which::MAX_SIZE => {
                    if let Some(refusal) = limit_refusal("maximum", (a, b)) {
                        return Some(refusal);
                    }
                    max = Some((a, b));
                }
                which::CLEAR_MIN_SIZE => min = None,
                _ => max = None,
            }
            if let (Some(min), Some(max)) = (min, max)
                && let Some(refusal) = pair_refusal(min, max)
            {
                return Some(refusal);
            }
            options.min_size = min;
            options.max_size = max;
            if let Some(window) = window
                && options.resizable
            {
                limits(window, options);
            }
        }
        which::POSITION => {
            if let Some(refusal) = position_refusal(a, b) {
                return Some(refusal);
            }
            if let Some(window) = window {
                window.set_outer_position(LogicalPosition::new(a, b));
            }
        }
        which::MINIMIZE => {
            if let Some(window) = window {
                window.set_minimized(true);
            }
        }
        which::MAXIMIZED => {
            if let Some(window) = window {
                window.set_maximized(flag(a));
            }
        }
        // A failure from the window system (no pointer held, a platform that
        // has no such request) is ignored: the window stays where it is.
        which::START_DRAG => {
            if let Some(window) = window {
                let _ = window.drag_window();
            }
        }
        which::START_RESIZE => {
            let direction = resize_direction(a);
            if let Some(window) = window {
                let _ = window.drag_resize_window(direction);
            }
        }
        _ => fail(&format!(
            "{which} is not a `std::gfx` window option to change"
        )),
    }
    None
}

/// The window's outer position in dp, where the platform can say.
pub(crate) fn position(window: &Window) -> Option<(f64, f64)> {
    window
        .outer_position()
        .ok()
        .map(|physical| position_in_dp(physical, window.scale_factor()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_refusal_comes_first_and_keeps_its_wording() {
        let options = WindowOptions {
            min_size: Some((0.0, 10.0)),
            ..WindowOptions::default()
        };
        assert_eq!(
            options.refusal(0.5, 100.0).as_deref(),
            Some("cannot open a window of 0.5 x 100 dp: both sides must be at least 1")
        );
        assert_eq!(WindowOptions::default().refusal(320.0, 200.0), None);
    }

    #[test]
    fn a_limit_under_one_dp_or_not_finite_is_refused() {
        for (what, options) in [
            (
                "minimum",
                WindowOptions {
                    min_size: Some((0.5, 10.0)),
                    ..WindowOptions::default()
                },
            ),
            (
                "maximum",
                WindowOptions {
                    max_size: Some((f64::INFINITY, 900.0)),
                    ..WindowOptions::default()
                },
            ),
            (
                "maximum",
                WindowOptions {
                    max_size: Some((900.0, f64::NAN)),
                    ..WindowOptions::default()
                },
            ),
        ] {
            let refusal = options.refusal(320.0, 200.0).expect("refused");
            assert!(
                refusal.starts_with(&format!("cannot give a window a {what} size of "))
                    && refusal.ends_with("dp: both sides must be at least 1"),
                "{refusal}"
            );
        }
        assert_eq!(
            limit_refusal("minimum", (0.5, 10.0)).as_deref(),
            Some(
                "cannot give a window a minimum size of 0.5 x 10 dp: both sides must be at least 1"
            )
        );
    }

    #[test]
    fn a_minimum_larger_than_the_maximum_is_refused_on_either_side() {
        for (min, max) in [
            ((400.0, 100.0), (300.0, 900.0)),
            ((100.0, 950.0), (300.0, 900.0)),
        ] {
            let options = WindowOptions {
                min_size: Some(min),
                max_size: Some(max),
                ..WindowOptions::default()
            };
            let refusal = options.refusal(320.0, 200.0).expect("refused");
            assert!(refusal.ends_with("the minimum is larger"), "{refusal}");
        }
        // Equal is a fixed size, not a refusal.
        let fixed = WindowOptions {
            min_size: Some((320.0, 200.0)),
            max_size: Some((320.0, 200.0)),
            ..WindowOptions::default()
        };
        assert_eq!(fixed.refusal(320.0, 200.0), None);
    }

    #[test]
    fn a_size_outside_the_pair_is_refused() {
        let options = WindowOptions {
            min_size: Some((200.0, 100.0)),
            max_size: Some((800.0, 600.0)),
            ..WindowOptions::default()
        };
        assert_eq!(
            options.refusal(150.0, 300.0).as_deref(),
            Some("cannot open a window of 150 x 300 dp: its minimum size is 200 x 100 dp")
        );
        assert_eq!(
            options.refusal(400.0, 601.0).as_deref(),
            Some("cannot open a window of 400 x 601 dp: its maximum size is 800 x 600 dp")
        );
        assert_eq!(options.refusal(200.0, 600.0), None, "the bounds are inside");
    }

    #[test]
    fn a_position_that_is_not_finite_is_refused() {
        let options = WindowOptions {
            placement: Placement::At(f64::NAN, 10.0),
            ..WindowOptions::default()
        };
        assert_eq!(
            options.refusal(320.0, 200.0).as_deref(),
            Some("cannot place a window at NaN, 10 dp: both must be finite numbers")
        );
        let negative = WindowOptions {
            placement: Placement::At(-40.0, -1.5),
            ..WindowOptions::default()
        };
        assert_eq!(
            negative.refusal(320.0, 200.0),
            None,
            "left of or above the primary monitor is a place"
        );
    }

    #[test]
    fn options_are_held_until_an_open_takes_them_and_the_later_placement_wins() {
        let _ = take_pending();
        open_option(which::DECORATIONS, 0.0, 0.0);
        open_option(which::POSITION, 10.0, 20.0);
        open_option(which::CENTERED, 0.0, 0.0);
        open_option(which::MIN_SIZE, 100.0, 50.0);
        let taken = take_pending();
        assert!(!taken.decorations);
        assert_eq!(taken.placement, Placement::Centered);
        assert_eq!(taken.min_size, Some((100.0, 50.0)));
        assert_eq!(take_pending(), WindowOptions::default(), "taken once");
        open_option(which::CENTERED, 0.0, 0.0);
        open_option(which::POSITION, 10.0, 20.0);
        assert_eq!(take_pending().placement, Placement::At(10.0, 20.0));
    }

    #[test]
    fn a_window_only_index_is_not_an_open_option() {
        let failure = std::panic::catch_unwind(|| open_option(which::START_DRAG, 0.0, 0.0))
            .expect_err("refused");
        let message = failure.downcast_ref::<String>().expect("a message");
        assert!(
            message.contains("12 is not a `std::gfx` window option to open with"),
            "{message}"
        );
    }

    #[test]
    fn a_change_to_the_limits_is_held_to_the_pair_and_kept() {
        let mut options = WindowOptions::default();
        assert_eq!(
            apply(&mut options, None, which::MAX_SIZE, 800.0, 600.0),
            None
        );
        assert_eq!(
            apply(&mut options, None, which::MIN_SIZE, 900.0, 100.0).as_deref(),
            Some(
                "cannot give a window a minimum size of 900 x 100 dp and a maximum of 800 x 600 \
                 dp: the minimum is larger"
            )
        );
        assert_eq!(options.min_size, None, "a refused change changes nothing");
        assert_eq!(
            apply(&mut options, None, which::MIN_SIZE, 200.0, 100.0),
            None
        );
        assert!(
            apply(&mut options, None, which::MAX_SIZE, 150.0, 600.0).is_some(),
            "a maximum under the minimum"
        );
        assert_eq!(
            apply(&mut options, None, which::CLEAR_MAX_SIZE, 0.0, 0.0),
            None
        );
        assert_eq!(options.max_size, None);
        assert_eq!(
            apply(&mut options, None, which::MIN_SIZE, 900.0, 100.0),
            None
        );
        assert_eq!(options.min_size, Some((900.0, 100.0)));
        assert_eq!(
            apply(&mut options, None, which::CLEAR_MIN_SIZE, 0.0, 0.0),
            None
        );
        assert_eq!(options.min_size, None);
        assert!(apply(&mut options, None, which::MIN_SIZE, 0.0, 100.0).is_some());
        assert!(apply(&mut options, None, which::POSITION, f64::INFINITY, 0.0).is_some());
        assert_eq!(apply(&mut options, None, which::RESIZABLE, 0.0, 0.0), None);
        assert!(!options.resizable);
    }

    #[test]
    fn an_open_only_index_is_not_a_change() {
        let mut options = WindowOptions::default();
        let failure =
            std::panic::catch_unwind(move || apply(&mut options, None, which::CENTERED, 0.0, 0.0))
                .expect_err("refused");
        let message = failure.downcast_ref::<String>().expect("a message");
        assert!(
            message.contains("5 is not a `std::gfx` window option to change"),
            "{message}"
        );
    }

    #[test]
    fn centring_splits_what_is_left_over_and_overhangs_a_small_monitor_evenly() {
        let at = |x, y| PhysicalPosition::new(x, y);
        let size = |width, height| PhysicalSize::new(width, height);
        assert_eq!(
            centered(at(0, 0), size(1280, 1024), size(300, 200)),
            at(490, 412)
        );
        // A second monitor to the right, at 2x: physical throughout.
        assert_eq!(
            centered(at(1920, 0), size(2560, 1440), size(801, 600)),
            at(1920 + 879, 420)
        );
        // Larger than its monitor: the overhang is on both sides.
        assert_eq!(
            centered(at(0, 0), size(800, 600), size(1001, 700)),
            at(-101, -50)
        );
    }

    #[test]
    fn a_reported_position_is_in_dp_at_the_windows_scale() {
        assert_eq!(
            position_in_dp(PhysicalPosition::new(300, -150), 1.5),
            (200.0, -100.0)
        );
        assert_eq!(
            position_in_dp(PhysicalPosition::new(37, 12), 1.0),
            (37.0, 12.0)
        );
    }

    #[test]
    fn every_edge_code_has_its_direction() {
        let directions: Vec<ResizeDirection> = (0..8)
            .map(|edge| resize_direction(f64::from(edge)))
            .collect();
        assert_eq!(
            directions,
            vec![
                ResizeDirection::North,
                ResizeDirection::South,
                ResizeDirection::West,
                ResizeDirection::East,
                ResizeDirection::NorthWest,
                ResizeDirection::NorthEast,
                ResizeDirection::SouthWest,
                ResizeDirection::SouthEast,
            ]
        );
        assert!(std::panic::catch_unwind(|| resize_direction(8.0)).is_err());
    }

    #[test]
    fn the_report_line_names_every_option() {
        assert_eq!(
            WindowOptions::default().text(),
            "decorations true, resizable true, min size none, max size none, position the \
             system's, skip taskbar false, shadow the platform's default"
        );
        let options = WindowOptions {
            decorations: false,
            resizable: false,
            min_size: Some((200.0, 100.0)),
            max_size: Some((800.5, 600.0)),
            placement: Placement::At(-10.0, 40.0),
            skip_taskbar: true,
            shadow: Some(false),
            active: false,
        };
        assert_eq!(
            options.text(),
            "decorations false, resizable false, min size 200x100 dp, max size 800.5x600 dp, \
             position -10,40 dp, skip taskbar true, shadow false"
        );
    }
}
