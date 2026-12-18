//! A window's place kept across a restart (gfx-dev-host.md section 4, stage
//! 1, R5): `vilan run --watch` ends the program on a save and starts the new
//! build, and each window comes back where it was, at its size, maximised
//! or not.
//!
//! The watcher owns the remembered places and keeps them between two rounds
//! only, in its own memory: it asks the ending program for them
//! ([`describe`], through the loader) and hands them to the next one in its
//! environment ([`remember`]). This side reads and applies them; the text
//! between the two is opaque to the watcher.
//!
//! # Matching
//!
//! A program opens its windows in an order of its own, so the k-th window a
//! program opens takes the place of the k-th window the last round opened,
//! when the two have the same title (the title it was opened with: a title
//! set later is the program's state, not the window's name). A window with
//! no match opens where the program asks.
//!
//! # What is kept
//!
//! - The position, where the window system can say (never on Wayland), and
//!   only while the window overlaps a monitor by [`ON_A_MONITOR`] in each
//!   direction: a position that is no longer on a monitor is dropped.
//! - The size, unless the program's own options would refuse it (a size
//!   limit it set), so a restore never makes an open fail.
//! - Maximised: the window is maximised again once it exists.
//! - Whether it had the keyboard focus: one that did not is opened without
//!   taking it, where the window system allows (Windows, macOS), so a save
//!   in the editor does not move the focus to the app.
//!
//! # The text
//!
//! One line per window: its open ordinal, flags (`p` a position, `m`
//! maximised, `f` focused), x and y in dp, width and height in dp, and the
//! title, tab-separated; the title last, with `\`, tab and line breaks
//! escaped.

use std::cell::RefCell;

use vilan_rt_gfx::host_proper as host;

/// How far, in dp each way, a window must overlap a monitor for its position
/// to be kept: enough of a title bar to take hold of.
const ON_A_MONITOR: f64 = 40.0;

/// One window's place.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    ordinal: usize,
    title: String,
    position: Option<(f64, f64)>,
    size: (f64, f64),
    maximized: bool,
    focused: bool,
}

thread_local! {
    /// The places the last round's windows had, still unclaimed.
    static REMEMBERED: RefCell<Vec<Place>> = const { RefCell::new(Vec::new()) };
    /// This program's opens so far: each window's ordinal, id and title.
    static OPENED: RefCell<Vec<(usize, u32, String)>> = const { RefCell::new(Vec::new()) };
    /// How many opens this program has asked for.
    static ORDINAL: RefCell<usize> = const { RefCell::new(0) };
}

/// `__gfx_node_restore(text)`: the places the next opens take.
pub(crate) fn remember(text: &str) {
    let places = text.lines().filter_map(parse).collect();
    REMEMBERED.with(|remembered| *remembered.borrow_mut() = places);
}

/// What an open is to do differently, taken by the open that matches it.
pub(crate) struct Restore {
    pub(crate) size: Option<(f64, f64)>,
    pub(crate) maximized: bool,
}

/// Called by `__gfx_open` before it asks the host for a window titled
/// `title` of `width` x `height` dp: answers the open's ordinal and, when a
/// remembered place matches it, applies its position and focus as open
/// options and answers the size and the maximised state to apply.
pub(crate) fn before_open(title: &str, width: f64, height: f64) -> (usize, Option<Restore>) {
    let ordinal = ORDINAL.with(|next| {
        let mut next = next.borrow_mut();
        let ordinal = *next;
        *next += 1;
        ordinal
    });
    let place = REMEMBERED.with(|remembered| {
        let mut remembered = remembered.borrow_mut();
        let at = remembered
            .iter()
            .position(|place| place.ordinal == ordinal && place.title == title)?;
        Some(remembered.remove(at))
    });
    let Some(place) = place else {
        return (ordinal, None);
    };
    if let Some((x, y)) = place.position {
        host::open_option(POSITION, x, y);
    }
    if !place.focused {
        host::open_unfocused();
    }
    // A maximised window opens at the program's size, so that leaving
    // maximised later goes back to it.
    let size = (!place.maximized
        && (place.size.0, place.size.1) != (width, height)
        && host::open_refusal(place.size.0, place.size.1).is_none())
    .then_some(place.size);
    (
        ordinal,
        Some(Restore {
            size,
            maximized: place.maximized,
        }),
    )
}

/// The open with `ordinal` made window `id`.
pub(crate) fn opened(ordinal: usize, id: u32, title: &str) {
    OPENED.with(|opened| opened.borrow_mut().push((ordinal, id, title.to_string())));
}

/// `std::gfx`'s window option index for a position (`options.rs`'s table).
const POSITION: i32 = 4;

