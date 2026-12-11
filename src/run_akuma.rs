//! `run` for the `akuma` backend: the DRM path's sequence (display, socket,
//! globals, seat, child, signal and pidfd sources, the guarded loop) with the
//! output on `/dev/fb0` through wgpu and input from the console tty and
//! `/dev/input/mouse0` — see [`crate::backend::fbdev`] and
//! [`crate::backend::akuma_input`].
//!
//! The compositor's lifetime is the child's, as upstream: when the browser
//! exits, the kiosk exits with its status, and closing `/dev/fb0` hands the
//! screen back to Akuma's console.

use std::os::fd::{AsFd, BorrowedFd};

use super::*;
use crate::backend::akuma_input::{Keys, Mouse, RawTty};
use crate::backend::akuma_herdr::{self, HerdrPane};
use crate::backend::fbdev::{FbBackend, Region, RegionSpec};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HerdrMode {
    /// `KIOSK_HERDR=1`: a herdr pane or an error.
    Required,
    /// Unset: the pane if we were started in one, else the whole screen.
    Auto,
    /// `KIOSK_HERDR=0`, or an explicit `KIOSK_REGION`.
    Off,
}

fn herdr_mode_from(kiosk_herdr: Option<&str>, region: Option<&str>) -> HerdrMode {
    match kiosk_herdr {
        Some("1") => HerdrMode::Required,
        Some("0") => HerdrMode::Off,
        _ if region.is_some_and(|r| !r.is_empty()) => HerdrMode::Off,
        _ => HerdrMode::Auto,
    }
}

fn herdr_mode() -> HerdrMode {
    let herdr = std::env::var("KIOSK_HERDR").ok();
    let region = std::env::var("KIOSK_REGION").ok();
    herdr_mode_from(herdr.as_deref(), region.as_deref())
}

/// The framebuffer to drive (`KIOSK_FB` overrides).
fn fb_path() -> String {
    std::env::var("KIOSK_FB").unwrap_or_else(|_| "/dev/fb0".into())
}

struct TtySource(RawTty);
impl AsFd for TtySource {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.fd()
    }
}

struct KeysSource(Keys);
impl AsFd for KeysSource {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.fd()
    }
}

struct MouseSource(Mouse);
impl AsFd for MouseSource {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.fd()
    }
}

/// Wayland's socket lives in `XDG_RUNTIME_DIR`; Akuma's init does not set one.
/// A private directory per compositor, because Akuma's `flock` does not
/// exclude (the proposal's Socket ownership row), so the lock file Smithay
/// takes would not keep two kiosks apart in a shared one.
fn ensure_runtime_dir() -> Result<()> {
    if std::env::var_os("XDG_RUNTIME_DIR").is_some() {
        return Ok(());
    }
    let dir = format!("/tmp/kiosk-runtime-{}", std::process::id());
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {dir}"))?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .with_context(|| format!("failed to restrict {dir}"))?;
    // SAFETY: single-threaded here: no other thread reads the environment yet.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &dir) };
    Ok(())
}

