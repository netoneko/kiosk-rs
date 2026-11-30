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

use std::time::{Duration, Instant};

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

/// Akuma's `AKUMA_FBIO_SET_REGION` (`crates/akuma-fbdev/src/region.rs`):
/// `_IOW('F', 0xA0, [u32; 4])`, `x, y, w, h` in screen pixels.
const AKUMA_FBIO_SET_REGION: libc::c_ulong = 0x4010_46A0;

/// The part of the screen kiosk owns (`KIOSK_REGION=x,y,w,h`, or a `region`
/// control line): the output is this size and is presented at this origin, and
/// the kernel's console draws everywhere else (a herdr pane around Chromium).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Region {
    /// `x,y,w,h` (commas or spaces); `None` if malformed or empty.
    pub fn parse(s: &str) -> Option<Region> {
        let mut it = s.split([',', ' ']).filter(|t| !t.is_empty()).map(str::parse::<u32>);
        let r = Region { x: it.next()?.ok()?, y: it.next()?.ok()?, w: it.next()?.ok()?, h: it.next()?.ok()? };
        (it.next().is_none() && r.w > 0 && r.h > 0).then_some(r)
    }

    /// Clamped to a `width x height` screen; `None` if nothing is left.
    fn clamp(self, width: u32, height: u32) -> Option<Region> {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let r = Region { x, y, w: self.w.min(width - x), h: self.h.min(height - y) };
        (r.w > 0 && r.h > 0).then_some(r)
    }
}

/// `AKUMA_FBIO_SET_REGION_CELLS`: `_IOWR('F', 0xA1, [u32; 4])`.
const AKUMA_FBIO_SET_REGION_CELLS: libc::c_ulong = 0xC010_46A1;

/// What part of the screen to own, as asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionSpec {
    /// Screen pixels (`KIOSK_REGION`).
    Pixels(Region),
    /// Kernel console cells `col, row, cols, rows` (a herdr pane): the kernel
    /// converts with its grid and answers in pixels.
    Cells([u32; 4]),
}

/// Claim a region given in console cells; the pixels the kernel made of it.
fn set_kernel_region_cells(fd: &std::fs::File, cells: [u32; 4]) -> Result<Region> {
    use std::os::fd::AsRawFd;
    let mut arg = cells;
    // SAFETY: a 16-byte argument the kernel reads and then overwrites.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), AKUMA_FBIO_SET_REGION_CELLS as _, arg.as_mut_ptr()) };
    if rc != 0 {
        bail!("AKUMA_FBIO_SET_REGION_CELLS {cells:?}: {}", std::io::Error::last_os_error());
    }
    Ok(Region { x: arg[0], y: arg[1], w: arg[2], h: arg[3] })
}

