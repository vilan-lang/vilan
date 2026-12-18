# GPU graphics

`std::gfx` opens a window and draws in it with the GPU: rounded rectangles with
gradients and borders, shadows, text, underlines, textures and paths, under
clips, transforms and opacity layers. Every length is in display pixels (`dp`), frames
are drawn only when something changed, and input arrives as values. It is the
layer a native UI framework stands on (native-ui.md, part P1): a program that
draws with it directly lays out and hit-tests by hand, and one that would rather
not builds its window from [`std::ui`](ui.md)'s elements, laid out for it. The
[native guide](../guide/native.md#a-gpu-drawn-window) walks through a whole
program.

**Native when built.** A GPU window is part of a native build: `vilan run
--backend rust .`, or a plain `vilan run .` in a package whose `vilan.toml` sets
`backend = "rust"` under `[package]`. The JavaScript build refuses a program
that reaches this module, naming it; `vilan check` accepts one, because a check
is the same for both backends. For development, `vilan run --watch` and `vilan
run --inspect` run the app on the JavaScript dev host instead — node, with the
same renderer — and restart it on a save with its windows where they were (the
native guide's [dev host](../guide/native.md#while-you-work-on-it-the-dev-host)).
The dev host is for development: ship the native build, and measure frame
times there. It is a
process module, so a browser build that reaches it is refused at the platform
check. What is plain vilan — lengths, geometry, colours, the builders — runs
anywhere; the refusal is by reach, at the first call that needs the GPU or the
window system (opening a window, shaping text, a texture, a path, an offscreen
frame).

## Lengths: `Dp`

```vilan,fragment
struct Dp;                         // a length in display pixels
fun dp(value: f64): Dp             // dp(8)
impl Dp {
	fun value(self): f64
	fun min(self, other: Dp): Dp
	fun max(self, other: Dp): Dp
}
// Dp + Dp, Dp - Dp, Dp * f64, Dp / f64, ==, <, <=, >, >=
```

One dp is one logical pixel times the display's scale factor: `dp(8)` is 8
device pixels at 100% and 12 at 150%. A border or hairline under 2 dp is never
thinner than one device pixel and snaps to the pixel grid, so it stays sharp at
125% and 150%. Device pixels never appear in this module: positions, sizes and
events are dp, and the scale factor is a plain ratio. `Dp` is a type rather
than a bare number so a length cannot be mixed with a number that is not one (a
scale, an opacity, a count) without saying so; there is no `Dp * Dp`.

## Geometry, colour, paint

```vilan,fragment
struct Point { x: Dp, y: Dp }                  // Point::new(x, y)
struct Size { width: Dp, height: Dp }           // Size::new(width, height)
struct Rect { x: Dp, y: Dp, width: Dp, height: Dp }
impl Rect {
	fun new(x: Dp, y: Dp, width: Dp, height: Dp): Rect
	fun right(self): Dp
	fun bottom(self): Dp
	fun contains(self, point: Point): bool     // left and top edges in, right and bottom out
	fun inset(self, amount: Dp): Rect
	fun offset(self, dx: Dp, dy: Dp): Rect
}
struct Corners { top_left: Dp, top_right: Dp, bottom_right: Dp, bottom_left: Dp }  // Corners::all, Corners::none
struct Edges { top: Dp, right: Dp, bottom: Dp, left: Dp }                         // Edges::all
struct Transform { x: Dp, y: Dp, scale: f64 }  // Transform::translate(x, y), Transform::scale(s)

struct Color { red: f64, green: f64, blue: f64, alpha: f64 }   // sRGB, straight alpha, 0 to 1
impl Color {
	fun rgb(red: i32, green: i32, blue: i32): Color            // 0 to 255
	fun rgba(red: i32, green: i32, blue: i32, alpha: f64): Color
	fun white(): Color
	fun black(): Color
	fun transparent(): Color
	fun faded(self, factor: f64): Color
}
struct LinearGradient { start: Point, end: Point, start_color: Color, end_color: Color }
enum Fill { Solid(Color), Linear(LinearGradient) }
struct Border { widths: Edges, color: Color }  // Border::all(width, color), Border::none()
```

A gradient is interpolated in sRGB, as CSS's `linear-gradient` is, between two
points in the frame's coordinates. A transform is a translation and a UNIFORM
scale: a rounded rectangle stays a rounded rectangle and text is drawn at the
scaled size. Rotation is a later part.

## Primitives and frames

```vilan,fragment
struct Rectangle { bounds: Rect, corners: Corners, fill: Fill, border: Border }
impl Rectangle {
	fun new(bounds: Rect, color: Color): Rectangle   // square, borderless, solid
	fun radius(own self, radius: Dp): Rectangle
	fun corners(own self, corners: Corners): Rectangle
	fun fill(own self, fill: Fill): Rectangle
	fun gradient(own self, gradient: LinearGradient): Rectangle
	fun border(own self, border: Border): Rectangle   // drawn inside the bounds
}
struct Shadow { bounds: Rect, radius: Dp, blur: Dp, color: Color }
struct Underline { origin: Point, width: Dp, thickness: Dp, color: Color }

struct Frame;   // the frame being drawn, handed to a frame callback
impl Frame {
	fun size(self): Size
	fun scale_factor(self): f64
	fun rectangle(self, rectangle: Rectangle)
	fun shadow(self, shadow: Shadow)
	fun text(self, layout: TextLayout, origin: Point, color: Color)
	fun underline(self, underline: Underline)
	fun texture(self, texture: Texture, bounds: Rect, corners: Corners)
	fun push_clip(self, bounds: Rect, corners: Corners)
	fun push_transform(self, transform: Transform)
	fun push_layer(self, opacity: f64)
	fun pop(self)
}
```

Primitives are drawn in the order they are given. A later primitive that
overlaps an earlier one is drawn over it; primitives that overlap nothing are
batched together however the frame interleaves them. A shadow's offset and
spread are yours: move or grow its bounds. A layer's opacity is applied per
primitive, so two overlapping primitives inside one translucent layer show
through each other.

A frame is filled ONLY while its callback runs. Drawing into a `Frame` kept
after its callback returned fails the program, and so does a frame whose
`push_` calls are not all closed by a `pop` before the callback returns, with
the reason. A frame callback must not wait on anything: a frame is drawn now or
not at all.

## Text

```vilan,fragment
enum FontFamily { SansSerif, Serif, Monospace, Named(str) }
struct TextStyle;   // 14 dp regular sans-serif, line height 1.25
impl TextStyle {
	fun new(): TextStyle
	fun family(own self, family: FontFamily): TextStyle
	fun size(own self, size: Dp): TextStyle
	fun line_height(own self, line_height: f64): TextStyle   // a multiple of the size
	fun weight(own self, weight: i32): TextStyle             // 100 to 900; 400 regular, 700 bold
	fun italic(own self, italic: bool): TextStyle
}
struct TextLayout;  // a shaped paragraph: a host value
impl TextLayout {
	fun new(text: str, style: TextStyle): TextLayout                    // one line
	fun wrapped(text: str, style: TextStyle, max_width: Dp): TextLayout
	fun size(self): Size
	fun first_baseline(self): Dp
	fun line_count(self): usize
}
fun register_font(data: Bytes): Result<List<str>, str>   // the family names registered
```

Shaping is the costly part of text — tens of microseconds a paragraph — so a
`TextLayout` is made once, when its text or style changes, and drawn in as many
frames as show it; it is independent of the display, so a scale change does not
reshape it. Text is shaped by `parley` with the system's fonts and any you
register (Thai, Lao, Khmer and Burmese break at spaces only). A layout is a
host value: a copy is the same layout, and two are `==` only when they are one.

## Textures

```vilan,fragment
struct Texture;    // RGBA pixels the GPU draws: a host value
impl Texture {
	fun from_image(image: Image): Result<Texture, str>     // a `std::image` picture
	fun from_rgba(width: u32, height: u32, pixels: Bytes): Result<Texture, str>
	fun width(self): u32
	fun height(self): u32
}
```

A texture's pixels are copied in once; they are uploaded to the GPU on the
first frame that draws them and freed after the last copy of the texture is
gone. A texture larger than the GPU's largest texture fails the frame that
draws it.

## Paths

```vilan,fragment
struct Path;          // lines, curves and arcs in their own units: a host value
impl Path {
	fun from_svg(data: str): Result<Path, str>   // SVG path data; `Err` names the byte
	fun builder(): PathBuilder
	fun bounds(self): Rect                        // control points included, in path units
}
struct PathBuilder;   // a host value: every method answers the builder
impl PathBuilder {
	fun move_to(self, x: f64, y: f64): PathBuilder
	fun line_to(self, x: f64, y: f64): PathBuilder
	fun quad_to(self, cx: f64, cy: f64, x: f64, y: f64): PathBuilder
	fun cubic_to(self, c1x: f64, c1y: f64, c2x: f64, c2y: f64, x: f64, y: f64): PathBuilder
	fun arc_to(self, rx: f64, ry: f64, rotation: f64, large: bool, sweep: bool, x: f64, y: f64): PathBuilder
	fun close(self): PathBuilder
	fun finish(self): Path
}
enum FillRule { NonZero, EvenOdd }
enum Join { Miter, Round, Bevel }
enum Cap { Butt, Round, Square }
struct Stroke { width: f64, join: Join, cap: Cap, miter_limit: f64 }
impl Stroke {
	fun new(width: f64): Stroke   // round joins, round caps, miter limit 4
	fun join(own self, join: Join): Stroke
	fun cap(own self, cap: Cap): Stroke
	fun miter_limit(own self, miter_limit: f64): Stroke
}
enum PathPaint { Fill(FillRule), Stroke(Stroke) }
impl Frame {
	fun path(self, path: Path, at: Point, scale: f64, paint: PathPaint, color: Color)
}
```

A path is a shape in its OWN units: an icon's box (Lucide draws in 24), or dp
for a chart drawn at scale 1. `Frame::path` draws it with its origin at `at`
and `scale` dp to one path unit, so a 24-unit icon at 16 dp is `16.0 / 24.0`;
a stroke's width is in path units too and scales with the path, as SVG's does.
`Path::from_svg` reads SVG path data — every command, absolute and relative,
arcs included — and a malformed string is an `Err` naming the byte where it
stops making sense, with the data around it (`invalid path data at byte 8:
expected a number: M10 10 L>`). The builder follows SVG's rules: a segment with
no contour open starts one at the current point.

A path is drawn the way a glyph is: the renderer makes its coverage mask once,
at the size it is drawn at, keeps it in the glyph atlas beside the text, and
draws it as one tinted quad, so a path is sharp at every size and an icon drawn
every frame costs about what a letter does. Two paths made from the same data
share their masks; a stroked path makes its outline once per stroke style. Its
origin snaps to a whole device pixel, so a path that moves moves by whole
pixels. Paint is one solid colour; dashes, gradients on paths and clipping to a
path are not here (a path is clipped by the clip in force, like everything).
A miter join sharper than 90 degrees is bevelled whatever the miter limit; round
and bevel joins, an icon set's, are exact. A path is a host value: a copy is the
same path, and two are `==` only when they are one.

```vilan,native
import std::gfx::{ Cap, Color, FillRule, Frame, Offscreen, Path, PathPaint, Point, Stroke, dp };
import std::io::print;

fun main() {
	// Lucide's check, stroked; a triangle from the builder, filled.
	let check = match Path::from_svg("M20 6 9 17l-5-5") {
		Ok(let path) => path,
		Err(let reason) => {
			print(reason);
			ret;
		},
	};
	let triangle = Path::builder().move_to(0.0, 10.0).line_to(5.0, 0.0).line_to(10.0, 10.0).close().finish();
	let drawn = Offscreen::new(dp(64), dp(32)).render(|frame: Frame| {
		frame.path(check, Point::new(dp(4), dp(4)), 1.0, PathPaint::Stroke(Stroke::new(2.0).cap(Cap::Butt)), Color::rgb(30, 130, 60));
		frame.path(triangle, Point::new(dp(36), dp(6)), 2.0, PathPaint::Fill(FillRule::NonZero), Color::black());
	});
	match drawn {
		Ok(let image) => print(i"{image.width()} x {image.height()}"),
		Err(let reason) => print(i"no frame: {reason}"),
	}
	match Path::from_svg("M10 10 L") {
		Ok(let path) => print(path.bounds().width.value()),
		Err(let reason) => print(reason),
	}
}
main();
```

## Windows

```vilan,fragment
struct Window;         // an open window: a handle
struct WindowBuilder;  // what `open` makes
impl Window {
	fun builder(): WindowBuilder                  // untitled, 800 x 600 dp, on white
	fun on_frame(self, draw: |Frame| void)        // and asks for a frame
	fun on_event(self, handle: |Event| void)
	fun request_redraw(self)
	fun close(self)                               // closing the last one stops the program
	fun size(self): Size                          // 0 x 0 once closed
	fun scale_factor(self): f64
	fun focused(self): bool                       // has the system's keyboard focus
	// and the window's options: see "Window options" below
}
impl WindowBuilder {
	fun title(own self, title: str): WindowBuilder
	fun size(own self, width: Dp, height: Dp): WindowBuilder
	fun background(own self, color: Color): WindowBuilder   // every frame starts from it
	fun open(self): Result<Window, str>                     // async
	// and the window's options: see "Window options" below
}
```

`open` answers once the window exists, and a frame for it follows. It is
`async`, because the window is made by the window system's loop between the
program's turns; an `Err` says why there is none: no window system (a machine
with no display), no GPU the renderer can use, a side under 1 dp.

**Frames are drawn on demand.** A frame is drawn when the window opens, resizes
or changes scale, when the system shows a part of it again, and when the program
asks with `request_redraw` (any number of requests before the frame are one
frame). Nothing draws on a timer: a program that changes what it shows asks, and
an idle window costs no CPU and no GPU time.

## Window options

A window may open without a title bar and border, unresizable, between a
smallest and a largest size, at a place or centred, out of the taskbar; and an
open window can change those, move, be renamed, minimised and maximised, and be
moved or resized by the person's pointer where the program says.

```vilan,fragment
enum WindowEdge { Top, Bottom, Left, Right, TopLeft, TopRight, BottomLeft, BottomRight }
impl WindowBuilder {
	fun decorations(own self, decorations: bool): WindowBuilder   // false: no title bar, no border
	fun resizable(own self, resizable: bool): WindowBuilder
	fun min_size(own self, width: Dp, height: Dp): WindowBuilder
	fun max_size(own self, width: Dp, height: Dp): WindowBuilder
	fun position(own self, x: Dp, y: Dp): WindowBuilder           // the later of these two wins
	fun centered(own self): WindowBuilder
	fun skip_taskbar(own self, skip: bool): WindowBuilder
	fun shadow(own self, shadow: bool): WindowBuilder             // an undecorated window's
}
impl Window {
	fun set_decorations(self, decorations: bool)
	fun set_resizable(self, resizable: bool)
	fun set_min_size(self, width: Dp, height: Dp): Result<void, str>
	fun set_max_size(self, width: Dp, height: Dp): Result<void, str>
	fun clear_min_size(self)
	fun clear_max_size(self)
	fun set_position(self, x: Dp, y: Dp): Result<void, str>
	fun position(self): Option<Point>       // None where the platform cannot say
	fun set_title(self, title: str)
	fun minimize(self)
	fun maximize(self)                      // a maximised window stays so
	fun set_maximized(self, maximized: bool)
	fun maximized(self): bool
	fun start_drag(self)                    // from a pointer press
	fun start_resize(self, edge: WindowEdge)
}
```

**Lengths and places are dp.** A position is the window's outer top-left
corner (its frame's, when it has one) in the virtual desktop's coordinates —
the primary monitor's top-left corner is 0, 0, and a monitor to its left is at
negative x — converted at the window's scale factor.

**An impossible request is an `Err`**, from `open` as for a size under 1 dp, and
from `set_min_size`, `set_max_size` and `set_position` on an open window: a
smallest or largest side under 1 dp or not finite, a smallest size larger than
the largest, a window size outside the two (at `open`), a coordinate that is not
a finite number. A request to a closed window does nothing, as every other call
on one does.

**An option the platform does not have is ignored**, and nothing asks which it
has: a program written for one desktop opens on the others.

| Option | Windows | macOS | X11 | Wayland |
|---|---|---|---|---|
| `decorations`, `set_decorations` | applies | applies | applies (a hint to the window manager) | applies |
| `resizable`, `set_resizable` | applies | applies | applies (a hint; Xfwm ignores it) | applies |
| `min_size`, `max_size` and their setters | applies | applies | applies (a hint) | applies |
| `position`, `set_position`, `centered` | applies | applies (`position` places the inside's corner, the title bar above it) | applies | ignored |
| `position()` | reads | reads | reads | `None` |
| `skip_taskbar` | applies | ignored (the Dock's entry is the application's) | ignored | ignored |
| `shadow` | applies (off unless asked; a 1 px line along the top) | applies (on unless asked) | ignored | ignored |
| `set_title` | applies | applies | applies | applies |
| `minimize` | applies | applies | applies (a request to the window manager) | applies; cannot be undone from the program |
| `maximize`, `set_maximized`, `maximized()` | applies | applies | applies (a request to the window manager) | applies |
| `start_drag` | applies | applies | applies (a request to the window manager) | applies |
| `start_resize` | applies | ignored | applies (a request to the window manager) | applies |

While a window is not resizable its size limits are kept, and apply again when
it is made resizable. Windows and macOS grow or shrink a window outside a new
limit at once; on X11 a limit is a hint the window manager holds the next
resize to.

**An undecorated window is moved and resized where the program says.** The
person can no longer grab a title bar or a border, so the program calls
`start_drag` (or `start_resize` with an edge) from a pointer PRESS — while the
button is held, the window system then follows the pointer until it is
released. Called with no press held it does nothing, and a refusal from the
window system is ignored. A `std::ui` element's `on_press` handler reaches the
window the way any callback does, by capturing it:

```vilan,native
import std::gfx::{ Color, Window, dp };
import std::io::print;
import std::ui::{ Align, column, mount, row, style, text };

fun main() {
	let window = match Window::builder()
		.title("Notes")
		.size(dp(360), dp(240))
		.decorations(false)
		.min_size(dp(240), dp(160))
		.centered()
		.open() {
		Ok(let window) => window,
		Err(let reason) => {
			print(i"no window: {reason}");
			ret;
		},
	};
	// A title bar of the app's own: pressed, it moves the window.
	let bar = row()
		.height(dp(32))
		.padding_x(dp(12))
		.align(Align::Center)
		.style(style().background(Color::rgb(40, 44, 52)).text_color(Color::white()))
		.child(text().child("Notes"))
		.on_press(|| window.start_drag());
	mount(window, column().child(bar).child(text().child("Drag the bar to move me.")));
}
main();
```

Not here yet: fullscreen, always on top, the window's icon, a list of the
monitors, Windows 11's border colour and corner style, a transparent window,
and a typed drag region or title-bar element in `std::ui`.

## Events

```vilan,fragment
enum Event {
	PointerMoved(Point),
	PointerPressed(Pointer),
	PointerReleased(Pointer),
	PointerLeft,
	Scrolled(Scroll),
	KeyPressed(KeyPress),
	KeyReleased(KeyPress),
	TextInput(str),
	Resized(Size),
	ScaleChanged(f64),
	CloseRequested,
	FocusChanged(bool),
}
struct Pointer { position: Point, button: Button, modifiers: Modifiers }
enum Button { Left, Right, Middle, Back, Forward, Other(i32) }
struct Modifiers { shift: bool, control: bool, alt: bool, meta: bool }
struct Scroll { position: Point, x: Dp, y: Dp, modifiers: Modifiers }
struct KeyPress { key: KeyName, repeat: bool, modifiers: Modifiers }
enum KeyName {
	Char(str), Enter, Tab, Backspace, Delete, Insert, Escape,
	Up, Down, Left, Right, Home, End, PageUp, PageDown, F(i32), Other(str),
}
fun current_event(): Option<Event>   // the event being delivered now
```

Events arrive in order, through the window's event callback; a window with no
event callback drops them. Pointer motion between two of the program's turns
arrives as one move, to where the pointer is. A key that types a character is
`Char` with the character, shift applied (`" "` for the space bar), and is
followed by a `TextInput` with what it typed; the modifiers stay on the press,
never folded into the key. `KeyName`'s names follow `std::process::Key`'s where
they are the same key; a key with no name here (Shift alone, Caps Lock, a media key) is
`Other` with the web's name for it. A mouse wheel's notches arrive at 32 dp per
line, and positive `x` and `y` mean the content should move right and down.

`Resized` is followed in the same turn by a frame at the new size, so a window
being dragged larger redraws in step with the drag.

`FocusChanged(true)` says the window now has the system's keyboard focus (keys
come to it), `FocusChanged(false)` that another window took it; `Window::focused`
reads it at any time, and is `false` until the system first says so. A program
that animates only for the person typing — a blinking caret — stops while it is
`false`.

`current_event()` answers the event being delivered right now: inside the
event callback, the one it was handed; inside a [`std::ui`](ui.md#events)
element's handler, the window event that reached the element (which is how
`on_scroll` and `on_key` read theirs); `None` anywhere else. A window with a
`std::ui` tree mounted routes each event into the tree first, then hands it to
its own event callback, if it has one.

## The clipboard

```vilan,fragment
fun clipboard_text(): Option<str>        // async; None: no text, no clipboard, or no answer
fun set_clipboard_text(text: str)        // returns at once
fun use_memory_clipboard()               // a test's: one in the program's memory
```

The system clipboard's text, read and written. `clipboard_text` is `async`: on
X11 the text belongs to whichever program copied it, and reading it is a
question to that program, so the answer reaches yours in a later turn and the
window never stops for it. It is `None` when the clipboard holds no text (an
image, say), when there is no clipboard to reach (no display: a `--check` run, a
CI machine), and when the program holding the text does not answer within four
seconds. `set_clipboard_text` hands the text over and returns; where there is no
clipboard it does nothing. Reads and writes keep their order, so a read after a
write answers what was written, unless another program copied something since.

On X11 — and on Wayland, where the clipboard is reached through XWayland — the
text a program copied is served BY that program, for as long as it runs; when it
ends, the desktop's clipboard manager (if one runs) is offered the text, so a copy
can outlive it. Windows and macOS keep the text themselves. Text only: no images,
no rich text. Cut, copy and paste in `std::ui::kit`'s inputs are built on these
two functions.

A program that tests its own copy and paste with no display (a `--check`
listing), where the system's clipboard answers `None`, calls
`use_memory_clipboard()` first: from then on its clipboard is an empty one held
in its own memory, behind the same thread and the same asynchronous read, and the
system's is never touched.

```vilan,native
import std::gfx::{ clipboard_text, set_clipboard_text };
import std::io::print;

fun main() {
	set_clipboard_text("copied from vilan");
	match clipboard_text() {
		Some(let text) => print(i"the clipboard holds: {text}"),
		None => print("no clipboard here"),
	}
}
main();
```

## How a GPU program ends

Closing the **last** window — by hand, or with `Window::close` — stops the
program the way SIGTERM stops a native server: servers stop accepting and drain,
the event loop ends, `main` returns, and the process exits with code 0. The
close button's request is delivered as `Event::CloseRequested` first, and the
window closes after that turn. SIGTERM does the same with a window still open. A
failure in a frame or event callback is the program's failure: it ends with
exit code 1 and the failure's message, as a failure in `main` does.

```vilan,native
import std::gfx::{ Color, Event, Frame, Point, Rect, Rectangle, TextLayout, TextStyle, Window, dp };
import std::io::print;

fun main() {
	let window = match Window::builder().title("Hello").size(dp(320), dp(160)).open() {
		Ok(let window) => window,
		Err(let reason) => {
			print(i"no window: {reason}");
			ret;
		},
	};
	let greeting = TextLayout::new("Hello from the GPU", TextStyle::new().size(dp(20)));
	window.on_frame(|frame: Frame| {
		frame.rectangle(Rectangle::new(Rect::new(dp(16), dp(16), dp(288), dp(128)), Color::rgb(45, 95, 230))
			.radius(dp(12)));
		frame.text(greeting, Point::new(dp(32), dp(64)), Color::white());
	});
	window.on_event(|event: Event| {
		match event {
			Event::CloseRequested => print("bye"),
			_ => {},
		}
	});
}
main();
```

## Offscreen

```vilan,fragment
struct Offscreen;
impl Offscreen {
	fun new(width: Dp, height: Dp): Offscreen     // scale 1, on white, any adapter
	fun scale_factor(own self, scale_factor: f64): Offscreen
	fun background(own self, color: Color): Offscreen
	fun software(own self, software: bool): Offscreen   // a software adapter only
	fun render(self, draw: |Frame| void): Result<Image, str>
}
```

`render` draws one frame into a picture instead of a window: for a test that
holds a scene to a golden image, and for drawing with no screen (a thumbnail, a
server that draws). It needs a GPU adapter but no window system, and answers a
`std::image` picture of `round(width * scale_factor)` x `round(height *
scale_factor)` pixels, which `encode` turns into a PNG. It is synchronous: it
waits for the GPU, and the first call also makes the device (a tenth of a second
and more). `software(true)` asks for Mesa's software Vulkan or GL only, whose
output is the same on every machine that has one — what a golden image needs,
together with a font registered from a file rather than the system's.

```vilan,native
import std::gfx::{ Color, Frame, Offscreen, Rect, Rectangle, dp };
import std::image::Format;
import std::io::print;

fun main() {
	let drawn = Offscreen::new(dp(64), dp(64)).scale_factor(2.0).render(|frame: Frame| {
		frame.rectangle(Rectangle::new(Rect::new(dp(8), dp(8), dp(48), dp(48)), Color::rgb(255, 120, 0)).radius(dp(24)));
	});
	match drawn {
		Ok(let image) => match image.encode(Format::Png, 100) {
			Ok(let png) => print(i"{image.width()} x {image.height()}, {png.len()} bytes of PNG"),
			Err(let reason) => print(reason),
		},
		Err(let reason) => print(i"no frame: {reason}"),
	}
}
main();
```

## Diagnostics

Three environment variables, read by the native host and never by the program,
change nothing a program can observe. `VILAN_GFX_REPORT=1` prints a report to
stderr: when a window opens, the GPU adapter it runs on (name, vendor, device
type, backend, driver), the surface's format and present mode, and the window's
size, scale factor and monitor; a line for each scale-factor change, each
surface the window system declared outdated or lost, and each resize (at most
four a second); and when the program ends, the frames presented and the count,
median, 95th percentile and maximum of each part of a frame in microseconds
(layout, paint, the frame callback, encode, submit, waiting for the surface,
present, and the interval between frames that were asked for back to back).
`WGPU_BACKEND` picks the graphics API (`vulkan`, `dx12`, `metal` or `gl`) instead
of the system's default, which on Windows is DirectX 12, and `WGPU_DEBUG=1` names every GPU object for a frame
debugger.

```sh
VILAN_GFX_REPORT=1 vilan run --backend rust .
```

## Not here yet

Icons as `std::ui` elements (gfx-path.md), more than one window, rotation, text
editing beyond typed text, input methods, and publishing accessibility to the
system are later parts of native-ui.md. The user's text-scale setting is not read yet: text and spacing
are drawn at the display's scale factor alone. A program that reaches both
`std::window` and `std::gfx` is refused by name — each needs the main thread for
its own window system's loop — and so is one whose `main` answers an exit code,
under which no window loop would run.
