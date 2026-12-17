//! Drawing into a `winit` window.
//!
//! This is the renderer's half of a window only: a surface on the window, kept
//! the window's size, and a frame drawn when the caller asks. The EVENT LOOP is
//! the caller's. A frame is drawn on demand: the caller asks for one with
//! `Window::request_redraw` when something changed (a resize, a scale change,
//! a repaint) and calls [`WindowRenderer::render`] on `RedrawRequested`.
//! Nothing here draws on a timer, so an idle window costs nothing.
//!
//! # A window that shrinks, on Windows
//!
//! A resize is drawn in step: the frame at the new size is presented before
//! the window system's resize handler returns. On Windows that frame can be on
//! screen BEFORE the window is. Growing, the window clips the larger frame and
//! nothing shows; shrinking, a frame as small as the new size leaves a strip
//! of the still larger window uncovered, and the system shows black there, or
//! the desktop (F203). So there the surface's buffers do not shrink with the
//! window ([`Buffers`]): a frame is laid out and drawn at the window's size in
//! their top left corner, the background fills the rest, and they are fitted
//! once the size has been still for [`Buffers::FIT_AFTER`].
//!
//! That needs a presentation that shows buffers at their own size whatever the
//! window's: DirectX 12 through DirectComposition, so on Windows that is asked
//! for first ([`backends_to_try`]). A Vulkan surface on Windows must have the
//! window's size, and a DirectX 12 surface made on the window itself is
//! stretched to it; there, and on every other system, the buffers follow the
//! window.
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
/// module's "A window that shrinks, on Windows").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Buffers {
    /// Whether they may stay larger than the window.
    hold: bool,
    window: (u32, u32),
    size: (u32, u32),
    /// When the window last changed size, while they are larger than it.
    larger_since: Option<Instant>,
}

impl Buffers {
    /// How long the window's size must be still before buffers larger than
    /// it are fitted: longer than the pauses of a hand dragging an edge, and
    /// short enough that the extra memory is soon given back.
    pub(crate) const FIT_AFTER: Duration = Duration::from_millis(250);

    pub(crate) fn new(hold: bool, window: (u32, u32)) -> Buffers {
        let window = (window.0.max(1), window.1.max(1));
        Buffers {
            hold,
            window,
            size: window,
            larger_since: None,
        }
    }

