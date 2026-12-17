//! Drawing into a `winit` window.
//!
//! This is the renderer's half of a window only: a surface on the window, kept
//! the window's size, and a frame drawn when the caller asks. The EVENT LOOP is
//! the caller's. A frame is drawn on demand: the caller asks for one with
//! `Window::request_redraw` when something changed (a resize, a scale change,
//! a repaint) and calls [`WindowRenderer::render`] on `RedrawRequested`.
//! Nothing here draws on a timer, so an idle window costs nothing.
//!
//! # A window being resized, on Windows
//!
//! The window's outline and the frame drawn in it reach the screen by two
//! routes, and while an edge is dragged they can disagree for a moment. What
//! shows between them is whatever lies behind the frame (F203):
//!
//! - Windows keeps a bitmap behind every window, black where nothing paints
//!   it, and holds the outline back for it: shrinking showed a black bar, and
//!   the edge trailed the pointer. A window made WITHOUT that bitmap has
//!   neither, and its frames must then come through DirectComposition, which
//!   here means DirectX 12 ([`Presentation::composition`]).
//! - The outline is then ahead when the window GROWS, and past the last frame
//!   the desktop would show. So behind the frames lies a backdrop in the
//!   window's background colour, larger than any window (`composition.rs`).
//! - Giving the surface buffers of another size waits for the GPU and starts
//!   them empty, so it must not happen at each step of a drag. From the first
//!   step they have at least the monitor's size ([`Buffers`]): a frame is laid
//!   out and drawn at the window's size in their top left corner, with the
//!   background around it, and the system cuts them to the window. They are
//!   fitted once the size has been still for [`Buffers::FIT_AFTER`].
//! - Until a step's frame is on the screen the next step must not begin: the
//!   system can otherwise show the window at its new place with nothing in it
//!   at all, the backdrop included, which was seen as the desktop flashing
//!   through a window dragged by its top left corner. So a step ends by
//!   waiting for the screen ([`WindowRenderer::wait_for_the_screen`]), which
//!   also leaves fewer steps with a late frame.
//! - A frame in such a window stays until the next one, so when the system
//!   asks for a repaint (it does after each change of size) there is nothing
//!   to draw ([`WindowRenderer::keeps_its_frame`], F191).
//!
//! Where DirectX 12 has no GPU, and on every other system, the window is an
//! ordinary one and its buffers have its size.
//!
//! How the window's loop meets the vilan program's executor is native-ui.md's
//! Q8 (RULED: the main thread, after an executor slice); it is not this
//! crate's yet. `examples/window.rs` drives a window standalone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::dpi::PhysicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use crate::GfxError;
use crate::atlas::{AtlasLimits, AtlasStats};
use crate::color::Color;
#[cfg(windows)]
use crate::composition::{Backdrop, Composition};
use crate::gpu::GpuContext;
use crate::renderer::{FrameStats, Renderer, Target};
use crate::scene::Scene;
use crate::text::TextSystem;
use crate::units::Units;

/// A renderer drawing into one window's surface.
pub struct WindowRenderer {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    /// Behind the frames, and the tree both are in: for a window made without
    /// the system's bitmap. After `surface`, which is dropped first.
    #[cfg(windows)]
    composed: Option<(Backdrop, Composition)>,
    /// Its size is the buffers', which can be larger than the window's.
    configuration: wgpu::SurfaceConfiguration,
    buffers: Buffers,
    context: GpuContext,
    renderer: Renderer,
    surface_counts: SurfaceCounts,
    /// The last frame was presented and shows the window as it is now.
    frame_is_current: bool,
}

/// The size of a window's surface buffers, against the window's own (the
/// module's "A window being resized, on Windows").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Buffers {
    /// Whether they may be larger than the window.
    roomy: bool,
    window: (u32, u32),
    size: (u32, u32),
    /// When the window last changed size, while they are larger than it.
    larger_since: Option<Instant>,
}

impl Buffers {
    /// How long the window's size must be still before buffers larger than
    /// it are fitted: longer than a hand rests in the middle of a drag, since
    /// the next step after a fit has no room yet, and short enough that the
    /// memory is soon given back.
    pub(crate) const FIT_AFTER: Duration = Duration::from_secs(1);

    pub(crate) fn new(roomy: bool, window: (u32, u32)) -> Buffers {
        let window = (window.0.max(1), window.1.max(1));
        Buffers {
            roomy,
            window,
            size: window,
            larger_since: None,
        }
    }

