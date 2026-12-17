//! The exports: one per `__gfx_*` extern `vilan/std/src/gfx.vl` declares,
//! and one per `__ui_*` extern of `std::ui` (their bodies in `ui.rs`), under
//! the extern's own name, each the marshalling and one call into the host
//! proper (gfx-dev-host.md 3.3); then the few the loader uses
//! (`__gfx_node_*`).
//!
//! The values cross as a program built by the JavaScript backend holds them:
//! numbers (`f64`, and `i32` and `u32` as numbers), booleans, strings
//! (UTF-16, converted to UTF-8 at the edge), `Bytes` as a `Uint8Array`
//! (copied both ways), a list as an array, `Result` as `[0, value]` or
//! `[1, error]`, `Option` as `[0, value]` or `[1]`, a closure as a function
//! (kept by reference until the host drops it: when it is replaced, or its
//! window closes), and the five host values std declares as
//! `external struct` as externals whose finalizer drops them. No `__gfx_*`
//! extern carries a text index; `std::ui`'s text editing does, and `ui.rs`
//! says why those cross unconverted.
//!
//! The two async externs answer a promise: `__gfx_open`'s is resolved by the
//! window's answer in a later turn, `__gfx_clipboard_text`'s by the
//! clipboard's thread through the driver.

use std::cell::RefCell;

use vilan_rt_gfx::host_proper::{self as host, PathBuilder};
use vilan_rt_gfx::{Image, Path, TextLayout};

use crate::driver;
use crate::napi::{self, Arguments, Export, HostValue, Out, TypeTag, tag};
use crate::places;
use crate::ui;

impl HostValue for TextLayout {
    const NAME: &'static str = "TextLayout";
    const TAG: TypeTag = tag("vilan std::gfx TextLayout");
}

impl HostValue for Image {
    const NAME: &'static str = "Texture";
    const TAG: TypeTag = tag("vilan std::gfx Texture");
}

impl HostValue for Path {
    const NAME: &'static str = "Path";
    const TAG: TypeTag = tag("vilan std::gfx Path");
}

impl HostValue for PathBuilder {
    const NAME: &'static str = "PathBuilder";
    const TAG: TypeTag = tag("vilan std::gfx PathBuilder");
}