/// Tell the kernel which rectangle is ours; the console repaints the rest.
fn set_kernel_region(fd: &std::fs::File, r: Region) -> Result<()> {
    use std::os::fd::AsRawFd;
    let arg: [u32; 4] = [r.x, r.y, r.w, r.h];
    // SAFETY: a 16-byte argument the kernel only reads; the fd is /dev/fb0.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), AKUMA_FBIO_SET_REGION as _, arg.as_ptr()) };
    if rc != 0 {
        bail!("AKUMA_FBIO_SET_REGION {r:?}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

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
    /// `KIOSK_STATS=1`: frame costs, summed until the next report.
    stats: Option<FrameStats>,
    /// When the frame being presented started (`KIOSK_STATS`' frame gaps).
    frame_start: Instant,
    /// When the last "vblank" fired: the next one is due one refresh later, a
    /// fixed grid, so neither our render nor the client's adds to the period.
    last_flip: Instant,
    /// `SIGUSR1` asked for a screenshot at the next render.
    pub want_shot: bool,
    /// The screen's size, and the region we own of it (`None`: all of it).
    screen: (u32, u32),
    pub region: Option<Region>,
    /// Keys go to the client (a herdr pane that is not focused: presses held back).
    pub keys_focused: bool,
    /// The region is given back to the console (a herdr pane whose tab is not
    /// on screen): nothing is presented until the next claim.
    pub hidden: bool,
    /// Our herdr pane (`KIOSK_HERDR=1`): a click while unfocused focuses it.
    pub herdr: Option<crate::backend::akuma_herdr::HerdrPane>,
    /// A `/dev/fb0` descriptor for the region ioctl, held open for kiosk's
    /// lifetime: closing any descriptor of the owner gives the screen back.
    region_fd: Option<std::fs::File>,
    config: wgpu::SurfaceConfiguration,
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
    pub fn init(path: &str, spec: Option<RegionSpec>) -> Result<BackendInit> {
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
        let screen = (width, height);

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
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            format: TEXTURE_FORMAT,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);
        // The surface holds /dev/fb0 now; a second descriptor of the same owner
        // carries the region ioctl.
        let (region_fd, region) = match spec {
            Some(spec) => {
                let fd = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .with_context(|| format!("failed to reopen {path} for the region"))?;
                let r = match spec {
                    RegionSpec::Pixels(r) => {
                        let r = r.clamp(width, height).context("KIOSK_REGION is off the screen")?;
                        set_kernel_region(&fd, r)?;
                        r
                    }
                    RegionSpec::Cells(c) => set_kernel_region_cells(&fd, c)?,
                };
                akuma_cli_wgpu::fb::set_present_origin(r.x, r.y);
                tracing::info!(?r, "owning a region of the screen");
                (Some(fd), Some(r))
            }
            None => (None, None),
        };
        // The surface was made screen-sized; the region's size from here on.
        let mut config = config;
        let (width, height) = region.map_or((width, height), |r| (r.w, r.h));
        if (config.width, config.height) != (width, height) {
            config.width = width;
            config.height = height;
            surface.configure(&device, &config);
        }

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
                frame_start: Instant::now(),
                last_flip: Instant::now(),
                stats: std::env::var_os("KIOSK_STATS").is_some_and(|v| v == "1").then(FrameStats::default),
                want_shot: false,
                screen,
                region,
                keys_focused: true,
                hidden: false,
                herdr: None,
                region_fd,
                config,
            },
            output,
        })
    }
}

