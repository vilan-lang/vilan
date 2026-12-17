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
//!   the desktop shows. So from the first step of a resize the surface's
//!   buffers have at least the monitor's size ([`Buffers`]): a frame is laid
//!   out and drawn at the window's size in their top left corner, with the
//!   background around it, and the system cuts them to the window. They are
//!   fitted once the size has been still for [`Buffers::FIT_AFTER`].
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
use crate::gpu::GpuContext;
use crate::renderer::{FrameStats, Renderer, Target};
use crate::scene::Scene;
use crate::text::TextSystem;
use crate::units::Units;

/// A renderer drawing into one window's surface.
pub struct WindowRenderer {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    /// Its size is the buffers', which can be larger than the window's.
    configuration: wgpu::SurfaceConfiguration,
    buffers: Buffers,
    context: GpuContext,
    renderer: Renderer,
    surface_counts: SurfaceCounts,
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

    /// The window has a new size, on a monitor of size `room`. Buffers with
    /// room cover both, and each size they had since they were last fitted.
    /// A minimised window (0 x 0) shows nothing, so it needs none.
    pub(crate) fn follow(&mut self, window: (u32, u32), room: (u32, u32), now: Instant) {
        let minimised = window.0 == 0 || window.1 == 0;
        let window = (window.0.max(1), window.1.max(1));
        if window == self.window {
            return;
        }
        self.window = window;
        self.size = if self.roomy && !minimised {
            (
                self.size.0.max(window.0).max(room.0),
                self.size.1.max(window.1).max(room.1),
            )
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
        let (surface, context) = open_surface(event_loop, &window, presentation)?;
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
        let renderer = Renderer::new(&context, format, AtlasLimits::default());
        Ok(WindowRenderer {
            window,
            surface,
            configuration,
            buffers,
            context,
            renderer,
            surface_counts: SurfaceCounts::default(),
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

    /// Gives the surface buffers of [`Buffers`]' size, when they differ.
    fn configure(&mut self) {
        let (width, height) = self.buffers.size;
        if (width, height) == (self.configuration.width, self.configuration.height) {
            return;
        }
        self.configuration.width = width;
        self.configuration.height = height;
        self.surface
            .configure(&self.context.device, &self.configuration);
    }

    /// The window's units now: its current scale factor, and `text_scale`.
    pub fn units(&self, text_scale: f32) -> Result<Units, GfxError> {
        Units::new(self.window.scale_factor() as f32, text_scale)
    }

    /// Follows the window to a new size in device pixels (`Resized`, and the
    /// new size a `ScaleFactorChanged` brings). Does not draw.
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        let room = if self.buffers.roomy {
            self.window
                .current_monitor()
                .map_or((0, 0), |monitor| monitor.size().into())
        } else {
            (0, 0)
        };
        self.buffers
            .follow((size.width, size.height), room, Instant::now());
        self.configure();
    }

    /// Draws `scene` over `background` and presents it.
    pub fn render(
        &mut self,
        scene: &Scene,
        units: Units,
        text: &mut TextSystem,
        background: Color,
    ) -> Result<FrameOutcome, GfxError> {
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
                self.surface = self
                    .context
                    .instance
                    .create_surface(self.window.clone())
                    .map_err(|error| GfxError::Surface(error.to_string()))?;
                self.surface
                    .configure(&self.context.device, &self.configuration);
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
        Ok(FrameOutcome::Presented(stats))
    }
}

/// `window`'s surface, as `presentation` says, and a device that presents to
/// it.
fn open_surface(
    event_loop: &ActiveEventLoop,
    window: &Arc<Window>,
    presentation: Presentation,
) -> Result<(wgpu::Surface<'static>, GpuContext), GfxError> {
    let mut descriptor = wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(
        event_loop.owned_display_handle(),
    ));
    descriptor.backends = presentation.backends;
    descriptor.flags = crate::gpu::instance_flags();
    if presentation.composition {
        descriptor.backend_options.dx12.presentation_system =
            wgpu::Dx12SwapchainKind::DxgiFromVisual;
    }
    let instance = wgpu::Instance::new(descriptor);
    let surface = instance
        .create_surface(window.clone())
        .map_err(|error| GfxError::Surface(error.to_string()))?;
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
    Ok((surface, GpuContext::with_adapter(instance, adapter)?))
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

    use super::{Buffers, Presentation, alpha_mode};

    const MS: Duration = Duration::from_millis(1);
    const MONITOR: (u32, u32) = (2560, 1440);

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
            buffers.follow(window, MONITOR, start + MS * step as u32);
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
        buffers.follow((3000, 700), MONITOR, start);
        assert_eq!(buffers.size, (3000, 1440));
        buffers.follow((2000, 1500), MONITOR, start + MS);
        assert_eq!(buffers.size, (3000, 1500));
        let mut unnamed = Buffers::new(true, (500, 300));
        unnamed.follow((400, 350), (0, 0), start);
        assert_eq!(unnamed.size, (500, 350));
    }

    /// They are fitted once the size has been still long enough — counted
    /// from the LAST change, so not in the middle of a drag — and once.
    #[test]
    fn f203_buffers_are_fitted_when_the_size_is_still() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (800, 600));
        assert_eq!(buffers.fit_at(), None);
        buffers.follow((700, 500), MONITOR, start);
        let later = start + Buffers::FIT_AFTER - MS;
        assert!(!buffers.fit(later));
        buffers.follow((600, 400), MONITOR, later);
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
        buffers.follow((800, 600), MONITOR, now);
        assert_eq!((buffers.size, buffers.fit_at()), ((800, 600), None));
        buffers.follow((0, 0), MONITOR, now);
        assert_eq!((buffers.window, buffers.size), ((1, 1), (1, 1)));
        assert_eq!(buffers.fit_at(), None);
    }

    /// Where the buffers must have the window's size, they do.
    #[test]
    fn f203_buffers_without_room_follow_the_window() {
        let mut buffers = Buffers::new(false, (800, 600));
        buffers.follow((700, 650), MONITOR, Instant::now());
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