/// The table node's `exports` object is filled from, in `gfx.vl`'s order.
pub(crate) const EXPORTS: &[Export] = &[
    export("__gfx_open", open),
    export("__gfx_close", close),
    export("__gfx_request_redraw", request_redraw),
    export("__gfx_on_frame", on_frame),
    export("__gfx_on_event", on_event),
    export("__gfx_window_number", window_number),
    export("__gfx_open_option", open_option),
    export("__gfx_window_set", window_set),
    export("__gfx_set_title", set_title),
    export("__gfx_event_next", event_next),
    export("__gfx_event_number", event_number),
    export("__gfx_event_integer", event_integer),
    export("__gfx_event_text", event_text),
    export("__gfx_event_current", event_current),
    export("__gfx_frame_token", frame_token),
    export("__gfx_frame_number", frame_number),
    export("__gfx_rectangle", rectangle),
    export("__gfx_shadow", shadow),
    export("__gfx_text", text),
    export("__gfx_underline", underline),
    export("__gfx_texture", texture),
    export("__gfx_push_clip", push_clip),
    export("__gfx_push_transform", push_transform),
    export("__gfx_push_layer", push_layer),
    export("__gfx_pop", pop),
    export("__gfx_text_layout", text_layout),
    export("__gfx_layout_number", layout_number),
    export("__gfx_register_font", register_font),
    export("__gfx_texture_from_rgba", texture_from_rgba),
    export("__gfx_texture_size", texture_size),
    export("__gfx_path_parse", path_parse),
    export("__gfx_path_builder", path_builder),
    export("__gfx_path_segment", path_segment),
    export("__gfx_path_finish", path_finish),
    export("__gfx_path_number", path_number),
    export("__gfx_path", path),
    export("__gfx_offscreen", offscreen),
    export("__gfx_clipboard_text", clipboard_text),
    export("__gfx_set_clipboard_text", set_clipboard_text),
    export("__gfx_use_memory_clipboard", use_memory_clipboard),
    // `std::ui`'s, in `ui.vl`'s order and then its kit's (`ui.rs`).
    export("__ui_node", ui::new_node),
    export("__ui_set", ui::set),
    export("__ui_set_length", ui::set_length),
    export("__ui_style_group", ui::style_group),
    export("__ui_style_layer", ui::style_layer),
    export("__ui_style_end", ui::style_end),
    export("__ui_style_number", ui::style_number),
    export("__ui_style_color", ui::style_color),
    export("__ui_style_corners", ui::style_corners),
    export("__ui_style_border", ui::style_border),
    export("__ui_style_shadow", ui::style_shadow),
    export("__ui_style_font", ui::style_font),
    export("__ui_append_text", ui::append_text),
    export("__ui_set_run", ui::set_run),
    export("__ui_set_label", ui::set_label),
    export("__ui_set_texture", ui::set_texture),
    export("__ui_set_icon", ui::set_icon),
    export("__ui_add_child", ui::add_child),
    export("__ui_insert_before", ui::insert_before),
    export("__ui_remove", ui::remove),
    export("__ui_set_items", ui::set_items),
    export("__ui_accessibility", ui::accessibility),
    export("__ui_scroll_into_view", ui::scroll_into_view),
    export("__ui_set_focusable", ui::set_focusable),
    export("__ui_on", ui::on),
    export("__ui_stop", ui::stop),
    export("__ui_focus", ui::focus),
    export("__ui_interaction", ui::interaction),
    export("__ui_click_count", ui::click_count),
    export("__ui_release_pointer", ui::release_pointer),
    export("__ui_timer", ui::timer),
    export("__ui_cancel_timer", ui::cancel_timer),
    export("__ui_window_focused", ui::window_focused),
    export("__ui_advance_clock", ui::advance_clock),
    export("__ui_timer_count", ui::timer_count),
    export("__ui_resized", ui::resized),
    export("__ui_set_offset", ui::set_offset),
    export("__ui_offset", ui::offset),
    export("__ui_on_offset", ui::on_offset),
    export("__ui_layout", ui::layout),
    export("__ui_paint", ui::paint),
    export("__ui_mount", ui::mount),
    export("__ui_frame_number", ui::frame_number),
    export("__ui_deliver", ui::deliver),
    export("__ui_node_number", ui::node_number),
    export("__ui_outline", ui::outline),
    export("__ui_outline_number", ui::outline_number),
    export("__ui_outline_text", ui::outline_text),
    export("__ui_text_edit", ui::text_edit),
    export("__ui_text_edit_look", ui::text_edit_look),
    export("__ui_text_multiline", ui::text_multiline),
    export("__ui_text_index_at", ui::text_index_at),
    export("__ui_text_word", ui::text_word),
    export("__ui_text_step", ui::text_step),
    export("__ui_text_line_end", ui::text_line_end),
    export("__ui_text_vertical", ui::text_vertical),
    export("__ui_text_caret_number", ui::text_caret_number),
    export("__ui_text_caret_shown", ui::text_caret_shown),
    export("__ui_text_past_edge", ui::text_past_edge),
    export("__ui_removed", ui::removed),
    // The loader's (`loader.cjs`), not std's.
    export("__gfx_node_attach", node_attach),
    export("__gfx_node_fail", node_fail),
    export("__gfx_node_defer_exit", node_defer_exit),
    export("__gfx_node_teardown", node_teardown),
    export("__gfx_node_probe", node_probe),
    export("__gfx_node_stats", node_stats),
    export("__gfx_node_places", node_places),
    export("__gfx_node_restore", node_restore),
];

/// The properties beside the functions: the addon's version, which the
/// loader holds to the toolchain's.
pub(crate) const PROPERTIES: &[(&str, &str)] = &[("__gfx_node_version", env!("CARGO_PKG_VERSION"))];

const fn export(name: &'static str, body: fn(&Arguments) -> Out) -> Export {
    Export { name, body }
}

fn ok(value: Out) -> Out {
    Out::List(vec![Out::Number(0.0), value])
}

fn err(reason: String) -> Out {
    Out::List(vec![Out::Number(1.0), Out::Text(reason)])
}

fn result(answer: Result<Out, String>) -> Out {
    match answer {
        Ok(value) => ok(value),
        Err(reason) => err(reason),
    }
}

/// The colour at `first..first + 4`, as numbers.
fn colour(arguments: &Arguments, first: usize) -> [f64; 4] {
    std::array::from_fn(|index| arguments.number(first + index))
}

// ------------------------------------------------------------- windows ---

