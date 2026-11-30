//! Akuma's input: `/dev/input/kbd0` for the keyboard, `/dev/input/mouse0` for
//! the pointer.
//!
//! **The keyboard** is `akuma_keys`' 8-byte records: every press and release as
//! an evdev code, which is what `wl_keyboard` wants (code + 8 is the XKB
//! keycode). The console tty still receives the same keys as bytes; while the
//! kiosk runs it drains and discards them, and flushes the tty on exit, so what
//! was typed into the browser is not then read by the shell.
//!
//! **Fallback, a kernel without `kbd0`:** the tty bytes are decoded back into
//! keys — each byte or escape sequence a synthetic press and release of the
//! US-layout key that types it, wrapped in Shift/Ctrl/Alt. It cannot express a
//! held key, a bare modifier, or a key the console does not encode.
//!
//! **The pointer** is `akuma_touchpad::ptp`'s 8-byte records: absolute panel
//! pixels, buttons, wheel steps, and stroke lifts (ignored: absolute motion has
//! nothing to reset).

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;

use akuma_touchpad::ptp::{EVENT_BYTES, kind};
use smithay::backend::input::{ButtonState, KeyState};
use smithay::input::keyboard::Keycode;

use crate::state::Kiosk;

// evdev key codes (linux/input-event-codes.h)
const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_LEFTALT: u32 = 56;
const KEY_SPACE: u32 = 57;
const KEY_F1: u32 = 59;
const KEY_HOME: u32 = 102;
const KEY_UP: u32 = 103;
const KEY_PAGEUP: u32 = 104;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DOWN: u32 = 108;
const KEY_PAGEDOWN: u32 = 109;
const KEY_INSERT: u32 = 110;
const KEY_DELETE: u32 = 111;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// One key as the client should see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stroke {
    pub key: u32,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Stroke {
    const fn key(key: u32) -> Stroke {
        Stroke { key, shift: false, ctrl: false, alt: false }
    }
    const fn shifted(key: u32) -> Stroke {
        Stroke { key, shift: true, ctrl: false, alt: false }
    }
}

/// The US-layout key that types `c`.
fn ascii(c: u8) -> Option<Stroke> {
    const ROW_Q: &[u8] = b"qwertyuiop";
    const ROW_A: &[u8] = b"asdfghjkl";
    const ROW_Z: &[u8] = b"zxcvbnm";
    let lower = c.to_ascii_lowercase();
    let letter = |row: &[u8], first: u32| row.iter().position(|&b| b == lower).map(|i| first + i as u32);
    if c.is_ascii_alphabetic() {
        let key = letter(ROW_Q, 16).or_else(|| letter(ROW_A, 30)).or_else(|| letter(ROW_Z, 44))?;
        return Some(Stroke { key, shift: c.is_ascii_uppercase(), ctrl: false, alt: false });
    }
    let plain = |k| Some(Stroke::key(k));
    let shift = |k| Some(Stroke::shifted(k));
    match c {
        b'1'..=b'9' => plain(2 + (c - b'1') as u32),
        b'0' => plain(11),
        b'!' => shift(2),
        b'@' => shift(3),
        b'#' => shift(4),
        b'$' => shift(5),
        b'%' => shift(6),
        b'^' => shift(7),
        b'&' => shift(8),
        b'*' => shift(9),
        b'(' => shift(10),
        b')' => shift(11),
        b'-' => plain(12),
        b'_' => shift(12),
        b'=' => plain(13),
        b'+' => shift(13),
        b'[' => plain(26),
        b'{' => shift(26),
        b']' => plain(27),
        b'}' => shift(27),
        b';' => plain(39),
        b':' => shift(39),
        b'\'' => plain(40),
        b'"' => shift(40),
        b'`' => plain(41),
        b'~' => shift(41),
        b'\\' => plain(43),
        b'|' => shift(43),
        b',' => plain(51),
        b'<' => shift(51),
        b'.' => plain(52),
        b'>' => shift(52),
        b'/' => plain(53),
        b'?' => shift(53),
        b' ' => plain(KEY_SPACE),
        _ => None,
    }
}

