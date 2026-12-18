//! `vilan-rt-gfx`: the GPU graphics layer of native vilan programs, the Rust
//! half of `std::gfx` (native-ui.md, part P1; its section 9 is RULED).
//!
//! A program builds a [`Scene`] of primitives in display pixels (dp) and draws
//! it into a window ([`WindowRenderer`]) or a texture it can read back
//! ([`OffscreenRenderer`]). The primitives are the set a user interface is
//! made of (native-ui.md 3.1):
//!
//! | Primitive | Here |
//! |---|---|
//! | Rectangle | [`Rectangle`]: per-corner radius, solid or linear-gradient [`Fill`], per-side [`Border`] |
//! | Shadow | [`Shadow`]: a blurred rounded rectangle, analytic, no offscreen pass |
//! | Text run | [`TextLayout`] from a [`TextSystem`], drawn with [`SceneBuilder::text`] |
//! | Underline | [`Underline`] |
//! | Image | [`Image`] (RGBA pixels), drawn with a rounded clip |
//! | Path | [`Path`] (SVG path data or a [`PathBuilder`]), filled or stroked ([`PathPaint`]) in one colour by [`SceneBuilder::path`]: a coverage mask from the glyph atlas (gfx-path.md) |
//! | Clip | [`SceneBuilder::push_clip`]: a rectangle with corner radii |
//! | Transform | [`SceneBuilder::push_transform`]: translate and uniform scale |
//! | Layer | [`SceneBuilder::push_layer`]: opacity |
//!
//! A vilan program reaches this crate through `std::gfx`
//! (`vilan/std/src/gfx.vl`): [`host_proper`] is the host that runs the
//! program inside the window system's loop on the main thread (native-ui.md
//! R8) and the functions behind `std::gfx` and `std::ui`, whoever the program
//! is; `host` (the cargo feature `native`, on by default) is the native
//! program's side of the seam over it, at the paths the Rust backend emits
//! (gfx-dev-host.md S1, where the contract between the two is in
//! [`host_proper`]'s documentation). The surface maps onto this API as
//! described below.
//!
//! # How a frame is drawn
//!
//! Every primitive is ONE instanced quad, its shape computed in the fragment
//! shader from a signed distance (rounded corners, borders, the clip's
//! corners, antialiasing) or sampled from a texture (glyphs, images). A frame
//! is two pipelines and as few draw calls as paint order allows:
//!
//! - **Units** ([`Units`], `units.rs`): dp times the display's scale factor
//!   (and, for everything but line widths, the user's text scale), snapped to
//!   the device pixel grid; a border under 2 dp is one device pixel at 150%
//!   (R16), and never thinner than one.
//! - **Paint order** (R14, `order.rs`): each primitive's order is one more
//!   than the highest order of the earlier primitives it overlaps. Batches
//!   then merge by order and kind, so a later rectangle over earlier text
//!   draws after it, while primitives that overlap nothing of another kind
//!   share one draw call however the scene interleaves them.
//! - **Text** (R3, R15, `text/`): shaped once in dp by `parley` behind a small
//!   internal interface, rasterised by `swash` into a glyph atlas with
//!   single-channel pages for monochrome glyphs and RGBA pages for colour
//!   glyphs, packed with a shelf allocator that frees, evicted least recently
//!   used first, with no CPU copy kept. Quarter-pixel subpixel positioning;
//!   no LCD subpixel text.
//! - **On demand**: a frame is drawn when the caller asks for one. Nothing
//!   draws on a timer.
//!
//! # Retained scenes, and repainting one element
//!
//! The framework above (`std::ui`, native-ui.md 4.4) keeps a retained element
//! tree whose properties are bound to signals; a signal write marks ONE
//! element for repaint. Three properties of this API are what make that cheap:
//!
//! 1. **A [`Scene`] is an immutable, shared value, and scenes nest.** An
//!    element paints into a scene of its own, in its own coordinates; its
//!    parent appends that scene ([`SceneBuilder::scene`]) under the
//!    transform, clip and opacity that place it. Repainting one element is
//!    rebuilding that one element's scene and the (short) chain of parent
//!    scenes that hold it; every sibling's scene is appended again as the
//!    same shared value, copying nothing. [`Scene::same_as`] tells a cache
//!    that a scene is unchanged.
//! 2. **A [`TextLayout`] is shaped once and independent of the display.**
//!    Positions are fractional dp; the renderer places glyphs on the device
//!    grid each frame. A repaint that only changes a colour, a scale-factor
//!    change, or a scroll (a transform) reshapes nothing.
//! 3. **Nothing in a scene points into the atlas.** Glyphs are resolved by key
//!    every frame, so a retained scene stays valid however the atlas evicts.
//!
//! What a frame still costs is linear in the primitives it draws: the
//! encoder walks every retained scene, scales and snaps each primitive and
//! runs the overlap test. Measured at P1 (`examples/measure.rs`, release, one
//! core of a loaded machine): building a 1,000-primitive scene takes about
//! 13 us and encoding, uploading and submitting it about 225 us, under a
//! quarter of a microsecond per primitive (with a software driver's submit
//! included). The next step, when a
//! measurement asks for it, caches each nested scene's ENCODED instances keyed
//! by the scene's identity and the transform and units it was drawn at, and
//! re-encodes only scenes that changed; the API above already carries what
//! that cache needs (identity, immutability, no atlas positions). A layer that
//! scrolls is the natural unit for it, which is why native-ui.md 3.1 calls a
//! layer "the unit of caching for scrolling".
//!
//! # How `std::gfx` maps onto it
//!
//! A frame callback fills a [`SceneBuilder`] the host holds for the frame;
//! the vilan `Frame` it is handed is that frame's token, and each primitive
//! crosses as the numbers it is made of (one call into [`host_proper`] per
//! primitive, nothing allocated per primitive), `push_*`/`pop` as plain calls.
//! Misuse is one error at [`SceneBuilder::finish`], raised as the program's
//! failure, not a check per call. A shaped [`TextLayout`], an [`Image`]
//! (`std::gfx`'s `Texture`), a [`Path`] and a path builder are host values
//! the program holds; a path is drawn by one call of numbers. A vilan
//! program compiled to Rust calls this crate directly: no interpreter, no
//! foreign-function boundary on the hot path.
//!
//! # Environment
//!
//! Read at run time, never by the program, and changing nothing it can
//! observe:
//!
//! - `WGPU_BACKEND` (wgpu's own: `vulkan`, `dx12`, `metal`, `gl`, or a comma
//!   list): the graphics APIs the instance is made with, in place of every
//!   backend this crate is built with ([`GpuContext`], `window.rs`).
//! - `WGPU_DEBUG=1`: the instance's `DEBUG` flag, off otherwise; see
//!   `gpu.rs` for why (a crash in the Vulkan loader).
//! - `VILAN_GFX_REPORT=1` (F187): the host's report on stderr — the adapter,
//!   surface and window when a window opens, changes of scale and surface
//!   while it runs, and frame counts and per-part frame times when the
//!   program ends. See `host/report.rs`.
//!
//! # Known limits of the first version
//!
//! - A layer's opacity is applied per primitive (as GPUI does): overlapping
//!   primitives inside one translucent layer show through each other. Group
//!   opacity needs an offscreen pass per layer.
//! - Two rounded clips that cross near a corner are approximated
//!   (`encode.rs`, `clip_within`); a clip inside another, the case scrolling
//!   makes, is exact.
//! - Glyph coverage is blended in linear light with no gamma or contrast
//!   adjustment, so dark text on a light background reads slightly lighter
//!   than a platform's own rendering. A path's mask blends the same way, so
//!   a thin dark stroke (a 16 dp icon's 1.33 px line) reads lighter than a
//!   browser draws it.
//! - Paths (`path/`): solid colour only, no clip to a path, no dashes, no
//!   rotation (gfx-path.md R5, R6). `zeno` 0.3.3's stroker bevels every
//!   MITER join sharper than 90 degrees whatever the miter limit (SVG mitres
//!   such a corner when its miter fits the limit); round and bevel joins,
//!   an icon set's, are unaffected.

