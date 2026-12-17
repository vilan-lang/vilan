//! What the system shows in a window on Windows, as a tree of two pictures
//! of ours: a BACKDROP of one colour, and the window's frames in front of it
//! (`window.rs`, "A window being resized, on Windows").
//!
//! `wgpu` can present through DirectComposition by itself, but then its
//! frames are all there is in the window, and wherever the window is ahead of
//! them the desktop shows. Here the tree is ours and `wgpu` draws into its
//! two visuals. The backdrop is a few pixels stretched far past any window:
//! it never changes with the window's size, so it is never late.
//!
//! THE ONE MODULE OF THIS CRATE WITH `unsafe`: the calls are COM calls, which
//! the `windows` crate declares unsafe. Each is on an interface this module
//! holds, from the thread that made it.
#![allow(unsafe_code)]

use std::sync::Arc;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, DCOMPOSITION_BORDER_MODE_HARD,
    DCompositionCreateDevice2, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::core::{IUnknown, Interface};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::GfxError;
use crate::color::Color;
use crate::gpu::GpuContext;

/// The side of the backdrop's own picture, in pixels.
const BACKDROP_SIDE: u32 = 16;

/// How much the backdrop is stretched: to 65536 pixels a side, past the
/// largest window (whose size is 16 bits a side in the system's message).
const BACKDROP_SCALE: f32 = 4096.0;

/// A window's tree. Its surfaces must be dropped before it, and it keeps the
/// window alive for as long as it is the window's.
pub(crate) struct Composition {
    frame: IDCompositionVisual,
    backdrop: IDCompositionVisual,
    /// Keeps the tree in the window.
    _target: IDCompositionTarget,
    device: IDCompositionDevice,
    _window: Arc<Window>,
}

fn failed(what: &str) -> impl FnOnce(windows::core::Error) -> GfxError {
    move |error| GfxError::Surface(format!("DirectComposition, {what}: {error}"))
}

impl Composition {
    /// The tree of `window`, which must have been made without the system's
    /// bitmap. Nothing shows before the surfaces have content and
    /// [`Composition::commit`] is called.
    pub(crate) fn new(window: &Arc<Window>) -> Result<Composition, GfxError> {
        let handle = window
            .window_handle()
            .map_err(|error| GfxError::Surface(error.to_string()))?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return Err(GfxError::Surface("not a Win32 window".to_string()));
        };
        let hwnd = HWND(handle.hwnd.get() as *mut core::ffi::c_void);
        // SAFETY: `hwnd` is `window`'s, which lives as long as the tree (the
        // `_window` field); every interface is one just made here; and no
        // pointer is passed but through the `windows` crate's own types.
        unsafe {
            let device: IDCompositionDevice =
                DCompositionCreateDevice2(None::<&IUnknown>).map_err(failed("the device"))?;
            // Not "topmost": under the window's child windows, if any.
            let target = device
                .CreateTargetForHwnd(hwnd, false)
                .map_err(failed("the window's target"))?;
            let root = device.CreateVisual().map_err(failed("the root"))?;
            let backdrop = device.CreateVisual().map_err(failed("the backdrop"))?;
            let frame = device.CreateVisual().map_err(failed("the frame"))?;
            let stretch = device
                .CreateScaleTransform()
                .map_err(failed("the backdrop's scale"))?;
            stretch
                .SetScaleX2(BACKDROP_SCALE)
                .and_then(|()| stretch.SetScaleY2(BACKDROP_SCALE))
                .and_then(|()| backdrop.SetTransform(&stretch))
                // One colour to the very edge: no blending with nothing.
                .and_then(|()| {
                    backdrop.SetBitmapInterpolationMode(
                        DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    )
                })
                .and_then(|()| backdrop.SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD))
                .map_err(failed("the backdrop's scale"))?;
            // In front of a NAMED visual: with none named the flag reads the
            // other way round.
            root.AddVisual(&backdrop, true, None::<&IDCompositionVisual>)
                .and_then(|()| root.AddVisual(&frame, true, &backdrop))
                .and_then(|()| target.SetRoot(&root))
                .map_err(failed("the tree"))?;
            Ok(Composition {
                frame,
                backdrop,
                _target: target,
                device,
                _window: Arc::clone(window),
            })
        }
    }

    /// A surface whose frames are the window's. Its first configuration puts
    /// them in the tree; [`Composition::commit`] then shows the tree.
    pub(crate) fn frame_surface(
        &self,
        instance: &wgpu::Instance,
    ) -> Result<wgpu::Surface<'static>, GfxError> {
        surface_on(&self.frame, instance)
    }

    /// The backdrop of this tree, not painted yet.
    pub(crate) fn backdrop(
        &self,
        context: &GpuContext,
        format: wgpu::TextureFormat,
        alpha_mode: wgpu::CompositeAlphaMode,
    ) -> Result<Backdrop, GfxError> {
        let surface = surface_on(&self.backdrop, &context.instance)?;
        surface.configure(
            &context.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width: BACKDROP_SIDE,
                height: BACKDROP_SIDE,
                present_mode: wgpu::PresentMode::AutoVsync,
                alpha_mode,
                view_formats: Vec::new(),
                desired_maximum_frame_latency: 2,
            },
        );
        Ok(Backdrop {
            surface,
            painted: None,
        })
    }

    /// Shows the tree as it is now. Needed when a visual got a new picture to
    /// show from; a frame presented into one it has needs none.
    pub(crate) fn commit(&self) -> Result<(), GfxError> {
        // SAFETY: a call without arguments on the device this tree holds.
        unsafe { self.device.Commit() }.map_err(failed("showing the tree"))
    }
}

/// Returns when the system has next put the screen together, with the frames
/// presented by now: at most one refresh of the display.
pub(crate) fn wait_for_the_screen() {
    // SAFETY: a call without arguments. It fails only where the system does
    // not compose the screen, and then there is nothing to wait for.
    let _ = unsafe { DwmFlush() };
}

fn surface_on(
    visual: &IDCompositionVisual,
    instance: &wgpu::Instance,
) -> Result<wgpu::Surface<'static>, GfxError> {
    // SAFETY: the pointer is a live `IDCompositionVisual`'s, and `wgpu` takes
    // its own reference to it.
    unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CompositionVisual(
            visual.as_raw(),
        ))
    }
    .map_err(|error| GfxError::Surface(error.to_string()))
}

/// What shows in a window wherever no frame is.
pub(crate) struct Backdrop {
    surface: wgpu::Surface<'static>,
    /// Its colour now.
    painted: Option<Color>,
}

impl Backdrop {
    /// Makes the backdrop `color`, if it is not. One that cannot be painted
    /// now keeps the colour it had, and is tried again with the next frame:
    /// it is seen for moments at most, and the frame itself does not need it.
    pub(crate) fn paint(&mut self, context: &GpuContext, color: Color) {
        if self.painted == Some(color) {
            return;
        }
        let (wgpu::CurrentSurfaceTexture::Success(picture)
        | wgpu::CurrentSurfaceTexture::Suboptimal(picture)) = self.surface.get_current_texture()
        else {
            return;
        };
        let view = picture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("backdrop"),
            });
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("backdrop"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(crate::renderer::clear_color(color)),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        context.queue.submit([encoder.finish()]);
        context.queue.present(picture);
        self.painted = Some(color);
    }
}