fn open(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 3);
    let title = arguments.text(0);
    let (mut width, mut height) = (arguments.number(1), arguments.number(2));
    // A restart under `vilan run --watch` puts the window back where the last
    // round's was (`places.rs`).
    let (ordinal, restore) = places::before_open(&title, width, height);
    if let Some((restored_width, restored_height)) =
        restore.as_ref().and_then(|restore| restore.size)
    {
        (width, height) = (restored_width, restored_height);
    }
    let maximize = restore.is_some_and(|restore| restore.maximized);
    let (promise, deferred) = napi::promise();
    match host::open(&title, width, height, red, green, blue, alpha) {
        Err(reason) => deferred.resolve(err(reason)),
        Ok(id) => {
            places::opened(ordinal, id, &title);
            let deferred = RefCell::new(Some(deferred));
            host::on_open(
                id,
                std::rc::Rc::new(move |answer: Result<u32, String>| {
                    if maximize && let Ok(id) = answer {
                        host::window_set(id, MAXIMIZED, 1.0, 0.0);
                    }
                    if let Some(deferred) = deferred.borrow_mut().take() {
                        deferred.resolve(result(answer.map(|id| Out::Number(f64::from(id)))));
                    }
                }),
            );
            driver::opened(id);
        }
    }
    Out::Promise(promise)
}

/// `std::gfx`'s window option index for maximised (`options.rs`'s table).
const MAXIMIZED: i32 = 11;

fn close(arguments: &Arguments) -> Out {
    host::close(arguments.unsigned(0));
    driver::changed();
    Out::Undefined
}

fn request_redraw(arguments: &Arguments) -> Out {
    host::request_redraw(arguments.unsigned(0));
    driver::changed();
    Out::Undefined
}

fn on_frame(arguments: &Arguments) -> Out {
    let id = arguments.unsigned(0);
    host::on_frame(id, driver::frame_callback(id, arguments.function(1)));
    driver::changed();
    Out::Undefined
}

fn on_event(arguments: &Arguments) -> Out {
    let function = arguments.function(1);
    host::on_event(
        arguments.unsigned(0),
        std::rc::Rc::new(move || function.call()),
    );
    Out::Undefined
}

fn window_number(arguments: &Arguments) -> Out {
    Out::Number(host::window_number(
        arguments.unsigned(0),
        arguments.integer(1),
    ))
}

fn open_option(arguments: &Arguments) -> Out {
    host::open_option(
        arguments.integer(0),
        arguments.number(1),
        arguments.number(2),
    );
    Out::Undefined
}

fn window_set(arguments: &Arguments) -> Out {
    let refusal = host::window_set(
        arguments.unsigned(0),
        arguments.integer(1),
        arguments.number(2),
        arguments.number(3),
    );
    driver::changed();
    Out::Text(refusal)
}

fn set_title(arguments: &Arguments) -> Out {
    host::set_title(arguments.unsigned(0), &arguments.text(1));
    driver::changed();
    Out::Undefined
}

// -------------------------------------------------------------- events ---

fn event_next(arguments: &Arguments) -> Out {
    Out::Number(f64::from(host::event_next(arguments.unsigned(0))))
}

fn event_number(arguments: &Arguments) -> Out {
    Out::Number(host::event_number(arguments.integer(0)))
}

fn event_integer(arguments: &Arguments) -> Out {
    Out::Number(f64::from(host::event_integer(arguments.integer(0))))
}

fn event_text(_arguments: &Arguments) -> Out {
    Out::Text(host::event_text())
}

fn event_current(_arguments: &Arguments) -> Out {
    Out::Number(f64::from(host::event_current()))
}

// -------------------------------------------------------------- frames ---

fn frame_token(_arguments: &Arguments) -> Out {
    Out::Number(f64::from(host::frame_token()))
}

fn frame_number(arguments: &Arguments) -> Out {
    Out::Number(host::frame_number(arguments.integer(0)))
}

fn rectangle(arguments: &Arguments) -> Out {
    let number = |index| arguments.number(index);
    host::rectangle(
        arguments.unsigned(0),
        number(1),
        number(2),
        number(3),
        number(4),
        number(5),
        number(6),
        number(7),
        number(8),
        arguments.integer(9),
        number(10),
        number(11),
        number(12),
        number(13),
        number(14),
        number(15),
        number(16),
        number(17),
        number(18),
        number(19),
        number(20),
        number(21),
        number(22),
        number(23),
        number(24),
        number(25),
        number(26),
        number(27),
        number(28),
        number(29),
    );
    Out::Undefined
}

