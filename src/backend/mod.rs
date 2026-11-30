//! Backend: device discovery, DRM/KMS output, and libinput forwarding — or, with
//! the `akuma` feature, Akuma's `/dev/fb0` through a wgpu software renderer.

#[cfg(all(feature = "drm", feature = "akuma"))]
compile_error!("features `drm` and `akuma` are exclusive; build akuma with --no-default-features");
#[cfg(not(any(feature = "drm", feature = "akuma")))]
compile_error!("enable a backend: `drm` (default) or `akuma`");

#[cfg(feature = "drm")]
pub mod discovery;
#[cfg(feature = "drm")]
pub mod drm;
#[cfg(feature = "akuma")]
pub mod fbdev;
#[cfg(feature = "akuma")]
pub mod akuma_input;
#[cfg(feature = "akuma")]
pub mod akuma_ctl;
#[cfg(feature = "akuma")]
pub mod akuma_herdr;
pub mod input;

/// The renderer every surface is drawn with.
#[cfg(feature = "drm")]
pub type RendererImpl = smithay::backend::renderer::gles::GlesRenderer;
#[cfg(feature = "akuma")]
pub type RendererImpl = smithay_wgpu_renderer::WgpuRenderer;

/// The output backend `Kiosk` owns.
#[cfg(feature = "drm")]
pub type Backend = drm::DrmBackend;
#[cfg(feature = "akuma")]
pub type Backend = fbdev::FbBackend;