    /// The window has a new size. Buffers with room cover it, its monitor
    /// and each size they had since they were last fitted; past that, all the
    /// monitors together, so a drag onto the next one makes them once more
    /// and not at each step. A minimised window (0 x 0) shows nothing, so it
    /// needs none.
    pub(crate) fn follow(&mut self, window: (u32, u32), room: Room, now: Instant) {
        let minimised = window.0 == 0 || window.1 == 0;
        let window = (window.0.max(1), window.1.max(1));
        if window == self.window {
            return;
        }
        self.window = window;
        self.size = if self.roomy && !minimised {
            let cover = |a: (u32, u32), b: (u32, u32)| (a.0.max(b.0), a.1.max(b.1));
            let size = cover(self.size, room.monitor);
            if cover(size, window) == size {
                size
            } else {
                cover(cover(size, room.desktop), window)
            }
        } else {
            window
        };
        self.larger_since = (self.size != window).then_some(now);
    }

    /// When [`Buffers::fit`] will have something to do, if it will.
    pub(crate) fn fit_at(&self) -> Option<Instant> {
        self.larger_since.map(|since| since + Self::FIT_AFTER)
    }

    /// Shrinks the buffers to a window that has been still long enough;
    /// answers whether it did.
    pub(crate) fn fit(&mut self, now: Instant) -> bool {
        if self.fit_at().is_none_or(|at| now < at) {
            return false;
        }
        self.size = self.window;
        self.larger_since = None;
        true
    }
}

/// The sizes that buffers with room are given, in device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Room {
    /// The window's monitor.
    monitor: (u32, u32),
    /// The rectangle around all monitors.
    desktop: (u32, u32),
}

impl Room {
    /// `window`'s, with no side over `maximum`, the device's largest.
    fn of(window: &Window, maximum: u32) -> Room {
        let monitors = window
            .available_monitors()
            .map(|monitor| (monitor.position().into(), monitor.size().into()));
        Room::new(
            window
                .current_monitor()
                .map_or((0, 0), |monitor| monitor.size().into()),
            monitors,
            maximum,
        )
    }

    fn new(
        monitor: (u32, u32),
        monitors: impl Iterator<Item = ((i32, i32), (u32, u32))>,
        maximum: u32,
    ) -> Room {
        let side = |sides: &mut dyn Iterator<Item = (i32, u32)>| {
            let (mut start, mut end) = (i64::MAX, i64::MIN);
            for (at, length) in sides {
                start = start.min(i64::from(at));
                end = end.max(i64::from(at) + i64::from(length));
            }
            u32::try_from(end.saturating_sub(start)).unwrap_or(0)
        };
        let monitors: Vec<_> = monitors.collect();
        let across = side(&mut monitors.iter().map(|(at, size)| (at.0, size.0)));
        let down = side(&mut monitors.iter().map(|(at, size)| (at.1, size.1)));
        let capped = |(width, height): (u32, u32)| (width.min(maximum), height.min(maximum));
        Room {
            monitor: capped(monitor),
            desktop: capped((across, down)),
        }
    }
}

/// How a window's frames reach the screen: what decides how the window itself
/// is made, so it is chosen before the window is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Presentation {
    /// The graphics APIs an adapter may come from.
    backends: wgpu::Backends,
    /// Through DirectComposition, in a window made without the system's
    /// bitmap (the module's "A window being resized, on Windows"). Nothing
    /// else can draw in such a window.
    pub(crate) composition: bool,
    /// Whether a software adapter will do: only when nothing is left to try,
    /// since every Windows has one for DirectX 12.
    software: bool,
}

impl Presentation {
    /// What to try, in order, until a window can be drawn in. `asked` is
    /// `WGPU_BACKEND`, and `on_window` whether
    /// `WGPU_DX12_PRESENTATION_SYSTEM` asks for frames presented to the
    /// window itself.
    fn choices(windows: bool, asked: Option<wgpu::Backends>, on_window: bool) -> Vec<Presentation> {
        let ordinary = Presentation {
            backends: asked.unwrap_or(wgpu::Backends::all()),
            composition: false,
            software: true,
        };
        let directx = ordinary.backends.contains(wgpu::Backends::DX12);
        if !windows || !directx || on_window {
            return vec![ordinary];
        }
        let composed = Presentation {
            backends: wgpu::Backends::DX12,
            composition: true,
            software: false,
        };
        vec![composed, ordinary]
    }

