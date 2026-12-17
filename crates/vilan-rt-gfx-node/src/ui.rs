//! The exports of `std::ui` (gfx-dev-host.md, slice S3): one per `__ui_*`
//! extern of `vilan/std/src/ui.vl` and its kit (`ui/kit/editing.vl`), under
//! the extern's own name, each the marshalling and one call into the host
//! proper's `ui` module, as `exports.rs` does for `std::gfx`. The table is
//! `exports.rs`'s, so node's `exports` object is filled from one list.
//!
//! - An element crosses as an external holding a [`Node`] (a shared handle
//!   on the tree's element). Its finalizer drops the handle and nothing
//!   else: the tree frees the element once no handle and no parent holds it,
//!   which draws nothing and calls no JavaScript, so a finalizer that runs
//!   late, or at node's exit, is harmless (rule 4).
//! - A handler, an offset handler and a timer's handler cross as functions,
//!   kept by reference while the tree holds them: the reference goes when
//!   the handler is replaced, its element is removed, or its timer is
//!   cancelled or done, as the native closure is dropped then.
//! - Text indices cross unconverted. The program counts a text's caret,
//!   selection, words and lines in UTF-16 units on both backends (`str`'s
//!   own, as `len` and `substring` count), and the tree converts them to its
//!   UTF-8 text itself (`ui/mod.rs`'s `byte_of_unit`), so the native host
//!   passes the same numbers. A string's conversion at the edge keeps its
//!   UTF-16 length (a lone surrogate becomes U+FFFD, one unit), so an index
//!   into it means the same unit on both sides.
//! - An element timer waits on the driver's alarm (`driver.rs`), which
//!   node's loop fires.

use std::rc::Rc;

use vilan_rt_gfx::Image;
use vilan_rt_gfx::host_proper::ui::{self, Node};

use crate::driver;
use crate::napi::{Arguments, HostValue, Out, TypeTag, tag};

impl HostValue for Node {
    const NAME: &'static str = "Node";
    const TAG: TypeTag = tag("vilan std::ui Node");
}

fn node(arguments: &Arguments, index: usize) -> Node {
    arguments.host::<Node>(index)
}

/// A handler: the program's function, called with no arguments.
fn handler(arguments: &Arguments, index: usize) -> Rc<dyn Fn()> {
    let function = arguments.function(index);
    Rc::new(move || function.call())
}

/// The colour at `first..first + 4`, as numbers.
fn colour(arguments: &Arguments, first: usize) -> [f64; 4] {
    std::array::from_fn(|index| arguments.number(first + index))
}

fn number(value: f64) -> Out {
    Out::Number(value)
}

fn integer(value: i32) -> Out {
    Out::Number(f64::from(value))
}

// ------------------------------------------------------------- elements ---

pub(crate) fn new_node(arguments: &Arguments) -> Out {
    Out::host(ui::node(arguments.integer(0)))
}

pub(crate) fn set(arguments: &Arguments) -> Out {
    ui::set(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.number(2),
    );
    Out::Undefined
}

pub(crate) fn set_length(arguments: &Arguments) -> Out {
    ui::set_length(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.integer(2),
        arguments.number(3),
    );
    Out::Undefined
}

// ----------------------------------------------------------------- style ---

pub(crate) fn style_group(arguments: &Arguments) -> Out {
    integer(ui::style_group(&node(arguments, 0), arguments.integer(1)))
}

pub(crate) fn style_layer(arguments: &Arguments) -> Out {
    integer(ui::style_layer(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.boolean(2),
        arguments.integer(3),
        arguments.number(4),
        arguments.number(5),
    ))
}

pub(crate) fn style_end(arguments: &Arguments) -> Out {
    ui::style_end(&node(arguments, 0));
    Out::Undefined
}

pub(crate) fn style_number(arguments: &Arguments) -> Out {
    ui::style_number(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.integer(2),
        arguments.number(3),
    );
    Out::Undefined
}

