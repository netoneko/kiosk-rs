//! `KIOSK_HERDR=1`: kiosk inside a herdr pane (`proposals/KIOSK_RS_FRAMEBUFFER.md`
//! step 2). herdr draws the terminal on Akuma's console; kiosk owns only its
//! pane's rectangle of `/dev/fb0` and follows it.
//!
//! - **Where:** herdr's socket API (`pane.layout`, newline-delimited JSON on
//!   `$HERDR_SOCKET_PATH`) gives the pane's rect in cells, and the pane's content
//!   starts one column and two rows inside it (its border and title, measured on
//!   herdr 0.9.5). The pane's own tty says how many cells the content is. Akuma
//!   converts cells to pixels with its console grid (`AKUMA_FBIO_SET_REGION_CELLS`):
//!   only the kernel knows that grid's origin and cell size.
//! - **When:** every [`POLL`], so a split, a resize or a zoom moves Chromium.
//! - **Keys:** `/dev/input/kbd0` carries every key whoever has focus, so keys
//!   reach Chromium only while herdr says our pane is focused.
//! - **Visible:** a pane in a tab that is not on screen still has a rect;
//!   `tab.get` on the pane's tab says whether it is the one shown. Hidden, kiosk
//!   gives the screen back to the console and stops presenting.
//!
//! The socket is spoken directly rather than through the `herdr` CLI: on Akuma
//! a 30 MB exec twice a second is not free (FUTURE_WORK F2).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// How often the pane's layout is read.
pub const POLL: Duration = Duration::from_millis(500);

/// Content offset inside a pane's rect, in cells: `(columns, rows)`.
const CONTENT_OFFSET: (u32, u32) = (1, 2);

/// Our pane, and where to ask about it.
#[derive(Clone)]
pub struct HerdrPane {
    socket: String,
    pane_id: String,
}

/// What one poll learned: the content's cells (`col, row, cols, rows`) and focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneState {
    pub cells: [u32; 4],
    pub focused: bool,
    pub visible: bool,
}

impl HerdrPane {
    /// From the pane's environment; `None` outside herdr.
    pub fn from_env() -> Option<HerdrPane> {
        let pane_id = std::env::var("HERDR_PANE_ID").ok().filter(|s| !s.is_empty())?;
        let socket = std::env::var("HERDR_SOCKET_PATH").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
            format!("{home}/.config/herdr/herdr.sock")
        });
        Some(HerdrPane { socket, pane_id })
    }

    /// Ask herdr where our pane is; `content` is the pane tty's `(cols, rows)`.
    pub fn query(&self, content: Option<(u32, u32)>) -> Option<PaneState> {
        let layout = self.call("pane.layout", "pane_id", &self.pane_id)?;
        let (rect, focused) = pane_rect(&layout, &self.pane_id)?;
        let visible = match field(&layout, "tab_id") {
            Some(tab) => self.call("tab.get", "tab_id", tab).is_some_and(|t| t.contains("\"focused\":true")),
            None => true,
        };
        Some(PaneState { cells: content_cells(rect, content), focused: focused && visible, visible })
    }

    /// Focus our pane: a click inside it is the user choosing it, and herdr
    /// never sees that click (the pointer over the region is ours).
    pub fn focus(&self) {
        let _ = self.call("pane.focus", "pane_id", &self.pane_id);
    }

    /// One request, one line of answer.
    fn call(&self, method: &str, key: &str, value: &str) -> Option<String> {
        let mut s = UnixStream::connect(&self.socket).ok()?;
        s.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
        s.set_write_timeout(Some(Duration::from_millis(300))).ok()?;
        let req = format!("{{\"id\":\"kiosk\",\"method\":\"{method}\",\"params\":{{\"{key}\":\"{value}\"}}}}\n");
        s.write_all(req.as_bytes()).ok()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).ok()?;
        line.contains("\"result\"").then_some(line)
    }
}

