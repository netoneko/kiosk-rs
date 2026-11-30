//! `KIOSK_CTL=<path>`: scripted pointer input, for testing the compositor's
//! pointer path on a machine with nobody at the touchpad.
//!
//! Every 100 ms the compositor looks for the file; if it is there, it reads it,
//! removes it, and runs its lines in order. Write a batch atomically
//! (`printf ... > $KIOSK_CTL.new && mv $KIOSK_CTL.new $KIOSK_CTL`). A plain file
//! rather than a FIFO, so it needs nothing of the kernel beyond rename.
//!
//! | line | effect |
//! |---|---|
//! | `move X Y` | pointer to output pixel (X, Y) |
//! | `click [left\|right\|middle]` | press and release (default left) |
//! | `down [button]`, `up [button]` | one half of a click |
//! | `wheel DY` | DY detents, positive down |
//! | `shot` | the `SIGUSR1` screenshot |
//! | `region X Y W H` | move/resize the owned region (only under `KIOSK_REGION`) |
//!
//! Events go through the same `move_pointer`/`button_raw`/`wheel_raw` as
//! `/dev/input/mouse0`'s records, so a scripted click and a touchpad tap differ
//! only in where they were read. Unknown lines are logged and skipped.

use smithay::backend::input::ButtonState;

use crate::state::Kiosk;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ctl {
    Move(f64, f64),
    Button(u32, bool),
    Wheel(i32),
    Shot,
    Region(crate::backend::fbdev::Region),
}

fn button(word: Option<&str>) -> Option<u32> {
    match word {
        None | Some("left") => Some(BTN_LEFT),
        Some("right") => Some(BTN_RIGHT),
        Some("middle") => Some(BTN_MIDDLE),
        _ => None,
    }
}

/// One line to the events it means (a click is two), or `None` if malformed.
pub fn parse(line: &str, out: &mut Vec<Ctl>) -> Option<()> {
    let mut w = line.split_whitespace();
    match w.next()? {
        "move" => {
            let x = w.next()?.parse().ok()?;
            let y = w.next()?.parse().ok()?;
            out.push(Ctl::Move(x, y));
        }
        "click" => {
            let b = button(w.next())?;
            out.extend([Ctl::Button(b, true), Ctl::Button(b, false)]);
        }
        "down" => out.push(Ctl::Button(button(w.next())?, true)),
        "up" => out.push(Ctl::Button(button(w.next())?, false)),
        "wheel" => out.push(Ctl::Wheel(w.next()?.parse().ok()?)),
        "shot" => out.push(Ctl::Shot),
        "region" => {
            let rest: Vec<&str> = w.by_ref().collect();
            out.push(Ctl::Region(crate::backend::fbdev::Region::parse(&rest.join(" "))?));
        }
        _ => return None,
    }
    w.next().is_none().then_some(())
}

impl Kiosk {
    /// The timer's tick: run the control file if one is waiting.
    pub fn poll_ctl(&mut self, path: &str) {
        let Ok(text) = std::fs::read_to_string(path) else { return };
        let _ = std::fs::remove_file(path);
        let mut evs = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            if parse(line, &mut evs).is_none() {
                tracing::warn!(line, "kiosk ctl: not understood");
            }
        }
        for ev in evs {
            let t = self.start_time.elapsed().as_millis() as u32;
            tracing::info!(?ev, "kiosk ctl");
            match ev {
                Ctl::Move(x, y) => self.move_pointer((x, y).into(), t),
                Ctl::Button(b, down) => {
                    let st = if down { ButtonState::Pressed } else { ButtonState::Released };
                    self.button_raw(b, st, t);
                }
                Ctl::Wheel(dy) => self.wheel_raw(0, dy * 120, t),
                Ctl::Shot => self.request_shot(),
                Ctl::Region(r) => self.set_region(crate::backend::fbdev::RegionSpec::Pixels(r)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: &str) -> Option<Vec<Ctl>> {
        let mut v = Vec::new();
        parse(line, &mut v).map(|()| v)
    }

    #[test]
    fn lines() {
        assert_eq!(p("move 10 20.5"), Some(vec![Ctl::Move(10.0, 20.5)]));
        assert_eq!(p("click"), Some(vec![Ctl::Button(BTN_LEFT, true), Ctl::Button(BTN_LEFT, false)]));
        assert_eq!(p("click right"), Some(vec![Ctl::Button(BTN_RIGHT, true), Ctl::Button(BTN_RIGHT, false)]));
        assert_eq!(p("down middle"), Some(vec![Ctl::Button(BTN_MIDDLE, true)]));
        assert_eq!(p("wheel -3"), Some(vec![Ctl::Wheel(-3)]));
        assert_eq!(p("shot"), Some(vec![Ctl::Shot]));
        let r = crate::backend::fbdev::Region { x: 960, y: 40, w: 960, h: 1160 };
        assert_eq!(p("region 960 40 960 1160"), Some(vec![Ctl::Region(r)]));
        assert_eq!(p("region 1 2 3"), None);
        assert_eq!(p("region 1 2 0 4"), None);
    }

    #[test]
    fn malformed_lines_are_refused() {
        assert_eq!(p("move 10"), None);
        assert_eq!(p("click thumb"), None);
        assert_eq!(p("shot now"), None);
        assert_eq!(p("jump"), None);
    }
}