mod atlas;
mod color;
#[cfg(windows)]
mod composition;
mod encode;
mod geometry;
mod gpu;
#[cfg(feature = "native")]
pub mod host;
pub mod host_proper;
mod offscreen;
mod order;
mod path;
mod renderer;
mod scene;
mod text;
pub mod ui;
mod units;
mod window;

pub use atlas::{AtlasLimits, AtlasStats};
pub use color::{Color, Fill, LinearGradient};
pub use geometry::{Corners, Edges, Point, Rect, Size, Transform};
pub use gpu::{AdapterPreference, AdapterSummary, GpuContext};
pub use offscreen::OffscreenRenderer;
pub use path::{Cap, FillRule, Join, Path, PathBuilder, PathError, PathPaint, Stroke};
pub use renderer::FrameStats;
pub use scene::{Border, Image, Rectangle, Scene, SceneBuilder, SceneError, Shadow, Underline};
pub use text::{FontFamily, SUBPIXEL_BINS, TextLayout, TextStyle, TextSystem};
pub use units::Units;
/// The GPU layer, re-exported so a caller (a second host, gfx-dev-host.md)
/// names the same `wgpu` this crate was built against.
pub use wgpu;
pub use window::{FrameOutcome, WindowRenderer};
/// The window layer, re-exported so a caller names the same `winit` this
/// crate was built against.
pub use winit;