fn shadow(arguments: &Arguments) -> Out {
    let number = |index| arguments.number(index);
    host::shadow(
        arguments.unsigned(0),
        number(1),
        number(2),
        number(3),
        number(4),
        number(5),
        number(6),
        number(7),
        number(8),
        number(9),
        number(10),
    );
    Out::Undefined
}

fn text(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 4);
    host::text(
        arguments.unsigned(0),
        &arguments.host::<TextLayout>(1),
        arguments.number(2),
        arguments.number(3),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

fn underline(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 5);
    host::underline(
        arguments.unsigned(0),
        arguments.number(1),
        arguments.number(2),
        arguments.number(3),
        arguments.number(4),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

fn texture(arguments: &Arguments) -> Out {
    let number = |index| arguments.number(index);
    host::texture(
        arguments.unsigned(0),
        &arguments.host::<Image>(1),
        number(2),
        number(3),
        number(4),
        number(5),
        number(6),
        number(7),
        number(8),
        number(9),
    );
    Out::Undefined
}

fn push_clip(arguments: &Arguments) -> Out {
    let number = |index| arguments.number(index);
    host::push_clip(
        arguments.unsigned(0),
        number(1),
        number(2),
        number(3),
        number(4),
        number(5),
        number(6),
        number(7),
        number(8),
    );
    Out::Undefined
}

fn push_transform(arguments: &Arguments) -> Out {
    host::push_transform(
        arguments.unsigned(0),
        arguments.number(1),
        arguments.number(2),
        arguments.number(3),
    );
    Out::Undefined
}

fn push_layer(arguments: &Arguments) -> Out {
    host::push_layer(arguments.unsigned(0), arguments.number(1));
    Out::Undefined
}

fn pop(arguments: &Arguments) -> Out {
    host::pop(arguments.unsigned(0));
    Out::Undefined
}

// ---------------------------------------------------------------- text ---

fn text_layout(arguments: &Arguments) -> Out {
    Out::host(host::text_layout(
        &arguments.text(0),
        arguments.integer(1),
        &arguments.text(2),
        arguments.number(3),
        arguments.number(4),
        arguments.number(5),
        arguments.boolean(6),
        arguments.number(7),
    ))
}

fn layout_number(arguments: &Arguments) -> Out {
    Out::Number(host::layout_number(
        &arguments.host::<TextLayout>(0),
        arguments.integer(1),
    ))
}

fn register_font(arguments: &Arguments) -> Out {
    result(
        host::register_font(arguments.bytes(0))
            .map(|families| Out::List(families.into_iter().map(Out::Text).collect())),
    )
}

// ------------------------------------------------------------ textures ---

fn texture_from_rgba(arguments: &Arguments) -> Out {
    result(
        host::texture_from_rgba(
            arguments.unsigned(0),
            arguments.unsigned(1),
            arguments.bytes(2),
        )
        .map(Out::host),
    )
}

fn texture_size(arguments: &Arguments) -> Out {
    Out::Number(f64::from(host::texture_size(
        &arguments.host::<Image>(0),
        arguments.integer(1),
    )))
}

// --------------------------------------------------------------- paths ---

fn path_parse(arguments: &Arguments) -> Out {
    result(host::path_parse(&arguments.text(0)).map(Out::host))
}

fn path_builder(_arguments: &Arguments) -> Out {
    Out::host(host::path_builder())
}

fn path_segment(arguments: &Arguments) -> Out {
    let number = |index| arguments.number(index);
    host::path_segment(
        &arguments.host::<PathBuilder>(0),
        arguments.integer(1),
        number(2),
        number(3),
        number(4),
        number(5),
        number(6),
        number(7),
        number(8),
    );
    Out::Undefined
}

fn path_finish(arguments: &Arguments) -> Out {
    Out::host(host::path_finish(&arguments.host::<PathBuilder>(0)))
}

fn path_number(arguments: &Arguments) -> Out {
    Out::Number(host::path_number(
        &arguments.host::<Path>(0),
        arguments.integer(1),
    ))
}

fn path(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 10);
    host::path(
        arguments.unsigned(0),
        &arguments.host::<Path>(1),
        arguments.number(2),
        arguments.number(3),
        arguments.number(4),
        arguments.integer(5),
        arguments.number(6),
        arguments.integer(7),
        arguments.integer(8),
        arguments.number(9),
        red,
        green,
        blue,
        alpha,
    );
    Out::Undefined
}

// ----------------------------------------------------------- offscreen ---

fn offscreen(arguments: &Arguments) -> Out {
    let [red, green, blue, alpha] = colour(arguments, 4);
    let draw = arguments.function(8);
    result(
        host::offscreen(
            arguments.number(0),
            arguments.number(1),
            arguments.number(2),
            arguments.boolean(3),
            red,
            green,
            blue,
            alpha,
            std::rc::Rc::new(move || draw.call()),
        )
        .map(Out::Bytes),
    )
}

// ----------------------------------------------------------- clipboard ---

fn clipboard_text(_arguments: &Arguments) -> Out {
    driver::read_clipboard()
}

fn set_clipboard_text(arguments: &Arguments) -> Out {
    host::clipboard::set_text(&arguments.text(0));
    Out::Undefined
}

fn use_memory_clipboard(_arguments: &Arguments) -> Out {
    host::clipboard::use_memory();
    Out::Undefined
}

// -------------------------------------------------------------- loader ---

/// `__gfx_node_attach(hooks)`: the loader's `enter`, `leave` and `exit`.
fn node_attach(arguments: &Arguments) -> Out {
    napi::attach(arguments);
    Out::Undefined
}

/// `__gfx_node_fail(error)`: node's uncaught path, captured by the loader
/// during an episode.
fn node_fail(arguments: &Arguments) -> Out {
    napi::fail_with(arguments);
    Out::Undefined
}

/// `__gfx_node_defer_exit(code)`: whether `process.exit(code)` is kept for
/// the driver (inside an episode) rather than carried out now.
fn node_defer_exit(arguments: &Arguments) -> Out {
    Out::Bool(napi::defer_exit(arguments))
}

/// `__gfx_node_teardown()`: node is exiting.
fn node_teardown(_arguments: &Arguments) -> Out {
    driver::teardown();
    Out::Undefined
}

/// `__gfx_node_probe(on)`: checks each frame's size against the window
/// system's (the tests' and the Windows kit's).
fn node_probe(arguments: &Arguments) -> Out {
    driver::set_probing(arguments.boolean(0));
    Out::Undefined
}

/// `__gfx_node_stats(id)`: `[pumps, frames checked, frames at a stale size,
/// frames window id presented]`.
fn node_stats(arguments: &Arguments) -> Out {
    driver::stats_list(arguments.unsigned(0))
}

/// `__gfx_node_places()`: the place of every open window, for the watcher
/// to hand the next round (`places.rs`).
fn node_places(_arguments: &Arguments) -> Out {
    Out::Text(places::describe())
}

/// `__gfx_node_restore(text)`: the places the last round's windows had,
/// which this program's opens take by order and title.
fn node_restore(arguments: &Arguments) -> Out {
    places::remember(&arguments.text(0));
    Out::Undefined
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::EXPORTS;

    /// The `__gfx_*` and `__ui_*` externs declared anywhere in std's source.
    fn declared_by_std() -> Vec<String> {
        fn walk(directory: &Path, names: &mut Vec<String>) {
            for entry in std::fs::read_dir(directory)
                .expect("std's source")
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, names);
                } else if path.extension().is_some_and(|extension| extension == "vl") {
                    let source = std::fs::read_to_string(&path).expect("a std module");
                    names.extend(
                        source
                            .split("[extern(\"")
                            .skip(1)
                            .filter_map(|rest| rest.split('"').next())
                            .filter(|name| name.starts_with("__gfx_") || name.starts_with("__ui_"))
                            .map(str::to_string),
                    );
                }
            }
        }
        let mut names = Vec::new();
        walk(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vilan/std/src"),
            &mut names,
        );
        names.sort_unstable();
        names
    }

    /// Every `__gfx_*` and `__ui_*` extern std declares is exported under its
    /// name, and nothing else of those prefixes is: both ways, so an extern
    /// added to std without its export, or an export left behind by an
    /// extern's removal, is red here.
    #[test]
    fn every_gfx_and_ui_extern_of_std_is_exported_and_no_other() {
        let declared = declared_by_std();
        assert!(
            declared
                .iter()
                .filter(|name| name.starts_with("__ui_"))
                .count()
                >= 60,
            "std's `__ui_*` externs were not found: {declared:?}"
        );
        let mut exported: Vec<String> = EXPORTS
            .iter()
            .map(|export| export.name)
            .filter(|name| !name.starts_with("__gfx_node_"))
            .map(str::to_string)
            .collect();
        exported.sort_unstable();
        assert_eq!(exported, declared);
    }
}