pub(crate) fn style_color(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 3);
    ui::style_color(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.integer(2),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

pub(crate) fn style_corners(arguments: &Arguments) -> Out {
    ui::style_corners(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.number(2),
        arguments.number(3),
        arguments.number(4),
        arguments.number(5),
    );
    Out::Undefined
}

pub(crate) fn style_border(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 6);
    ui::style_border(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.number(2),
        arguments.number(3),
        arguments.number(4),
        arguments.number(5),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

pub(crate) fn style_shadow(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 6);
    ui::style_shadow(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.number(2),
        arguments.number(3),
        arguments.number(4),
        arguments.number(5),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

pub(crate) fn style_font(arguments: &Arguments) -> Out {
    ui::style_font(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.integer(2),
        &arguments.text(3),
    );
    Out::Undefined
}

// ------------------------------------------------------------- contents ---

pub(crate) fn append_text(arguments: &Arguments) -> Out {
    integer(ui::append_text(&node(arguments, 0), &arguments.text(1)))
}

pub(crate) fn set_run(arguments: &Arguments) -> Out {
    ui::set_run(
        &node(arguments, 0),
        arguments.integer(1),
        &arguments.text(2),
    );
    Out::Undefined
}

pub(crate) fn set_label(arguments: &Arguments) -> Out {
    ui::set_label(&node(arguments, 0), &arguments.text(1));
    Out::Undefined
}

pub(crate) fn set_texture(arguments: &Arguments) -> Out {
    ui::set_texture(&node(arguments, 0), &arguments.host::<Image>(1));
    Out::Undefined
}

pub(crate) fn set_icon(arguments: &Arguments) -> Out {
    ui::set_icon(
        &node(arguments, 0),
        &arguments.text(1),
        arguments.number(2),
        arguments.integer(3),
        arguments.number(4),
        arguments.integer(5),
        arguments.integer(6),
        arguments.number(7),
    );
    Out::Undefined
}

// ------------------------------------------------------------------ tree ---

pub(crate) fn add_child(arguments: &Arguments) -> Out {
    ui::add_child(&node(arguments, 0), &node(arguments, 1));
    Out::Undefined
}

pub(crate) fn insert_before(arguments: &Arguments) -> Out {
    ui::insert_before(&node(arguments, 0), &node(arguments, 1));
    Out::Undefined
}

pub(crate) fn remove(arguments: &Arguments) -> Out {
    ui::remove(&node(arguments, 0));
    // Its subtree's timers went with it.
    driver::timers_changed();
    Out::Undefined
}

pub(crate) fn set_items(arguments: &Arguments) -> Out {
    ui::set_items(
        &node(arguments, 0),
        arguments.number(1),
        arguments.number(2),
    );
    Out::Undefined
}

pub(crate) fn accessibility(arguments: &Arguments) -> Out {
    Out::Text(ui::accessibility(&node(arguments, 0)))
}

pub(crate) fn scroll_into_view(arguments: &Arguments) -> Out {
    ui::scroll_into_view(&node(arguments, 0));
    Out::Undefined
}

pub(crate) fn set_focusable(arguments: &Arguments) -> Out {
    ui::set_focusable(&node(arguments, 0), arguments.boolean(1));
    Out::Undefined
}

// ---------------------------------------------------------------- events ---

pub(crate) fn on(arguments: &Arguments) -> Out {
    ui::on(
        &node(arguments, 0),
        arguments.integer(1),
        handler(arguments, 2),
    );
    Out::Undefined
}

pub(crate) fn stop(_arguments: &Arguments) -> Out {
    ui::stop();
    Out::Undefined
}

pub(crate) fn focus(arguments: &Arguments) -> Out {
    ui::focus(&node(arguments, 0));
    Out::Undefined
}

pub(crate) fn interaction(arguments: &Arguments) -> Out {
    integer(ui::interaction(&node(arguments, 0)))
}

pub(crate) fn click_count(_arguments: &Arguments) -> Out {
    integer(ui::click_count())
}

pub(crate) fn release_pointer(arguments: &Arguments) -> Out {
    ui::release_pointer(&node(arguments, 0));
    Out::Undefined
}

pub(crate) fn window_focused(arguments: &Arguments) -> Out {
    integer(ui::window_focused(&node(arguments, 0)))
}

pub(crate) fn deliver(arguments: &Arguments) -> Out {
    ui::deliver(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.number(2),
        arguments.number(3),
        arguments.number(4),
        arguments.number(5),
        arguments.number(6),
        &arguments.text(7),
    );
    Out::Undefined
}

// ---------------------------------------------------------------- timers ---

pub(crate) fn timer(arguments: &Arguments) -> Out {
    let id = ui::timer(
        &node(arguments, 0),
        arguments.number(1),
        arguments.number(2),
        handler(arguments, 3),
    );
    driver::timers_changed();
    number(id)
}

pub(crate) fn cancel_timer(arguments: &Arguments) -> Out {
    ui::cancel_timer(arguments.number(0));
    driver::timers_changed();
    Out::Undefined
}

pub(crate) fn advance_clock(arguments: &Arguments) -> Out {
    ui::advance_clock(arguments.number(0));
    driver::timers_changed();
    Out::Undefined
}

pub(crate) fn timer_count(_arguments: &Arguments) -> Out {
    integer(ui::timer_count())
}

// ---------------------------------------------------------------- scroll ---

pub(crate) fn set_offset(arguments: &Arguments) -> Out {
    ui::set_offset(
        &node(arguments, 0),
        arguments.number(1),
        arguments.number(2),
    );
    Out::Undefined
}

pub(crate) fn offset(arguments: &Arguments) -> Out {
    number(ui::offset(&node(arguments, 0), arguments.integer(1)))
}

pub(crate) fn on_offset(arguments: &Arguments) -> Out {
    ui::on_offset(&node(arguments, 0), handler(arguments, 1));
    Out::Undefined
}

// ---------------------------------------------------- layout and frames ---

pub(crate) fn resized(arguments: &Arguments) -> Out {
    number(ui::resized(arguments.integer(0)))
}

pub(crate) fn layout(arguments: &Arguments) -> Out {
    ui::layout(
        &node(arguments, 0),
        arguments.number(1),
        arguments.number(2),
        arguments.number(3),
    );
    Out::Undefined
}

pub(crate) fn paint(arguments: &Arguments) -> Out {
    ui::paint(arguments.unsigned(0), &node(arguments, 1));
    Out::Undefined
}

pub(crate) fn mount(arguments: &Arguments) -> Out {
    ui::mount(arguments.unsigned(0), &node(arguments, 1));
    driver::changed();
    Out::Undefined
}

pub(crate) fn frame_number(arguments: &Arguments) -> Out {
    number(ui::frame_number(
        arguments.unsigned(0),
        arguments.integer(1),
    ))
}

// -------------------------------------------------------------- readings ---

pub(crate) fn node_number(arguments: &Arguments) -> Out {
    number(ui::node_number(&node(arguments, 0), arguments.integer(1)))
}

pub(crate) fn outline(arguments: &Arguments) -> Out {
    integer(ui::outline(&node(arguments, 0)))
}

pub(crate) fn outline_number(arguments: &Arguments) -> Out {
    number(ui::outline_number(
        arguments.integer(0),
        arguments.integer(1),
    ))
}

pub(crate) fn outline_text(arguments: &Arguments) -> Out {
    Out::Text(ui::outline_text(arguments.integer(0), arguments.integer(1)))
}

// --------------------------------------------------------------- editing ---

pub(crate) fn text_edit(arguments: &Arguments) -> Out {
    ui::text_edit(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.integer(2),
        arguments.boolean(3),
    );
    Out::Undefined
}

pub(crate) fn text_edit_look(arguments: &Arguments) -> Out {
    let [caret_red, caret_green, caret_blue, caret_alpha] = colour(arguments, 1);
    let [red, green, blue, alpha] = colour(arguments, 6);
    ui::text_edit_look(
        &node(arguments, 0),
        caret_red,
        caret_green,
        caret_blue,
        caret_alpha,
        arguments.number(5),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

pub(crate) fn text_multiline(arguments: &Arguments) -> Out {
    ui::text_multiline(&node(arguments, 0));
    Out::Undefined
}

pub(crate) fn text_index_at(arguments: &Arguments) -> Out {
    integer(ui::text_index_at(
        &node(arguments, 0),
        arguments.number(1),
        arguments.number(2),
        arguments.integer(3),
    ))
}

pub(crate) fn text_word(arguments: &Arguments) -> Out {
    integer(ui::text_word(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.boolean(2),
    ))
}

pub(crate) fn text_step(arguments: &Arguments) -> Out {
    integer(ui::text_step(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.boolean(2),
        arguments.boolean(3),
    ))
}

pub(crate) fn text_line_end(arguments: &Arguments) -> Out {
    integer(ui::text_line_end(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.boolean(2),
    ))
}

pub(crate) fn text_vertical(arguments: &Arguments) -> Out {
    integer(ui::text_vertical(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.number(2),
        arguments.integer(3),
    ))
}

pub(crate) fn text_caret_number(arguments: &Arguments) -> Out {
    number(ui::text_caret_number(
        &node(arguments, 0),
        arguments.integer(1),
        arguments.integer(2),
    ))
}

pub(crate) fn text_caret_shown(arguments: &Arguments) -> Out {
    ui::text_caret_shown(&node(arguments, 0), arguments.boolean(1));
    Out::Undefined
}

pub(crate) fn text_past_edge(arguments: &Arguments) -> Out {
    number(ui::text_past_edge(
        &node(arguments, 0),
        arguments.number(1),
        arguments.number(2),
        arguments.boolean(3),
    ))
}

pub(crate) fn removed(arguments: &Arguments) -> Out {
    Out::Bool(ui::removed(&node(arguments, 0)))
}