    /// What to try on this system, with this environment.
    pub(crate) fn to_try() -> Vec<Presentation> {
        Presentation::choices(
            cfg!(windows),
            wgpu::Backends::from_env(),
            wgpu::Dx12SwapchainKind::from_env() == Some(wgpu::Dx12SwapchainKind::DxgiFromHwnd),
        )
    }

    /// The one for a window made elsewhere, which has the system's bitmap.
    fn ordinary() -> Presentation {
        Presentation {
            backends: wgpu::Backends::all().with_env(),
            composition: false,
            software: true,
        }
    }
}

/// How often acquiring a window's next frame did not simply succeed, since
/// the renderer was made: what the surface told [`WindowRenderer::render`],
/// for a diagnostic report (`host/report.rs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SurfaceCounts {
    /// Drawn, and the surface configured again for the next frame.
    pub(crate) suboptimal: u64,
    /// Skipped, and the surface configured again.
    pub(crate) outdated: u64,
    /// Skipped, and the surface made again.
    pub(crate) lost: u64,
    /// Skipped: no texture came in time.
    pub(crate) timeout: u64,
    /// Skipped: the window is minimised or covered.
    pub(crate) occluded: u64,
}

/// What [`WindowRenderer::render`] did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrameOutcome {
    /// The frame was drawn and presented.
    Presented(FrameStats),
    /// No frame could be drawn now (the window is minimised or covered, the
    /// surface timed out, or it had to be reconfigured): ask for another
    /// redraw when the window changes.
    Skipped,
}

impl WindowRenderer {
    /// A surface on `window` and a device that can present to it.
    pub fn new(
        event_loop: &ActiveEventLoop,
        window: Arc<Window>,
    ) -> Result<WindowRenderer, GfxError> {
        WindowRenderer::presenting(event_loop, window, Presentation::ordinary())
    }