    /// The window has a new size. Each side of the buffers grows with it at
    /// once and, where they are held, does not shrink. A minimised window
    /// (0 x 0) shows nothing, so it holds nothing.
    pub(crate) fn follow(&mut self, window: (u32, u32), now: Instant) {
        let minimised = window.0 == 0 || window.1 == 0;
        self.window = (window.0.max(1), window.1.max(1));
        self.size = if self.hold && !minimised {
            (
                self.size.0.max(self.window.0),
                self.size.1.max(self.window.1),
            )
        } else {
            self.window
        };
        self.larger_since = (self.size != self.window).then_some(now);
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

/// The graphics APIs to look for an adapter in, in order, until one answers.
/// On Windows DirectX 12 first (the module's "A window that shrinks, on
/// Windows"), then whatever else there is; `asked` (`WGPU_BACKEND`) overrides.
pub(crate) fn backends_to_try(windows: bool, asked: Option<wgpu::Backends>) -> Vec<wgpu::Backends> {
    match asked {
        Some(asked) => vec![asked],
        None if windows => vec![wgpu::Backends::DX12, wgpu::Backends::all()],
        None => vec![wgpu::Backends::all()],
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
        let Opened {
            surface,
            context,
            hold,
        } = open_surface(event_loop, &window)?;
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
        let buffers = Buffers::new(hold, (size.width, size.height));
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
    /// ([`WindowRenderer::holds_buffers`]).
    pub fn size(&self) -> PhysicalSize<u32> {
        PhysicalSize::new(self.buffers.window.0, self.buffers.window.1)
    }

    /// Whether the surface's buffers keep their size while the window
    /// shrinks, instead of following it (the module's "A window that shrinks,
    /// on Windows").
    pub(crate) fn holds_buffers(&self) -> bool {
        self.buffers.hold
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
        self.buffers
            .follow((size.width, size.height), Instant::now());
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

/// A surface on a window, a device that presents to it, and whether its
/// buffers may be larger than the window.
struct Opened {
    surface: wgpu::Surface<'static>,
    context: GpuContext,
    hold: bool,
}

/// Opens `window`'s surface on the first graphics API that has an adapter
/// for it ([`backends_to_try`]); the last one's refusal when none has.
fn open_surface(event_loop: &ActiveEventLoop, window: &Arc<Window>) -> Result<Opened, GfxError> {
    let backends = backends_to_try(cfg!(windows), wgpu::Backends::from_env());
    let last = backends.len() - 1;
    let mut refusal = GfxError::NoAdapter;
    for (index, backends) in backends.into_iter().enumerate() {
        match open_surface_on(event_loop, window, backends) {
            // A software adapter is the answer only when nothing is left to
            // try: every Windows has one for DirectX 12.
            Ok(opened)
                if index < last
                    && opened.context.adapter.get_info().device_type == wgpu::DeviceType::Cpu => {}
            Ok(opened) => return Ok(opened),
            Err(error) => refusal = error,
        }
    }
    Err(refusal)
}

fn open_surface_on(
    event_loop: &ActiveEventLoop,
    window: &Arc<Window>,
    backends: wgpu::Backends,
) -> Result<Opened, GfxError> {
    let mut descriptor = wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(
        event_loop.owned_display_handle(),
    ));
    descriptor.backends = backends;
    descriptor.flags = crate::gpu::instance_flags();
    let presentation =
        wgpu::Dx12SwapchainKind::from_env().unwrap_or(wgpu::Dx12SwapchainKind::DxgiFromVisual);
    descriptor.backend_options.dx12.presentation_system = presentation;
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
    let context = GpuContext::with_adapter(instance, adapter)?;
    let hold = context.adapter.get_info().backend == wgpu::Backend::Dx12
        && presentation == wgpu::Dx12SwapchainKind::DxgiFromVisual;
    Ok(Opened {
        surface,
        context,
        hold,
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

    use super::{Buffers, alpha_mode, backends_to_try};

    const MS: Duration = Duration::from_millis(1);

    /// F203: while a held window shrinks, the buffers cover every size the
    /// window has had, on each axis by itself — the owner's two screenshots,
    /// one axis and both — so a frame on screen before the window is smaller
    /// leaves nothing uncovered.
    #[test]
    fn f203_held_buffers_do_not_shrink_with_the_window() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (1204, 731));
        buffers.follow((1204, 674), start);
        assert_eq!((buffers.window, buffers.size), ((1204, 674), (1204, 731)));
        buffers.follow((1081, 655), start + MS);
        assert_eq!((buffers.window, buffers.size), ((1081, 655), (1204, 731)));
        // One side grows past them while the other shrinks.
        buffers.follow((1300, 500), start + MS * 2);
        assert_eq!((buffers.window, buffers.size), ((1300, 500), (1300, 731)));
    }

    /// They are fitted once the size has been still long enough — counted
    /// from the LAST change, so not in the middle of a drag — and once.
    #[test]
    fn f203_held_buffers_are_fitted_when_the_size_is_still() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (800, 600));
        assert_eq!(buffers.fit_at(), None);
        buffers.follow((700, 500), start);
        let later = start + Buffers::FIT_AFTER - MS;
        assert!(!buffers.fit(later));
        buffers.follow((600, 400), later);
        assert!(!buffers.fit(start + Buffers::FIT_AFTER));
        assert_eq!(buffers.fit_at(), Some(later + Buffers::FIT_AFTER));
        assert!(buffers.fit(later + Buffers::FIT_AFTER));
        assert_eq!((buffers.window, buffers.size), ((600, 400), (600, 400)));
        assert_eq!(buffers.fit_at(), None);
        assert!(!buffers.fit(later + Buffers::FIT_AFTER * 2));
    }

    /// Growing waits for nothing: a window back at its buffers' size, or past
    /// it, has none to fit.
    #[test]
    fn f203_growing_is_followed_at_once() {
        let start = Instant::now();
        let mut buffers = Buffers::new(true, (800, 600));
        buffers.follow((900, 700), start);
        assert_eq!((buffers.size, buffers.fit_at()), ((900, 700), None));
        buffers.follow((850, 700), start);
        assert!(buffers.fit_at().is_some());
        buffers.follow((900, 700), start + MS);
        assert_eq!((buffers.size, buffers.fit_at()), ((900, 700), None));
    }

    /// A minimised window (0 x 0 on Windows) keeps 1 x 1 and holds nothing.
    #[test]
    fn f203_a_minimised_window_holds_nothing() {
        let mut buffers = Buffers::new(true, (800, 600));
        buffers.follow((0, 0), Instant::now());
        assert_eq!((buffers.window, buffers.size), ((1, 1), (1, 1)));
        assert_eq!(buffers.fit_at(), None);
    }

    /// Where the buffers must have the window's size, they follow it.
    #[test]
    fn f203_buffers_not_held_follow_the_window() {
        let mut buffers = Buffers::new(false, (800, 600));
        buffers.follow((700, 650), Instant::now());
        assert_eq!((buffers.window, buffers.size), ((700, 650), (700, 650)));
        assert_eq!(buffers.fit_at(), None);
    }

    #[test]
    fn windows_tries_directx_12_first_and_wgpu_backend_overrides() {
        use wgpu::Backends;
        assert_eq!(
            backends_to_try(true, None),
            vec![Backends::DX12, Backends::all()]
        );
        assert_eq!(backends_to_try(false, None), vec![Backends::all()]);
        for windows in [true, false] {
            assert_eq!(
                backends_to_try(windows, Some(Backends::VULKAN)),
                vec![Backends::VULKAN]
            );
        }
    }

    #[test]
    fn a_window_is_opaque_where_the_surface_offers_it() {
        use wgpu::CompositeAlphaMode::{Auto, Inherit, Opaque, PreMultiplied};
        assert_eq!(alpha_mode(&[Auto, Inherit, Opaque, PreMultiplied]), Opaque);
        assert_eq!(alpha_mode(&[PreMultiplied, Inherit]), PreMultiplied);
        assert_eq!(alpha_mode(&[]), Auto);
    }
}
