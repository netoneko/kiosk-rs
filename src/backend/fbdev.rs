//! Akuma's output: the boot framebuffer (`/dev/fb0`) through wgpu.
//!
//! The wgpu instance is akuma-cli-wgpu's CPU backend; its surface is the
//! framebuffer, one persistent texture in RAM that `present` copies to the
//! write-combining mapping a row at a time. Surfaces are drawn into that texture
//! by `smithay_wgpu_renderer::WgpuRenderer` under Smithay's
//! `OutputDamageTracker`, so only damaged regions are redrawn.
//!
//! There is no vblank and no page flip on fbdev: a frame is on screen when
//! `present` returns. The pacer's "flip completed" is a timer one refresh
//! period after each present, which is what releases clients to draw again —
//! the same contract the DRM backend gets from a real vblank, so
//! [`crate::pacing`] is used unchanged.
//!
//! Opening `/dev/fb0` mutes Akuma's console; closing it (process exit, crash)
//! restores it. There is no VT switching, so there is no session to pause.
//!
//! `SIGUSR1` writes the composited screen to [`SHOT_PATH`] (binary PPM): the
//! framebuffer is the kiosk's alone, so this is how a remote session sees it.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::{Bind, Color32F};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::Transform;
use smithay_wgpu_renderer::{TEXTURE_FORMAT, WgpuRenderer};

use crate::pacing::{FramePacer, RenderDecision};
use crate::state::{Element, Kiosk};

const CLEAR_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

/// The emulated refresh: how long after a present clients are released to
/// draw the next frame.
const REFRESH: Duration = Duration::from_millis(16);

/// Where `SIGUSR1` writes the screen.
pub const SHOT_PATH: &str = "/tmp/kiosk-shot.ppm";

pub struct FbBackend {
    pub renderer: WgpuRenderer,
    surface: wgpu::Surface<'static>,
    damage: OutputDamageTracker,
    /// The surface texture persists between frames (one scanout buffer), so
    /// after the first full frame every render is a buffer of age 1.
    age: usize,
    pub pacer: FramePacer,
    /// A "vblank" timer is pending.
    flip_armed: bool,
    /// `SIGUSR1` asked for a screenshot at the next render.
    pub want_shot: bool,
}

pub struct BackendInit {
    pub backend: FbBackend,
    pub output: Output,
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        // the custom backend's futures are ready on first poll
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

impl FbBackend {
    pub fn init(path: &str) -> Result<BackendInit> {
        // Geometry first, from a probe open: the wgpu surface opens the device
        // itself and falls back to a RAM sink when it cannot, which would
        // composite to nowhere. One process may reopen it after closing.
        let (width, height, fb_id) = {
            let fb = akuma_cli_wgpu::fb::FbDevice::open(path)
                .with_context(|| format!("failed to open {path}"))?;
            if fb.format.bits_per_pixel != 32 {
                bail!("{path} is {} bpp; only 32-bit framebuffers are supported", fb.format.bits_per_pixel);
            }
            (fb.width as u32, fb.height as u32, fb.id.clone())
        };

        let instance = wgpu::Instance::from_custom(akuma_cli_wgpu::wgpu_backend::backend::Instance);
        // SAFETY: the akuma backend ignores the handles (its surface is /dev/fb0);
        // these are placeholders that reference no memory.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(wgpu::rwh::RawDisplayHandle::Web(wgpu::rwh::WebDisplayHandle::new())),
                raw_window_handle: wgpu::rwh::RawWindowHandle::Web(wgpu::rwh::WebWindowHandle::new(1)),
            })
        }
        .context("failed to create the framebuffer surface")?;
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .context("no wgpu adapter")?;
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .context("failed to open the wgpu device")?;

        let caps = surface.get_capabilities(&adapter);
        if !caps.formats.contains(&TEXTURE_FORMAT) {
            bail!(
                "{path} is not XRGB8888 (surface formats {:?}); the renderer draws {TEXTURE_FORMAT:?}",
                caps.formats
            );
        }
        surface.configure(
            &device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                format: TEXTURE_FORMAT,
                width,
                height,
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 1,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                view_formats: vec![],
                color_space: wgpu::SurfaceColorSpace::Auto,
            },
        );

        let output = Output::new(
            format!("fb0-{fb_id}"),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Akuma".into(),
                model: "boot framebuffer".into(),
            },
        );
        let mode = OutputMode {
            size: (width as i32, height as i32).into(),
            refresh: (1000_000 / REFRESH.as_millis() as i32).max(1),
        };
        output.set_preferred(mode);
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(smithay::output::Scale::Integer(1)),
            Some((0, 0).into()),
        );
        tracing::info!(width, height, device = path, "framebuffer configured");

        Ok(BackendInit {
            backend: FbBackend {
                renderer: WgpuRenderer::new(device, queue),
                surface,
                damage: OutputDamageTracker::from_output(&output),
                age: 0,
                pacer: FramePacer::new(),
                flip_armed: false,
                want_shot: false,
            },
            output,
        })
    }
}