/// Decode a chunk of console bytes into key strokes.
///
/// A chunk is what one `read` returned. The keyboard drivers queue a whole
/// escape sequence at once, so a lone `ESC` at the end of a chunk is the Escape
/// key and `ESC` + printable is Alt + that key.
pub fn decode(bytes: &[u8], out: &mut Vec<Stroke>) {
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        match b {
            0x1b => {
                match bytes.get(i) {
                    None => out.push(Stroke::key(KEY_ESC)),
                    Some(b'[') | Some(b'O') => {
                        let intro = bytes[i];
                        i += 1;
                        // parameters, then one final byte in 0x40..=0x7e
                        let start = i;
                        while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                            i += 1;
                        }
                        let Some(&fin) = bytes.get(i) else { break };
                        i += 1;
                        if let Some(s) = csi(intro, &bytes[start..i - 1], fin) {
                            out.push(s);
                        }
                    }
                    Some(&c) => {
                        i += 1;
                        let mut s = match c {
                            0x1b => Some(Stroke::key(KEY_ESC)),
                            _ => single(c),
                        };
                        if let Some(s) = s.as_mut() {
                            s.alt = true;
                        }
                        out.extend(s);
                    }
                }
            }
            _ => out.extend(single(b)),
        }
    }
}

fn single(b: u8) -> Option<Stroke> {
    match b {
        b'\r' | b'\n' => Some(Stroke::key(KEY_ENTER)),
        b'\t' => Some(Stroke::key(KEY_TAB)),
        0x7f | 0x08 => Some(Stroke::key(KEY_BACKSPACE)),
        0x00 => Some(Stroke { ctrl: true, ..Stroke::key(KEY_SPACE) }),
        0x01..=0x1a => {
            let mut s = ascii(b'a' + (b - 1))?;
            s.ctrl = true;
            Some(s)
        }
        0x1c => Some(Stroke { ctrl: true, ..Stroke::key(43) }),
        0x1d => Some(Stroke { ctrl: true, ..Stroke::key(27) }),
        0x20..=0x7e => ascii(b),
        _ => None,
    }
}

fn csi(intro: u8, params: &[u8], fin: u8) -> Option<Stroke> {
    // xterm modifier parameter: `1;m` with m-1 = shift(1) | alt(2) | ctrl(4)
    let mut fields = params.split(|&c| c == b';');
    let first: u32 = fields.next().and_then(|f| std::str::from_utf8(f).ok()?.parse().ok()).unwrap_or(1);
    let modbits: u32 = fields
        .next()
        .and_then(|f| std::str::from_utf8(f).ok()?.parse().ok())
        .map_or(0, |m: u32| m.saturating_sub(1));
    let key = match (intro, fin) {
        (_, b'A') => KEY_UP,
        (_, b'B') => KEY_DOWN,
        (_, b'C') => KEY_RIGHT,
        (_, b'D') => KEY_LEFT,
        (_, b'H') => KEY_HOME,
        (_, b'F') => KEY_END,
        (b'O', b'P'..=b'S') => KEY_F1 + (fin - b'P') as u32,
        (b'[', b'Z') => return Some(Stroke::shifted(KEY_TAB)),
        (b'[', b'~') => match first {
            1 | 7 => KEY_HOME,
            2 => KEY_INSERT,
            3 => KEY_DELETE,
            4 | 8 => KEY_END,
            5 => KEY_PAGEUP,
            6 => KEY_PAGEDOWN,
            // F5..F10 (15, 17..21)
            15 => KEY_F1 + 4,
            17..=21 => KEY_F1 + 5 + (first - 17),
            _ => return None,
        },
        _ => return None,
    };
    Some(Stroke { key, shift: modbits & 1 != 0, alt: modbits & 2 != 0, ctrl: modbits & 4 != 0 })
}

/// `/dev/input/kbd0`, non-blocking.
pub struct Keys {
    file: File,
}

impl Keys {
    /// `None` on a kernel without the node, or a machine with no keyboard.
    pub fn open() -> Option<Keys> {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/input/kbd0")
            .ok()
            .map(|file| Keys { file })
    }

    pub fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}

/// The console in raw mode for as long as this lives.
pub struct RawTty {
    fd: std::os::fd::OwnedFd,
    saved: Option<libc::termios>,
}