/// Why a graphics operation failed.
#[derive(Clone, Debug, PartialEq)]
pub enum GfxError {
    /// No GPU adapter (or no software one, when that was asked for).
    NoAdapter,
    /// The adapter refused to make a device.
    Device(String),
    /// The window's surface could not be made or used.
    Surface(String),
    /// A scale factor or text scale that is not a finite, positive number.
    InvalidUnits { scale_factor: f32, text_scale: f32 },
    /// An offscreen target with a zero side, or larger than the device allows.
    InvalidTargetSize {
        width: u32,
        height: u32,
        maximum_side: u32,
    },
    /// Pixels that are not `width * height * 4` bytes, or a zero side.
    InvalidImage {
        width: u32,
        height: u32,
        bytes: usize,
    },
    /// An image larger than the device's largest texture.
    ImageTooLarge {
        width: u32,
        height: u32,
        maximum_side: u32,
    },
    /// Font data holding no face the text engine can read.
    UnreadableFont,
    /// Reading an offscreen target back failed.
    Readback(String),
}

impl std::fmt::Display for GfxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GfxError::NoAdapter => write!(formatter, "no GPU adapter is available"),
            GfxError::Device(reason) => write!(formatter, "the GPU refused a device: {reason}"),
            GfxError::Surface(reason) => write!(formatter, "the window's surface failed: {reason}"),
            GfxError::InvalidUnits {
                scale_factor,
                text_scale,
            } => write!(
                formatter,
                "a scale factor and a text scale must be finite and positive; got {scale_factor} and {text_scale}"
            ),
            GfxError::InvalidTargetSize {
                width,
                height,
                maximum_side,
            } => write!(
                formatter,
                "an offscreen target of {width} x {height} pixels; each side must be 1 to {maximum_side}"
            ),
            GfxError::InvalidImage {
                width,
                height,
                bytes,
            } => write!(
                formatter,
                "an image of {width} x {height} pixels needs {} bytes of RGBA; got {bytes}",
                u64::from(*width) * u64::from(*height) * 4
            ),
            GfxError::ImageTooLarge {
                width,
                height,
                maximum_side,
            } => write!(
                formatter,
                "an image of {width} x {height} pixels is larger than this GPU's {maximum_side}-pixel texture limit"
            ),
            GfxError::UnreadableFont => {
                write!(formatter, "the font data holds no face that can be read")
            }
            GfxError::Readback(reason) => {
                write!(formatter, "reading the frame back failed: {reason}")
            }
        }
    }
}

impl std::error::Error for GfxError {}