impl Kiosk {
    /// Render and present if something changed and no "flip" is pending.
    pub fn render(&mut self) {
        if self.backend.pacer.poll() != RenderDecision::Render {
            return;
        }
        self.popups.cleanup();
        self.backend.pacer.begin_render();

        let elements: Vec<Element> = self.render_elements();
        let texture = match self.backend.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            other => {
                tracing::error!(?other, "framebuffer surface unavailable");
                self.backend.pacer.frame_failed();
                self.shutdown(1);
                return;
            }
        };
        let mut target = texture.texture.clone();
        let result = {
            let backend = &mut self.backend;
            match backend.renderer.bind(&mut target) {
                Ok(mut fb) => backend
                    .damage
                    .render_output(&mut backend.renderer, &mut fb, backend.age, &elements, CLEAR_COLOR)
                    .map(|r| (r.damage.is_some(), r.states))
                    .map_err(|err| anyhow!("{err:?}")),
                Err(err) => Err(anyhow!("{err}")),
            }
        };
        let (damaged, states) = match result {
            Ok(r) => r,
            Err(err) => {
                // Nothing on fbdev recovers by itself: no device to lose and
                // regain. A render error is a renderer bug; stop rather than spin.
                tracing::error!("frame render failed: {err:#}");
                self.backend.pacer.frame_failed();
                self.shutdown(1);
                return;
            }
        };
        self.update_scanout_state(&states);
        if std::mem::take(&mut self.backend.want_shot) {
            match write_shot(&self.backend.renderer, &texture.texture) {
                Ok(()) => tracing::info!(path = SHOT_PATH, "screenshot written"),
                Err(err) => tracing::warn!("screenshot failed: {err:#}"),
            }
        }

        if !damaged {
            drop(texture);
            self.send_frames();
            return;
        }
        self.backend.renderer.queue().present(texture);
        self.backend.age = 1;
        self.backend.pacer.frame_queued();
        self.arm_flip();
    }

    /// The fbdev stand-in for a vblank: one refresh after a present.
    fn arm_flip(&mut self) {
        if self.backend.flip_armed {
            return;
        }
        let timer = Timer::from_duration(REFRESH);
        match self.loop_handle.insert_source(timer, |_, _, state: &mut Kiosk| {
            state.backend.flip_armed = false;
            state.on_vblank();
            TimeoutAction::Drop
        }) {
            Ok(_) => self.backend.flip_armed = true,
            Err(err) => {
                tracing::error!(?err, "failed to schedule the frame timer");
                self.shutdown(1);
            }
        }
    }

    /// `SIGUSR1`: render (even with no damage) and write the screen.
    pub fn request_shot(&mut self) {
        self.backend.want_shot = true;
        self.backend.pacer.damage();
        self.render();
    }

    pub fn on_vblank(&mut self) {
        self.backend.pacer.flip_completed();
        self.send_frames();
        self.render();
    }
}

/// The surface texture as a binary PPM at [`SHOT_PATH`].
fn write_shot(renderer: &WgpuRenderer, texture: &wgpu::Texture) -> Result<()> {
    use std::io::Write;
    let (w, h) = (texture.width(), texture.height());
    let pitch = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let device = renderer.device();
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("kiosk-shot"),
        size: u64::from(pitch) * u64::from(h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("kiosk-shot") });
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pitch), rows_per_image: None },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    renderer.queue().submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let data = buf.slice(..).get_mapped_range().map_err(|err| anyhow!("{err:?}"))?;
    let mut out = Vec::with_capacity(16 + (w * h * 3) as usize);
    write!(out, "P6\n{w} {h}\n255\n")?;
    for y in 0..h as usize {
        let row = &data[y * pitch as usize..][..w as usize * 4];
        for px in row.chunks_exact(4) {
            // Bgra8Unorm
            out.extend_from_slice(&[px[2], px[1], px[0]]);
        }
    }
    std::fs::write(SHOT_PATH, out).with_context(|| format!("failed to write {SHOT_PATH}"))?;
    Ok(())
}