impl RawTty {
    /// Put stdin in raw mode (no echo, no line editing, no signals: Ctrl-C is
    /// a key for the client) and non-blocking. Not a tty: no keyboard.
    pub fn stdin() -> Option<RawTty> {
        let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
        let raw = fd.as_raw_fd();
        // SAFETY: termios is plain data; tcgetattr fills it.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(raw, &mut t) } != 0 {
            return None;
        }
        let saved = t;
        unsafe { libc::cfmakeraw(&mut t) };
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(raw, libc::TCSANOW, &t) } != 0 {
            return None;
        }
        unsafe {
            let fl = libc::fcntl(raw, libc::F_GETFL);
            libc::fcntl(raw, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Some(RawTty { fd, saved: Some(saved) })
    }

    pub fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Read and drop whatever is waiting (the keys arrive through `kbd0`).
    pub fn discard(&mut self) {
        let mut buf = [0u8; 256];
        // SAFETY: reading into a stack buffer of its stated length.
        while unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }

    /// Whatever is waiting, decoded.
    pub fn read_strokes(&mut self, out: &mut Vec<Stroke>) {
        let mut buf = [0u8; 256];
        // SAFETY: reading into a stack buffer of its stated length.
        let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            decode(&buf[..n as usize], out);
        }
    }
}

impl Drop for RawTty {
    fn drop(&mut self) {
        if let Some(t) = self.saved.take() {
            // SAFETY: plain calls on our own fd: drop unread input, restore the
            // attributes read in `stdin`.
            unsafe {
                libc::tcflush(self.fd.as_raw_fd(), libc::TCIFLUSH);
                libc::tcsetattr(self.fd.as_raw_fd(), libc::TCSANOW, &t);
            }
        }
    }
}

/// `/dev/input/mouse0`, non-blocking.
pub struct Mouse {
    file: File,
    /// `MOVE` is the finger's absolute pad position: the pointer moves by its
    /// travel within a stroke, and a new stroke (after `LIFT`) only anchors
    /// (`akuma_touchpad::stroke`, the console's rule too). Taking `MOVE` as an
    /// absolute position snapped the pointer to wherever the finger landed.
    stroke: akuma_touchpad::stroke::Stroke,
}

impl Mouse {
    /// `None` when the machine has no pointer device (QEMU without one, a
    /// box whose touchpad driver did not come up).
    pub fn open() -> Option<Mouse> {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/input/mouse0")
            .ok()
            .map(|file| Mouse { file, stroke: akuma_touchpad::stroke::Stroke::new() })
    }

    pub fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}

/// A clock for event timestamps, in milliseconds.
fn now_ms(state: &Kiosk) -> u32 {
    state.start_time.elapsed().as_millis() as u32
}

impl Kiosk {
    /// Deliver strokes as press/release pairs, modifiers around the key.
    pub fn deliver_strokes(&mut self, strokes: &[Stroke]) {
        if !self.backend.pacer.is_active() {
            return;
        }
        let code = |k: u32| Keycode::new(k + 8);
        for s in strokes {
            let t = now_ms(self);
            let mods: Vec<u32> = [(s.ctrl, KEY_LEFTCTRL), (s.shift, KEY_LEFTSHIFT), (s.alt, KEY_LEFTALT)]
                .into_iter()
                .filter_map(|(on, k)| on.then_some(k))
                .collect();
            for &m in &mods {
                self.key_raw(code(m), KeyState::Pressed, t);
            }
            self.key_raw(code(s.key), KeyState::Pressed, t);
            self.key_raw(code(s.key), KeyState::Released, t);
            for &m in mods.iter().rev() {
                self.key_raw(code(m), KeyState::Released, t);
            }
            if self.exit_code.is_some() {
                return;
            }
        }
    }

    /// Drain `/dev/input/kbd0` and deliver each transition.
    pub fn read_keys(&mut self, keys: &mut Keys) {
        let mut buf = [0u8; akuma_keys::EVENT_BYTES * 32];
        loop {
            let n = match keys.file.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            if self.backend.pacer.is_active() {
                for r in buf[..n].chunks_exact(akuma_keys::EVENT_BYTES) {
                    let Some(ev) = akuma_keys::decode(r.try_into().unwrap()) else { continue };
                    // In an unfocused herdr pane the key is someone else's; a
                    // release still goes through so nothing stays held.
                    if ev.down && !self.backend.keys_focused {
                        continue;
                    }
                    let state = if ev.down { KeyState::Pressed } else { KeyState::Released };
                    let t = now_ms(self);
                    self.key_raw(Keycode::new(u32::from(ev.code) + 8), state, t);
                    if self.exit_code.is_some() {
                        return;
                    }
                }
            }
            if n < buf.len() {
                return;
            }
        }
    }