    /// The same, for a `window` made for `presentation`.
    pub(crate) fn presenting(
        event_loop: &ActiveEventLoop,
        window: Arc<Window>,
        presentation: Presentation,
    ) -> Result<WindowRenderer, GfxError> {
        let Opened {
            surface,
            context,
            #[cfg(windows)]
            composition,
        } = open_surface(event_loop, &window, presentation)?;
        let capabilities = surface.get_capabilities(&context.adapter);
        // An sRGB format, so blending happens in linear light as it does
        // offscreen; the first format otherwise.
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .or_else(|| capabilities.formats.first().copied())
            .ok_or_else(|| GfxError::Surface("the surface offers no texture format".to_string()))?;
        let size = window.inner_size();
        let buffers = Buffers::new(presentation.composition, (size.width, size.height));
        let configuration = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: buffers.size.0,
            height: buffers.size.1,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: alpha_mode(&capabilities.alpha_modes),
            view_formats: Vec::new(),
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&context.device, &configuration);
        #[cfg(windows)]
        let composed = match composition {
            Some(tree) => {
                let backdrop = tree.backdrop(&context, format, configuration.alpha_mode)?;
                tree.commit()?;
                Some((backdrop, tree))
            }
            None => None,
        };
        let renderer = Renderer::new(&context, format, AtlasLimits::default());
        Ok(WindowRenderer {
            window,
            surface,
            #[cfg(windows)]
            composed,
            configuration,
            buffers,
            context,
            renderer,
            surface_counts: SurfaceCounts::default(),
            frame_is_current: false,
        })
    }

    /// The surface's configuration now.
    pub(crate) fn configuration(&self) -> &wgpu::SurfaceConfiguration {
        &self.configuration
    }

    /// What the surface supports on this adapter.
    pub(crate) fn capabilities(&self) -> wgpu::SurfaceCapabilities {
        self.surface.get_capabilities(&self.context.adapter)
    }

    pub(crate) fn surface_counts(&self) -> SurfaceCounts {
        self.surface_counts
    }

    pub fn window(&self) -> &Arc<Window> {
        &self.window
    }

    pub fn context(&self) -> &GpuContext {
        &self.context
    }

    pub fn atlas_stats(&self) -> AtlasStats {
        self.renderer.atlas_stats()
    }

    /// The size a frame is drawn at, in device pixels: the window's (at least
    /// 1 x 1). The surface's buffers can be larger for a moment
    /// ([`WindowRenderer::has_roomy_buffers`]).
    pub fn size(&self) -> PhysicalSize<u32> {
        PhysicalSize::new(self.buffers.window.0, self.buffers.window.1)
    }

    /// Whether the surface's buffers are larger than the window while it is
    /// resized, instead of its size (the module's "A window being resized, on
    /// Windows").
    pub(crate) fn has_roomy_buffers(&self) -> bool {
        self.buffers.roomy
    }

    /// When to call [`WindowRenderer::fit`], while the surface's buffers are
    /// larger than the window.
    pub fn fit_at(&self) -> Option<Instant> {
        self.buffers.fit_at()
    }

    /// Fits the surface's buffers to a window whose size has been still long
    /// enough; answers whether it did, and then a frame is due.
    pub fn fit(&mut self) -> bool {
        let fitted = self.buffers.fit(Instant::now());
        if fitted {
            self.configure();
        }
        fitted
    }

    /// Whether the screen shows the window as it is without another frame: its
    /// last one was drawn at this size, and the system keeps it (the module's
    /// "A window being resized, on Windows"). On every other window the
    /// system's request for a repaint is taken at its word.
    pub(crate) fn keeps_its_frame(&self) -> bool {
        self.buffers.roomy && self.frame_is_current
    }

    /// Waits until the last frame is on the screen, at most one refresh of
    /// the display: what ends each step of a resize (the module's "A window
    /// being resized, on Windows"). Returns at once for every other window,
    /// and when that frame is not the window's as it is now.
    pub(crate) fn wait_for_the_screen(&self) {
        #[cfg(windows)]
        if self.keeps_its_frame() {
            crate::composition::wait_for_the_screen();
        }
    }

    /// Gives the surface buffers of [`Buffers`]' size, when they differ;
    /// answers whether it did.
    fn configure(&mut self) -> bool {
        let (width, height) = self.buffers.size;
        if (width, height) == (self.configuration.width, self.configuration.height) {
            return false;
        }
        self.configuration.width = width;
        self.configuration.height = height;
        self.surface
            .configure(&self.context.device, &self.configuration);
        self.frame_is_current = false;
        true
    }

    /// The window's units now: its current scale factor, and `text_scale`.
    pub fn units(&self, text_scale: f32) -> Result<Units, GfxError> {
        Units::new(self.window.scale_factor() as f32, text_scale)
    }

    /// Follows the window to a new size in device pixels (`Resized`, and the
    /// new size a `ScaleFactorChanged` brings). Does not draw. Answers whether
    /// the surface's buffers were made again for it.
    pub fn resize(&mut self, size: PhysicalSize<u32>) -> bool {
        let room = if self.buffers.roomy {
            Room::of(&self.window, self.context.maximum_texture_side())
        } else {
            Room::default()
        };
        self.frame_is_current = false;
        self.buffers
            .follow((size.width, size.height), room, Instant::now());
        self.configure()
    }

    /// Draws `scene` over `background` and presents it.
    pub fn render(
        &mut self,
        scene: &Scene,
        units: Units,
        text: &mut TextSystem,
        background: Color,
    ) -> Result<FrameOutcome, GfxError> {
        self.frame_is_current = false;
        #[cfg(windows)]
        if let Some((backdrop, _)) = &mut self.composed {
            backdrop.paint(&self.context, background);
        }
        let acquiring = Instant::now();
        let acquired = self.surface.get_current_texture();
        let acquire_time = acquiring.elapsed();
        let frame = match acquired {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                // Draw this one; the next frame gets a configuration that
                // matches again.
                self.surface_counts.suboptimal += 1;
                self.surface
                    .configure(&self.context.device, &self.configuration);
                frame
            }
            wgpu::CurrentSurfaceTexture::Timeout => {
                self.surface_counts.timeout += 1;
                return Ok(FrameOutcome::Skipped);
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                self.surface_counts.occluded += 1;
                return Ok(FrameOutcome::Skipped);
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface_counts.outdated += 1;
                self.surface
                    .configure(&self.context.device, &self.configuration);
                return Ok(FrameOutcome::Skipped);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.surface_counts.lost += 1;
                self.make_surface_again()?;
                return Ok(FrameOutcome::Skipped);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(GfxError::Surface(
                    "acquiring the window's next frame failed validation".to_string(),
                ));
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut stats = self.renderer.render(
            &self.context,
            Target {
                view: &view,
                width: self.buffers.window.0,
                height: self.buffers.window.1,
            },
            scene,
            units,
            text,
            background,
        )?;
        let presenting = Instant::now();
        self.window.pre_present_notify();
        self.context.queue.present(frame);
        stats.present_time = presenting.elapsed();
        stats.acquire_time = acquire_time;
        self.frame_is_current = true;
        Ok(FrameOutcome::Presented(stats))
    }

    /// A new surface in the place of one the system took away.
    fn make_surface_again(&mut self) -> Result<(), GfxError> {
        #[cfg(windows)]
        if let Some((_, tree)) = &self.composed {
            self.surface = tree.frame_surface(&self.context.instance)?;
            self.surface
                .configure(&self.context.device, &self.configuration);
            return tree.commit();
        }
        self.surface = self
            .context
            .instance
            .create_surface(self.window.clone())
            .map_err(|error| GfxError::Surface(error.to_string()))?;
        self.surface
            .configure(&self.context.device, &self.configuration);
        Ok(())
    }
}

