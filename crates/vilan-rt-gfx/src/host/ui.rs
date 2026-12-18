//! The native program's side of `std::ui` (native-ui.md P2 to P5): the
//! `__ui_*` externs `vilan/std/src/ui.vl` binds, at the paths the Rust
//! backend writes, over the host proper's [`crate::host_proper::ui`] (where
//! the element tree, its codes and its events are documented). Only the
//! functions whose signature names a runtime value (a `Str`) are written
//! here; the rest are the host proper's own. Element timers wait on the
//! executor's timers: [`timer`] gives the host proper that alarm.

pub use crate::host_proper::ui::{
    Node, add_child, click_count, focus, frame_number, insert_before, interaction, layout, mount,
    node, node_number, offset, on, on_offset, outline, outline_number, paint, release_pointer,
    remove, removed, resized, scroll_into_view, set, set_focusable, set_items, set_length,
    set_offset, set_texture, stop, style_border, style_color, style_corners, style_end,
    style_group, style_layer, style_number, style_shadow, text_caret_number, text_caret_shown,
    text_edit, text_edit_look, text_index_at, text_line_end, text_multiline, text_past_edge,
    text_step, text_vertical, text_word, timer_count, window_focused,
};

use std::cell::Cell;
use std::rc::Rc;

use vilan_rt::executor::{spawn, timer as executor_timer};
use vilan_rt::{Js, Json, Str, panic_with, str_new};

use crate::host_proper::{self, Alarms, ui as proper};

/// `__ui_style_font(node, layer, family, name)`.
pub fn style_font(node: &Node, layer: i32, family: i32, name: &Str) {
    proper::style_font(node, layer, family, name);
}

/// `__ui_append_text(node, run)`.
pub fn append_text(node: &Node, run: &Str) -> i32 {
    proper::append_text(node, run)
}

/// `__ui_set_run(node, index, run)`.
pub fn set_run(node: &Node, index: i32, run: &Str) {
    proper::set_run(node, index, run);
}

/// `__ui_set_label(node, label)`.
pub fn set_label(node: &Node, label: &Str) {
    proper::set_label(node, label);
}

/// `__ui_set_icon(node, data, view_box, paint, rule_or_width, join, cap,
/// miter_limit)`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn set_icon(
    node: &Node,
    data: &Str,
    view_box: f64,
    paint: i32,
    rule_or_width: f64,
    join: i32,
    cap: i32,
    miter_limit: f64,
) {
    proper::set_icon(
        node,
        data,
        view_box,
        paint,
        rule_or_width,
        join,
        cap,
        miter_limit,
    );
}

/// `__ui_deliver(root, kind, a, b, c, d, e, text)`.
#[allow(
    clippy::too_many_arguments,
    reason = "an extern's arguments are the vilan call's, one scalar each"
)]
pub fn deliver(root: &Node, kind: i32, a: f64, b: f64, c: f64, d: f64, e: f64, text: &Str) {
    proper::deliver(root, kind, a, b, c, d, e, text);
}

/// `__ui_outline_text(index, which)`.
pub fn outline_text(index: i32, which: i32) -> Str {
    str_new(&proper::outline_text(index, which))
}

/// `__ui_accessibility(node)`.
pub fn accessibility(node: &Node) -> Str {
    str_new(&proper::accessibility(node))
}

// ---------------------------------------------------------------- timers ---

/// The alarm element timers wait on, natively: ONE timer of the executor's
/// and the task that waits on it, as a `std::time::Timer` would (the host
/// proper's `ui/timers.rs` has the rules). Cancelled, its task ends with
/// `false` and fires nothing.
struct ExecutorAlarms;

impl Alarms for ExecutorAlarms {
    fn arm(&self, milliseconds: i32, fire: Box<dyn FnOnce()>) -> Box<dyn FnOnce()> {
        let handle = executor_timer(milliseconds);
        let waited = handle.clone();
        spawn(
            async move {
                if waited.wait(None).await {
                    fire();
                }
            },
            "std::ui timer",
        );
        Box::new(move || handle.cancel())
    }
}

thread_local! {
    /// [`ExecutorAlarms`] was given to the host proper on this thread.
    static ALARMS_GIVEN: Cell<bool> = const { Cell::new(false) };
}

/// Gives the host proper the executor's alarm, once per thread, before any
/// timer function runs: every way a program reaches a timer is one of the
/// three below.
fn give_alarms() {
    if !ALARMS_GIVEN.with(|given| given.replace(true)) {
        host_proper::set_alarms(Rc::new(ExecutorAlarms));
    }
}

/// `__ui_timer(node, delay, period, handler)`.
pub fn timer(node: &Node, delay: f64, period: f64, handler: Rc<dyn Fn()>) -> f64 {
    give_alarms();
    proper::timer(node, delay, period, handler)
}

/// `__ui_cancel_timer(id)`.
pub fn cancel_timer(id: f64) {
    give_alarms();
    proper::cancel_timer(id);
}

/// `__ui_advance_clock(milliseconds)`.
pub fn advance_clock(by: f64) {
    give_alarms();
    proper::advance_clock(by);
}

// ------------------------------------------------------- the host value ---

impl Js for Node {
    fn js(&self) -> String {
        panic_with(
            "printing an element is a host object's own inspection, which has no text form \
             (print its `bounds()` or its `outline()`)",
        )
    }
}

impl Json for Node {
    fn json(&self) -> String {
        panic_with("an element is a host object, which has no JSON form")
    }
}

#[cfg(test)]
mod timers {
    mod tests;
}