impl Kiosk {
    /// Move or resize the region we own (a herdr pane moved): the kernel, the
    /// present origin, the surface, the output mode, and a configure to every
    /// window. Only when kiosk started with a region (the descriptor is held).
    pub fn set_region(&mut self, spec: RegionSpec) {
        let Some(fd) = self.backend.region_fd.as_ref() else {
            tracing::warn!("region change ignored: kiosk did not start with a region");
            return;
        };
        let (sw, sh) = self.backend.screen;
        let r = match spec {
            RegionSpec::Pixels(r) => {
                let Some(r) = r.clamp(sw, sh) else { return };
                if self.backend.region == Some(r) {
                    return;
                }
                if let Err(err) = set_kernel_region(fd, r) {
                    tracing::warn!("{err:#}");
                    return;
                }
                r
            }
            RegionSpec::Cells(c) => match set_kernel_region_cells(fd, c) {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!("{err:#}");
                    return;
                }
            },
        };
        let was_hidden = std::mem::take(&mut self.backend.hidden);
        if self.backend.region == Some(r) {
            if was_hidden {
                self.backend.age = 0;
                self.backend.pacer.damage();
                self.render();
            }
            return;
        }
        akuma_cli_wgpu::fb::set_present_origin(r.x, r.y);
        self.backend.region = Some(r);
        self.backend.config.width = r.w;
        self.backend.config.height = r.h;
        self.backend.surface.configure(self.backend.renderer.device(), &self.backend.config);
        let mode = OutputMode { size: (r.w as i32, r.h as i32).into(), refresh: (1000_000 / REFRESH.as_millis() as i32).max(1) };
        self.output.set_preferred(mode);
        self.output.change_current_state(Some(mode), None, None, None);
        self.backend.damage = OutputDamageTracker::from_output(&self.output);
        self.backend.age = 0;
        for w in self.windows.clone() {
            if let Some(t) = w.toplevel() {
                self.configure_fullscreen(t);
                t.send_configure();
            }
        }
        let p = self.pointer_location;
        self.pointer_location = (p.x.min(f64::from(r.w) - 1.0), p.y.min(f64::from(r.h) - 1.0)).into();
        tracing::info!(?r, "region changed");
        self.backend.pacer.damage();
        self.render();
    }

    /// Give the screen back to the console and stop presenting, until the next
    /// [`Kiosk::set_region`] (`akuma_fbdev::region::HIDDEN`).
    pub fn hide(&mut self) {
        if self.backend.hidden {
            return;
        }
        let Some(fd) = self.backend.region_fd.as_ref() else { return };
        let r = Region { x: u32::MAX, y: 0, w: 0, h: 0 };
        if let Err(err) = set_kernel_region(fd, r) {
            tracing::warn!("{err:#}");
            return;
        }
        self.backend.hidden = true;
        tracing::info!("region hidden");
    }

    /// Render and present if something changed and no "flip" is pending.
    pub fn render(&mut self) {
        if self.backend.hidden {
            return;
        }
        if self.backend.pacer.poll() != RenderDecision::Render {
            return;
        }
        self.popups.cleanup();
        self.backend.pacer.begin_render();
        self.backend.frame_start = Instant::now();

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
        let t_render = Instant::now();
        let result = {
            let backend = &mut self.backend;
            match backend.renderer.bind(&mut target) {
                Ok(mut fb) => backend
                    .damage
                    .render_output(&mut backend.renderer, &mut fb, backend.age, &elements, CLEAR_COLOR)
                    .map(|r| {
                        // What changed since the last present (age 1; the
                        // whole output at age 0): the present copies only that.
                        if let Some(rects) = r.damage {
                            akuma_cli_wgpu::fb::set_present_damage(rects.iter().map(|d| {
                                (d.loc.x.max(0) as u32, d.loc.y.max(0) as u32, d.size.w.max(0) as u32, d.size.h.max(0) as u32)
                            }));
                        }
                        (r.damage.is_some(), r.states)
                    })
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
        let t_present = Instant::now();
        self.backend.renderer.queue().present(texture);
        if let Some(st) = self.backend.stats.as_mut() {
            st.frame(t_present - t_render, t_present.elapsed(), self.backend.frame_start);
        }
        self.backend.age = 1;
        self.backend.pacer.frame_queued();
        self.arm_flip();
    }

    /// The fbdev stand-in for a vblank: one refresh after the **last vblank**.
    ///
    /// A fixed grid, as a display's is. Anchoring it to this frame's start
    /// instead added the client's render time to every period: the callback
    /// went at V0, the client committed at V0+X, and the next callback at
    /// V0+X+16 ms, so a 9 ms Chromium frame scrolled at 40 fps instead of 60.
    /// After an idle gap the grid point is in the past and the flip fires at
    /// once (one flip, no catch-up burst: each needs a new commit).
    fn arm_flip(&mut self) {
        if self.backend.flip_armed {
            return;
        }
        let due = (self.backend.last_flip + REFRESH).max(Instant::now());
        let timer = Timer::from_deadline(due);
        match self.loop_handle.insert_source(timer, move |_, _, state: &mut Kiosk| {
            state.backend.flip_armed = false;
            state.backend.last_flip = due;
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

/// Frame costs over a reporting window (`KIOSK_STATS=1`), logged every
/// [`FrameStats::EVERY`]: frames, render and present time (mean, max), the
/// interval between frame starts, and the renderer's pixel counters.
#[derive(Default)]
struct FrameStats {
    since: Option<Instant>,
    last_start: Option<Instant>,
    frames: u32,
    render: Duration,
    render_max: Duration,
    present: Duration,
    present_max: Duration,
    gap_max: Duration,
}

impl FrameStats {
    const EVERY: Duration = Duration::from_secs(2);

    fn frame(&mut self, render: Duration, present: Duration, start: Instant) {
        let since = *self.since.get_or_insert(start);
        if let Some(prev) = self.last_start {
            self.gap_max = self.gap_max.max(start - prev);
        }
        self.last_start = Some(start);
        self.frames += 1;
        self.render += render;
        self.render_max = self.render_max.max(render);
        self.present += present;
        self.present_max = self.present_max.max(present);
        if since.elapsed() >= Self::EVERY {
            let n = self.frames.max(1);
            let (import, copy, blend) = smithay_wgpu_renderer::stats::take();
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            tracing::info!(
                "frames {} in {:.1}s: render {:.2} ms (max {:.2}), present {:.2} ms (max {:.2}), max gap {:.1} ms; Mpx import {:.2} copy {:.2} blend {:.2}",
                self.frames,
                since.elapsed().as_secs_f64(),
                ms(self.render) / f64::from(n),
                ms(self.render_max),
                ms(self.present) / f64::from(n),
                ms(self.present_max),
                ms(self.gap_max),
                import as f64 / 1e6,
                copy as f64 / 1e6,
                blend as f64 / 1e6,
            );
            *self = Self { last_start: self.last_start, ..Self::default() };
        }
    }
}