pub fn run(cli: &Cli, exit_key: Vec<cli::Binding>) -> Result<i32> {
    let path = fb_path();
    if cli.list_outputs {
        let fb = akuma_cli_wgpu::fb::FbDevice::open(&path).with_context(|| format!("failed to open {path}"))?;
        println!("{path}: {}x{} {} bpp ({})", fb.width, fb.height, fb.format.bits_per_pixel, fb.id);
        return Ok(0);
    }
    ensure_runtime_dir()?;

    let mut event_loop: EventLoop<Kiosk> = EventLoop::try_new().context("failed to create event loop")?;
    let loop_handle = event_loop.handle();

    // Constructed before any thread exists, registered last: see the DRM `run`.
    let signals =
        Signals::new(&[Signal::SIGTERM, Signal::SIGINT, Signal::SIGUSR1])
            .context("failed to register a signal handler")?;

    let display: Display<Kiosk> = Display::new().context("failed to create Wayland display")?;
    let display_handle = display.handle();

    let socket = ListeningSocketSource::new_auto().context("failed to bind a Wayland socket")?;
    let socket_name = socket.socket_name().to_string_lossy().into_owned();

    loop_handle
        .insert_source(socket, |stream, _, state: &mut Kiosk| {
            if let Err(err) = state.display_handle.insert_client(stream, Arc::new(ClientState::default())) {
                tracing::warn!(?err, "failed to accept client");
            }
        })
        .map_err(|err| anyhow::anyhow!("failed to register socket source: {err}"))?;

    loop_handle
        .insert_source(
            Generic::new(display, Interest::READ, CalloopMode::Level),
            |_, display, state: &mut Kiosk| {
                // SAFETY: the display is only ever dispatched from this callback.
                unsafe { display.get_mut() }.dispatch_clients(state)?;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| anyhow::anyhow!("failed to register display source: {err}"))?;

    // Take the framebuffer: from here the console is muted until we exit.
    // KIOSK_REGION=x,y,w,h: own only that rectangle of the screen; the console
    // draws the rest. KIOSK_HERDR=1: the rectangle is our herdr pane's, followed
    // as it moves (backend::akuma_herdr). Started from a herdr pane (HERDR_PANE_ID
    // set) that is the default, unless KIOSK_HERDR=0 or KIOSK_REGION says otherwise:
    // full screen under herdr hides herdr while the console still owns the
    // pointer (herdr's mouse tracking), so the kiosk would get no pointer at all.
    let herdr = match herdr_mode() {
        HerdrMode::Required => {
            Some(HerdrPane::from_env().context("KIOSK_HERDR=1 outside a herdr pane (no HERDR_PANE_ID)")?)
        }
        HerdrMode::Auto => HerdrPane::from_env(),
        HerdrMode::Off => None,
    };
    if herdr.is_some() {
        tracing::info!("in a herdr pane: drawing in the pane (KIOSK_HERDR=0 for the whole screen)");
    }
    let first = match &herdr {
        Some(h) => Some(h.query(akuma_herdr::tty_size()).context("herdr did not answer pane.layout")?),
        None => None,
    };
    let spec = match (first, std::env::var("KIOSK_REGION")) {
        (Some(p), _) => Some(RegionSpec::Cells(p.cells)),
        (None, Ok(s)) if !s.is_empty() => Some(RegionSpec::Pixels(
            Region::parse(&s).with_context(|| format!("KIOSK_REGION={s:?}: want x,y,w,h"))?,
        )),
        _ => None,
    };
    let init = FbBackend::init(&path, spec)?;
    let backend = init.backend;
    let output = init.output;

    let compositor_state = CompositorState::new::<Kiosk>(&display_handle);
    let xdg_shell_state = XdgShellState::new::<Kiosk>(&display_handle);
    let _xdg_decoration_state = XdgDecorationState::new::<Kiosk>(&display_handle);
    let shm_state = ShmState::new::<Kiosk>(&display_handle, Vec::new());
    // wp_viewporter: mpv's Wayland outputs refuse to start without it; the surface
    // render elements already apply a viewport's source and destination.
    let _viewporter_state = smithay::wayland::viewporter::ViewporterState::new::<Kiosk>(&display_handle);
    let _output_manager_state = OutputManagerState::new_with_xdg_output::<Kiosk>(&display_handle);
    let data_device_state = DataDeviceState::new::<Kiosk>(&display_handle);
    let _output_global = output.create_global::<Kiosk>(&display_handle);
    // No zwp_linux_dmabuf_v1: the renderer imports shared memory only, and a
    // client offered dmabuf would try it first.

    let mut seat_state = SeatState::new();
    let mut seat = seat_state.new_wl_seat(&display_handle, "seat0");
    seat.add_keyboard(Default::default(), 200, 25)
        .context("failed to create keyboard (is the XKB keymap at /usr/share/X11/xkb?)")?;

    let keys = Keys::open();
    let tty = RawTty::stdin();
    let mouse = Mouse::open();
    // KIOSK_CTL: scripted pointer input (backend::akuma_ctl); it needs a pointer
    // even on a machine with no touchpad.
    let ctl = std::env::var("KIOSK_CTL").ok().filter(|p| !p.is_empty());
    let pointer = (mouse.is_some() || ctl.is_some()).then(|| seat.add_pointer());
    let keyboard = match (&keys, &tty) {
        (Some(_), _) => "/dev/input/kbd0",
        (None, Some(_)) => "tty (decoded; no /dev/input/kbd0)",
        (None, None) => "none",
    };
    tracing::info!(keyboard, pointer = pointer.is_some(), "input");

    let use_tty_keys = keys.is_none();
    if let Some(keys) = keys {
        loop_handle
            .insert_source(
                Generic::new(KeysSource(keys), Interest::READ, CalloopMode::Level),
                |_, keys, state: &mut Kiosk| {
                    // SAFETY: only this callback touches the source.
                    state.read_keys(&mut unsafe { keys.get_mut() }.0);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| anyhow::anyhow!("failed to register the keyboard: {err}"))?;
    }
    if let Some(tty) = tty {
        loop_handle
            .insert_source(
                Generic::new(TtySource(tty), Interest::READ, CalloopMode::Level),
                move |_, tty, state: &mut Kiosk| {
                    // SAFETY: only this callback touches the source.
                    let tty = &mut unsafe { tty.get_mut() }.0;
                    if use_tty_keys {
                        let mut strokes = Vec::new();
                        tty.read_strokes(&mut strokes);
                        state.deliver_strokes(&strokes);
                    } else {
                        tty.discard();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| anyhow::anyhow!("failed to register the console: {err}"))?;
    }
    if let Some(mouse) = mouse {
        loop_handle
            .insert_source(
                Generic::new(MouseSource(mouse), Interest::READ, CalloopMode::Level),
                |_, mouse, state: &mut Kiosk| {
                    // SAFETY: only this callback touches the source.
                    state.read_mouse(&mut unsafe { mouse.get_mut() }.0);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| anyhow::anyhow!("failed to register the pointer: {err}"))?;
    }

    if let Some(path) = ctl {
        tracing::info!(%path, "scripted pointer input");
        let tick = std::time::Duration::from_millis(100);
        loop_handle
            .insert_source(Timer::from_duration(tick), move |_, _, state: &mut Kiosk| {
                state.poll_ctl(&path);
                TimeoutAction::ToDuration(tick)
            })
            .map_err(|err| anyhow::anyhow!("failed to register KIOSK_CTL: {err}"))?;
    }

    let herdr_handle = herdr.clone();
    if let Some(pane) = herdr {
        let mut last = first;
        loop_handle
            .insert_source(Timer::from_duration(akuma_herdr::POLL), move |_, _, state: &mut Kiosk| {
                if let Some(now) = pane.query(akuma_herdr::tty_size()) {
                    if !now.visible {
                        state.hide();
                    } else if state.backend.hidden || last.map(|l| l.cells) != Some(now.cells) {
                        state.set_region(RegionSpec::Cells(now.cells));
                    }
                    if last.map(|l| l.focused) != Some(now.focused) {
                        tracing::info!(focused = now.focused, "herdr pane focus");
                    }
                    state.backend.keys_focused = now.focused;
                    last = Some(now);
                }
                TimeoutAction::ToDuration(akuma_herdr::POLL)
            })
            .map_err(|err| anyhow::anyhow!("failed to register the herdr poll: {err}"))?;
    }

    let pointer_location = {
        let size = crate::state::size_of(&output);
        (size.w as f64 / 2.0, size.h as f64 / 2.0).into()
    };

    let mut state = Kiosk {
        display_handle: display_handle.clone(),
        compositor_state,
        xdg_shell_state,
        shm_state,
        seat_state,
        data_device_state,
        seat,
        pointer,
        cursor_status: CursorImageStatus::default_named(),
        cursor_hidden: false,
        pointer_location,
        exit_key,
        pressed_keys: HashSet::new(),
        last_input_time: 0,
        popups: PopupManager::default(),
        windows: Vec::new(),
        output,
        backend,
        start_time: Instant::now(),
        loop_signal: event_loop.get_signal(),
        loop_handle: loop_handle.clone(),
        retry_armed: false,
        consecutive_drops: 0,
        submit_failures: 0,
        popup_count: 0,
        exit_code: None,
    };
    state.backend.herdr = herdr_handle;

    let child = Arc::new(Mutex::new(ChildProcess::spawn(&cli.command, &socket_name)?));

    let wire_up = || -> Result<()> {
        let pidfd = child
            .lock()
            .unwrap()
            .pidfd()
            .try_clone_to_owned()
            .context("failed to duplicate the child pidfd")?;
        let child_for_source = Arc::clone(&child);
        loop_handle
            .insert_source(
                Generic::new(pidfd, Interest::READ, CalloopMode::Level),
                move |_, _, state: &mut Kiosk| {
                    let code = child_for_source.lock().unwrap().reap();
                    tracing::info!(code, "client exited; shutting down");
                    state.shutdown(code);
                    Ok(PostAction::Remove)
                },
            )
            .map_err(|err| anyhow::anyhow!("failed to register child watcher: {err}"))?;
        loop_handle
            .insert_source(signals, |event, _, state: &mut Kiosk| {
                let signal = event.signal();
                if signal == Signal::SIGUSR1 {
                    state.request_shot();
                    return;
                }
                tracing::info!(?signal, "shutting down on signal");
                state.shutdown(128 + signal as i32);
            })
            .map_err(|err| anyhow::anyhow!("failed to register signal source: {err}"))?;
        Ok(())
    };
    if let Err(err) = wire_up() {
        child.lock().unwrap().terminate();
        return Err(err);
    }

    tracing::info!(socket = %socket_name, output = %path, "compositor running");
    let loop_result = run_event_loop(&mut event_loop, &mut state);

    match child.lock() {
        Ok(mut child) => {
            child.terminate();
        }
        Err(err) => tracing::error!(?err, "child mutex poisoned; not signalling"),
    }
    if let Err(err) = loop_result {
        tracing::error!("{err:#}");
        if state.exit_code.is_none() {
            return Err(err);
        }
    }
    let code = state.exit_code.unwrap_or(0);
    tracing::info!(code, "shutting down");
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::{HerdrMode, herdr_mode_from};

    #[test]
    fn herdr_mode_defaults_to_the_pane_and_yields_to_explicit_settings() {
        assert_eq!(herdr_mode_from(None, None), HerdrMode::Auto);
        assert_eq!(herdr_mode_from(Some(""), Some("")), HerdrMode::Auto);
        assert_eq!(herdr_mode_from(Some("1"), None), HerdrMode::Required);
        assert_eq!(herdr_mode_from(Some("1"), Some("0,0,10,10")), HerdrMode::Required);
        assert_eq!(herdr_mode_from(Some("0"), None), HerdrMode::Off);
        assert_eq!(herdr_mode_from(None, Some("0,0,10,10")), HerdrMode::Off);
    }
}