/// What [`open_surface`] opened.
struct Opened {
    surface: wgpu::Surface<'static>,
    context: GpuContext,
    /// The tree the surface is in, not shown yet.
    #[cfg(windows)]
    composition: Option<Composition>,
}

/// `window`'s surface, as `presentation` says, and a device that presents to
/// it.
fn open_surface(
    event_loop: &ActiveEventLoop,
    window: &Arc<Window>,
    presentation: Presentation,
) -> Result<Opened, GfxError> {
    let mut descriptor = wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(
        event_loop.owned_display_handle(),
    ));
    descriptor.backends = presentation.backends;
    descriptor.flags = crate::gpu::instance_flags();
    let instance = wgpu::Instance::new(descriptor);
    #[cfg(windows)]
    let composition = if presentation.composition {
        Some(Composition::new(window)?)
    } else {
        None
    };
    #[cfg(windows)]
    let composed = composition
        .as_ref()
        .map(|tree| tree.frame_surface(&instance))
        .transpose()?;
    #[cfg(not(windows))]
    let composed = None;
    let surface = match composed {
        Some(surface) => surface,
        None => instance
            .create_surface(window.clone())
            .map_err(|error| GfxError::Surface(error.to_string()))?,
    };
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        force_fallback_adapter: false,
        compatible_surface: Some(&surface),
        apply_limit_buckets: false,
    }))
    .map_err(|_| GfxError::NoAdapter)?;
    if !presentation.software && adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        return Err(GfxError::NoAdapter);
    }
    Ok(Opened {
        surface,
        context: GpuContext::with_adapter(instance, adapter)?,
        #[cfg(windows)]
        composition,
    })
}