/// The content's cells from the pane's rect `[x, y, w, h]`.
pub fn content_cells(rect: [u32; 4], content: Option<(u32, u32)>) -> [u32; 4] {
    let (dx, dy) = CONTENT_OFFSET;
    let (cols, rows) = content.unwrap_or((rect[2].saturating_sub(dx + 2), rect[3].saturating_sub(dy)));
    [rect[0] + dx, rect[1] + dy, cols, rows]
}

/// `pane.layout`'s answer to our pane's `[x, y, width, height]` and `focused`.
/// A scan rather than a JSON parser: the object is flat and the fields are named.
pub fn pane_rect(json: &str, pane_id: &str) -> Option<([u32; 4], bool)> {
    let key = format!("\"pane_id\":\"{pane_id}\"");
    let at = json.find(&key)?;
    // The pane's object: back to its `{`, forward to the `}` after its rect.
    let start = json[..at].rfind('{')?;
    let rect_at = start + json[start..].find("\"rect\":{")?;
    let end = rect_at + json[rect_at..].find('}')? + 1;
    let obj = &json[start..=end.min(json.len() - 1)];
    let rect = &json[rect_at..end];
    let num = |name: &str| -> Option<u32> {
        let k = format!("\"{name}\":");
        let i = rect.find(&k)? + k.len();
        let digits: String = rect[i..].chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    let focused = obj.contains("\"focused\":true");
    Some(([num("x")?, num("y")?, num("width")?, num("height")?], focused))
}

/// The first string field `name` in `json`.
pub fn field<'a>(json: &'a str, name: &str) -> Option<&'a str> {
    let k = format!("\"{name}\":\"");
    let at = json.find(&k)? + k.len();
    json[at..].split('"').next()
}

/// The pane tty's `(cols, rows)`.
pub fn tty_size() -> Option<(u32, u32)> {
    // SAFETY: TIOCGWINSZ writes one `winsize` into `ws`.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) };
    (rc == 0 && ws.ws_col > 0 && ws.ws_row > 0).then(|| (u32::from(ws.ws_col), u32::from(ws.ws_row)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: &str = r#"{"id":"k1","result":{"type":"pane_layout","layout":{"workspace_id":"w1","tab_id":"w1:t1","zoomed":false,"area":{"x":0,"y":0,"width":100,"height":39},"focused_pane_id":"w1:p1","panes":[{"pane_id":"w1:p1","focused":true,"rect":{"x":0,"y":0,"width":50,"height":39}},{"pane_id":"w1:p2","focused":false,"rect":{"x":50,"y":0,"width":50,"height":39}}],"splits":[]}}}"#;

    #[test]
    fn finds_our_pane() {
        assert_eq!(pane_rect(LAYOUT, "w1:p2"), Some(([50, 0, 50, 39], false)));
        assert_eq!(pane_rect(LAYOUT, "w1:p1"), Some(([0, 0, 50, 39], true)));
        assert_eq!(pane_rect(LAYOUT, "w1:p9"), None);
        // the other field order the CLI prints
        let cli = r#"{"panes":[{"focused":false,"pane_id":"w1:p2","rect":{"height":39,"width":50,"x":50,"y":0}}]}"#;
        assert_eq!(pane_rect(cli, "w1:p2"), Some(([50, 0, 50, 39], false)));
    }

    #[test]
    fn tab_of_the_layout() {
        assert_eq!(field(LAYOUT, "tab_id"), Some("w1:t1"));
        assert_eq!(field(LAYOUT, "nope"), None);
    }

    #[test]
    fn content_is_inside_the_border() {
        // measured: a 50x39 pane at x=50 has a 47x37 tty starting at (51, 2)
        assert_eq!(content_cells([50, 0, 50, 39], Some((47, 37))), [51, 2, 47, 37]);
        assert_eq!(content_cells([50, 0, 50, 39], None), [51, 2, 47, 37]);
    }
}