/// `__gfx_node_places()`: the place of every window open now, as the text
/// [`remember`] reads.
pub(crate) fn describe() -> String {
    let opened = OPENED.with(|opened| opened.borrow().clone());
    let mut text = String::new();
    for (ordinal, id, title) in opened {
        if !host::window_live(id) || host::window_inner_size(id).is_none() {
            continue;
        }
        let number = |which| host::window_number(id, which);
        let size = (number(0), number(1));
        let scale = number(2);
        let position = (number(4) == 1.0).then(|| (number(5), number(6)));
        let position =
            position.filter(|&at| on_a_monitor(at, size, scale, &host::window_monitors(id)));
        let place = Place {
            ordinal,
            title,
            position,
            size,
            maximized: number(7) == 1.0,
            focused: number(3) == 1.0,
        };
        text.push_str(&line(&place));
        text.push('\n');
    }
    text
}

/// Whether a window at `position` of `size` (dp, at `scale`) overlaps one of
/// `monitors` (physical pixels) by [`ON_A_MONITOR`] each way, or by all of
/// itself where it is smaller.
fn on_a_monitor(
    position: (f64, f64),
    size: (f64, f64),
    scale: f64,
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    let (left, top) = (position.0 * scale, position.1 * scale);
    let (right, bottom) = (left + size.0 * scale, top + size.1 * scale);
    let wanted = (
        ON_A_MONITOR.min(size.0) * scale,
        ON_A_MONITOR.min(size.1) * scale,
    );
    monitors.iter().any(|&(x, y, width, height)| {
        let (x, y) = (f64::from(x), f64::from(y));
        let across = right.min(x + f64::from(width)) - left.max(x);
        let down = bottom.min(y + f64::from(height)) - top.max(y);
        across >= wanted.0 && down >= wanted.1
    })
}

fn line(place: &Place) -> String {
    let mut flags = String::new();
    if place.position.is_some() {
        flags.push('p');
    }
    if place.maximized {
        flags.push('m');
    }
    if place.focused {
        flags.push('f');
    }
    if flags.is_empty() {
        flags.push('-');
    }
    let (x, y) = place.position.unwrap_or((0.0, 0.0));
    format!(
        "{}\t{flags}\t{x}\t{y}\t{}\t{}\t{}",
        place.ordinal,
        place.size.0,
        place.size.1,
        escape(&place.title)
    )
}

fn parse(line: &str) -> Option<Place> {
    let mut fields = line.splitn(7, '\t');
    let ordinal = fields.next()?.parse().ok()?;
    let flags = fields.next()?;
    let mut number = || fields.next()?.parse::<f64>().ok().filter(|n| n.is_finite());
    let (x, y, width, height) = (number()?, number()?, number()?, number()?);
    let title = unescape(fields.next()?);
    Some(Place {
        ordinal,
        title,
        position: flags.contains('p').then_some((x, y)),
        size: (width, height),
        maximized: flags.contains('m'),
        focused: flags.contains('f'),
    })
}

fn escape(title: &str) -> String {
    let mut escaped = String::with_capacity(title.len());
    for character in title.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            character => escaped.push(character),
        }
    }
    escaped
}

fn unescape(text: &str) -> String {
    let mut title = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            title.push(character);
            continue;
        }
        match characters.next() {
            Some('t') => title.push('\t'),
            Some('n') => title.push('\n'),
            Some('r') => title.push('\r'),
            Some(other) => title.push(other),
            None => title.push('\\'),
        }
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_reads_back_as_it_was_written_odd_titles_included() {
        for place in [
            Place {
                ordinal: 0,
                title: "vilan ui counter".to_string(),
                position: Some((120.0, -40.5)),
                size: (480.0, 320.0),
                maximized: false,
                focused: true,
            },
            Place {
                ordinal: 3,
                title: "tab\there\\ and\nline".to_string(),
                position: None,
                size: (800.25, 600.0),
                maximized: true,
                focused: false,
            },
        ] {
            assert_eq!(parse(&line(&place)), Some(place));
        }
        assert_eq!(parse("not a place"), None);
        assert_eq!(parse("0\tp\tNaN\t0\t1\t1\tx"), None);
    }

    #[test]
    fn a_position_is_kept_only_on_a_monitor() {
        let monitors = [(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        let size = (400.0, 300.0);
        assert!(on_a_monitor((100.0, 100.0), size, 1.0, &monitors));
        // On the second monitor, at 1.5: physical 3000, 150.
        assert!(on_a_monitor((2000.0, 100.0), size, 1.5, &monitors));
        // Hanging off the left edge with 40 dp still on it.
        assert!(on_a_monitor((-360.0, 10.0), size, 1.0, &monitors));
        assert!(!on_a_monitor((-361.0, 10.0), size, 1.0, &monitors));
        // Where a monitor used to be.
        assert!(!on_a_monitor((5000.0, 100.0), size, 1.0, &monitors));
        assert!(!on_a_monitor((100.0, 100.0), size, 1.0, &[]));
        // A window smaller than the margin must be wholly on.
        assert!(on_a_monitor((1880.0, 0.0), (20.0, 20.0), 1.0, &monitors));
    }
}