/// How the surface's alpha is read: not at all where that is offered (a
/// window is opaque), and otherwise the first way offered.
fn alpha_mode(offered: &[wgpu::CompositeAlphaMode]) -> wgpu::CompositeAlphaMode {
    if offered.contains(&wgpu::CompositeAlphaMode::Opaque) {
        return wgpu::CompositeAlphaMode::Opaque;
    }
    offered
        .first()
        .copied()
        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Buffers, Presentation, Room, alpha_mode};

    const MS: Duration = Duration::from_millis(1);
    const MONITOR: (u32, u32) = (2560, 1440);
    const ROOM: Room = Room {
        monitor: MONITOR,
        desktop: (5120, 1600),
    };

    /// F203: from the first step of a resize the buffers cover the monitor,
    /// so neither a window that grows past its last frame nor one that
    /// shrinks shows anything behind them — and they do not change size again
    /// in the whole drag.
    #[test]
    fn f203_a_resize_gives_the_buffers_the_monitors_size() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (500, 300));
        assert_eq!(buffers.size, (500, 300));
        for (step, window) in [(501, 300), (1276, 742), (285, 557), (2560, 8)]
            .into_iter()
            .enumerate()
        {
            buffers.follow(window, ROOM, start + MS * step as u32);
            assert_eq!((buffers.window, buffers.size), (window, MONITOR));
        }
    }

    /// A window larger than its monitor, on one side or both, or on a monitor
    /// the system does not name, still has buffers that cover every size it
    /// had.
    #[test]
    fn f203_buffers_cover_a_window_larger_than_its_monitor() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (500, 300));
        buffers.follow((2561, 700), ROOM, start);
        assert_eq!(buffers.size, ROOM.desktop);
        // Not once more on the way across the desktop, nor on the way back.
        for width in [3899, 5120, 400] {
            buffers.follow((width, 1500), ROOM, start + MS);
            assert_eq!(buffers.size, ROOM.desktop);
        }
        buffers.follow((5200, 1500), ROOM, start + MS);
        assert_eq!(buffers.size, (5200, 1600));
        let mut unnamed = Buffers::new(true, (500, 300));
        unnamed.follow((400, 350), Room::default(), start);
        assert_eq!(unnamed.size, (500, 350));
    }

    /// The desktop is the rectangle around the monitors, wherever the system
    /// puts its origin, and nothing is larger than the device's textures.
    #[test]
    fn f203_the_room_is_the_monitor_and_then_the_desktop() {
        let monitors = [((-1920, 200), (1920, 1080)), ((0, 0), MONITOR)];
        let room = |maximum| Room::new(MONITOR, monitors.into_iter(), maximum);
        assert_eq!(
            room(16384),
            Room {
                monitor: MONITOR,
                desktop: (4480, 1440)
            }
        );
        assert_eq!(
            room(2048),
            Room {
                monitor: (2048, 1440),
                desktop: (2048, 1440)
            }
        );
        assert_eq!(Room::new((0, 0), std::iter::empty(), 2048), Room::default());
    }

    /// They are fitted once the size has been still long enough — counted
    /// from the LAST change, so not in the middle of a drag — and once.
    #[test]
    fn f203_buffers_are_fitted_when_the_size_is_still() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (800, 600));
        assert_eq!(buffers.fit_at(), None);
        buffers.follow((700, 500), ROOM, start);
        let later = start + Buffers::FIT_AFTER - MS;
        assert!(!buffers.fit(later));
        buffers.follow((600, 400), ROOM, later);
        assert!(!buffers.fit(start + Buffers::FIT_AFTER));
        assert_eq!(buffers.fit_at(), Some(later + Buffers::FIT_AFTER));
        assert!(buffers.fit(later + Buffers::FIT_AFTER));
        assert_eq!((buffers.window, buffers.size), ((600, 400), (600, 400)));
        assert_eq!(buffers.fit_at(), None);
        assert!(!buffers.fit(later + Buffers::FIT_AFTER * 2));
    }

    /// The same size told again (the system does, when a window is shown) is
    /// no resize, and a minimised window (0 x 0 on Windows) keeps 1 x 1.
    #[test]
    fn f203_no_room_without_a_resize_or_for_a_minimised_window() {
        let now = Instant::now();
        let mut buffers = Buffers::new(true, (800, 600));
        buffers.follow((800, 600), ROOM, now);
        assert_eq!((buffers.size, buffers.fit_at()), ((800, 600), None));
        buffers.follow((0, 0), ROOM, now);
        assert_eq!((buffers.window, buffers.size), ((1, 1), (1, 1)));
        assert_eq!(buffers.fit_at(), None);
    }

    /// Where the buffers must have the window's size, they do.
    #[test]
    fn f203_buffers_without_room_follow_the_window() {
        let mut buffers = Buffers::new(false, (800, 600));
        buffers.follow((700, 650), ROOM, Instant::now());
        assert_eq!((buffers.window, buffers.size), ((700, 650), (700, 650)));
        assert_eq!(buffers.fit_at(), None);
    }

    /// F203: on Windows a window without the system's bitmap comes first, on
    /// DirectX 12 with a GPU, and an ordinary window second; asking for
    /// another API, or for frames on the window itself, leaves only that.
    #[test]
    fn f203_windows_tries_composition_first() {
        use wgpu::Backends;
        let composed = Presentation {
            backends: Backends::DX12,
            composition: true,
            software: false,
        };
        let ordinary = |backends| Presentation {
            backends,
            composition: false,
            software: true,
        };
        let choices = Presentation::choices;
        assert_eq!(
            choices(true, None, false),
            vec![composed, ordinary(Backends::all())]
        );
        assert_eq!(
            choices(true, Some(Backends::DX12), false),
            vec![composed, ordinary(Backends::DX12)]
        );
        assert_eq!(choices(true, None, true), vec![ordinary(Backends::all())]);
        assert_eq!(
            choices(true, Some(Backends::VULKAN), false),
            vec![ordinary(Backends::VULKAN)]
        );
        assert_eq!(choices(false, None, false), vec![ordinary(Backends::all())]);
    }

    #[test]
    fn a_window_is_opaque_where_the_surface_offers_it() {
        use wgpu::CompositeAlphaMode::{Auto, Inherit, Opaque, PreMultiplied};
        assert_eq!(alpha_mode(&[Auto, Inherit, Opaque, PreMultiplied]), Opaque);
        assert_eq!(alpha_mode(&[PreMultiplied, Inherit]), PreMultiplied);
        assert_eq!(alpha_mode(&[]), Auto);
    }
}