    /// Drain `/dev/input/mouse0` and deliver what it held.
    pub fn read_mouse(&mut self, mouse: &mut Mouse) {
        let mut buf = [0u8; EVENT_BYTES * 64];
        loop {
            let n = match mouse.file.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            for r in buf[..n].chunks_exact(EVENT_BYTES) {
                let t = now_ms(self);
                let le16 = |at: usize| u16::from_le_bytes([r[at], r[at + 1]]);
                match r[0] {
                    kind::MOVE => {
                        if let Some((dx, dy)) = mouse.stroke.moved(le16(4).into(), le16(6).into()) {
                            self.cursor_hidden = false;
                            let delta: smithay::utils::Point<f64, smithay::utils::Logical> = (f64::from(dx), f64::from(dy)).into();
                            let at = self.pointer_location + delta;
                            self.move_pointer(at, t);
                        }
                    }
                    // The console moved the pointer over our region (herdr has
                    // mouse reporting on and routes it to us): where it is, not
                    // how far the finger went.
                    kind::LEAVE => {
                        self.cursor_hidden = true;
                        self.backend.pacer.damage();
                    }
                    kind::ABS => {
                        self.cursor_hidden = false;
                        let at: smithay::utils::Point<f64, smithay::utils::Logical> =
                            (f64::from(le16(4)), f64::from(le16(6))).into();
                        mouse.stroke.lift();
                        self.move_pointer(at, t);
                    }
                    kind::LIFT => mouse.stroke.lift(),
                    kind::BUTTON => {
                        let button = match r[1] {
                            0 => BTN_LEFT,
                            1 => BTN_RIGHT,
                            _ => BTN_MIDDLE,
                        };
                        let st = if r[2] != 0 { ButtonState::Pressed } else { ButtonState::Released };
                        if r[2] != 0 && !self.backend.keys_focused {
                            if let Some(h) = &self.backend.herdr {
                                h.focus();
                                self.backend.keys_focused = true;
                            }
                        }
                        self.button_raw(button, st, t);
                    }
                    kind::WHEEL => {
                        let (dx, dy) = (le16(4) as i16 as i32, le16(6) as i16 as i32);
                        // REL_WHEEL: +1 is up; Wayland's vertical axis is positive down
                        self.wheel_raw(dx * 120, -dy * 120, t);
                    }
                    _ => {}
                }
            }
            if n < buf.len() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strokes(bytes: &[u8]) -> Vec<Stroke> {
        let mut v = Vec::new();
        decode(bytes, &mut v);
        v
    }

    #[test]
    fn letters_digits_and_shifted_symbols() {
        assert_eq!(strokes(b"aZ1!"), vec![
            Stroke::key(30),
            Stroke::shifted(44),
            Stroke::key(2),
            Stroke::shifted(2),
        ]);
    }

    #[test]
    fn control_bytes_are_ctrl_letters_except_the_editing_keys() {
        assert_eq!(strokes(b"\x03"), vec![Stroke { ctrl: true, ..Stroke::key(46) }]);
        assert_eq!(strokes(b"\r\t\x7f"), vec![Stroke::key(KEY_ENTER), Stroke::key(KEY_TAB), Stroke::key(KEY_BACKSPACE)]);
    }

    #[test]
    fn escape_sequences_are_navigation_keys() {
        assert_eq!(strokes(b"\x1b[A\x1b[3~\x1bOH"), vec![Stroke::key(KEY_UP), Stroke::key(KEY_DELETE), Stroke::key(KEY_HOME)]);
        assert_eq!(strokes(b"\x1b[1;5C"), vec![Stroke { ctrl: true, ..Stroke::key(KEY_RIGHT) }]);
    }

    #[test]
    fn a_lone_escape_is_the_key_and_escape_letter_is_alt() {
        assert_eq!(strokes(b"\x1b"), vec![Stroke::key(KEY_ESC)]);
        assert_eq!(strokes(b"\x1bf"), vec![Stroke { alt: true, ..Stroke::key(33) }]);
    }
}
