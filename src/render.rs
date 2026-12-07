//! Fitting an image to the cell grid and putting it on a terminal.

use std::time::Duration;

use crate::kitty::{self, Place, Shm, Source};
use crate::media::{self, Loaded, Pixels};
use crate::term::{self, Size, Term};

#[derive(Clone, Copy, Debug)]
pub struct Fit {
    pub cols: u16,
    pub rows: u16,
    /// Height is the binding side. Only that side is sent to the terminal,
    /// which derives the other from the image's true aspect, so a misreported
    /// cell size can't distort the picture; `cols`/`rows` estimate the rest.
    pub by_height: bool,
}

/// The largest cell box for a `w`×`h` image inside `max_cols`×`max_rows`,
/// keeping its aspect and never enlarging it past its natural size.
pub fn fit(w: u32, h: u32, size: &Size, max_cols: u16, max_rows: u16) -> Fit {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    let by_w = max_cols as f32 * size.cell_w / w;
    let by_h = max_rows as f32 * size.cell_h / h;
    let by_height = by_h < by_w && by_h < 1.0;
    let scale = 1f32.min(by_w).min(by_h);
    let (c, r) = (w * scale / size.cell_w, h * scale / size.cell_h);
    // Terminals round the derived side up; match them for layout.
    let (c, r) = if by_height {
        (c.ceil(), r.round())
    } else {
        (c.round(), r.ceil())
    };
    Fit {
        cols: (c as u16).clamp(1, max_cols.max(1)),
        rows: (r as u16).clamp(1, max_rows.max(1)),
        by_height,
    }
}

/// Pixel box worth decoding for a cell box. Terminals that report cells in
/// points (small cells) sit on HiDPI screens, so ask for twice the pixels.
pub fn pixel_box(size: &Size, cols: u16, rows: u16) -> (u32, u32) {
    let dpr = if size.cell_h < 24.0 { 2.0 } else { 1.0 };
    (
        (cols as f32 * size.cell_w * dpr).ceil() as u32,
        (rows as f32 * size.cell_h * dpr).ceil() as u32,
    )
}

pub enum Status {
    /// The terminal acknowledged the image.
    Ok,
    /// Sent, but the terminal can't or won't tell us (tmux, `--tty`).
    Unverified,
    Failed(String),
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Status::Ok => f.write_str("terminal OK"),
            Status::Unverified => f.write_str("sent, unverified"),
            Status::Failed(e) => write!(f, "failed: {e}"),
        }
    }
}

/// Upload and place `img` in `fit` cells. With `at` (0-based col, row) the
/// image goes there and the cursor stays put; without it, it goes at the
/// cursor and the cursor ends on the line below. Returns the image id.
pub fn draw(term: &Term, img: &Loaded, fit: Fit, at: Option<(u16, u16)>) -> (u32, Status) {
    let id = kitty::new_id();
    // Local terminals read files and shared memory themselves; fall back to
    // sending bytes in-band if they refuse, or if they're on another machine.
    let mut inband = term.remote;
    loop {
        let (status, retry) = attempt(term, img, fit, at, id, inband);
        match status {
            Status::Failed(_) if retry && !inband => inband = true,
            s => return (id, s),
        }
    }
}

/// One try. Returns the status and whether an in-band retry could help.
fn attempt(
    term: &Term,
    img: &Loaded,
    fit: Fit,
    at: Option<(u16, u16)>,
    id: u32,
    inband: bool,
) -> (Status, bool) {
    let mut out = Vec::new();
    if let Some((x, y)) = at {
        out.extend_from_slice(format!("\x1b[{};{}H", y + 1, x + 1).as_bytes());
    }
    // Placeholders need the whole grid; otherwise send only the binding side.
    let (cols, rows) = match (term.tmux, fit.by_height) {
        (true, _) => (Some(fit.cols), Some(fit.rows)),
        (false, true) => (None, Some(fit.rows)),
        (false, false) => (Some(fit.cols), None),
    };
    let place = Place {
        cols,
        rows,
        virt: term.tmux,
        keep_cursor: at.is_some() || term.tmux,
    };
    let quiet = !term.replies;

    // Keep any shared memory alive until the terminal has answered.
    let mut _shm = None;
    let png;
    let src = match (&img.pixels, inband) {
        (Pixels::PngFile(p), false) => Source::File(p),
        (Pixels::PngFile(p), true) => match std::fs::read(p) {
            Ok(b) => {
                png = b;
                Source::Inline(&png)
            }
            Err(e) => return (Status::Failed(format!("{}: {e}", p.display())), false),
        },
        (Pixels::Png(b), true) => Source::Inline(b),
        (Pixels::Rgba(b), true) => match media::encode_png(b, img.w, img.h) {
            Ok(b) => {
                png = b;
                Source::Inline(&png)
            }
            Err(e) => return (Status::Failed(e), false),
        },
        // Shared memory needs a reply to know when it's safe to unlink.
        (Pixels::Png(_) | Pixels::Rgba(_), false) if !term.replies => {
            return attempt(term, img, fit, at, id, true);
        }
        (Pixels::Png(b) | Pixels::Rgba(b), false) => match Shm::create(id, b) {
            Ok(s) => {
                let rgba = matches!(img.pixels, Pixels::Rgba(_)).then_some((img.w, img.h));
                let shm = _shm.insert(s);
                Source::Shm {
                    name: &shm.name,
                    len: shm.len,
                    rgba,
                }
            }
            Err(_) => return attempt(term, img, fit, at, id, true),
        },
    };
    kitty::upload(&mut out, id, &src, &place, quiet, term.tmux);
    if term.tmux {
        kitty::placeholders(&mut out, id, fit.cols, fit.rows, at);
    }
    // Kitty-style terminals leave the cursor on the image's last row; a line
    // break moves under it, but only once the image is known to be there.
    let newline: &[u8] = if at.is_none() { b"\r\n" } else { b"" };

    if !term.replies {
        out.extend_from_slice(newline);
        return match term.write(&out) {
            Ok(()) => (Status::Unverified, false),
            Err(e) => (Status::Failed(e.to_string()), false),
        };
    }
    // Raw mode before writing, so the reply is never echoed to the screen.
    let raw = term.raw(false);
    out.extend_from_slice(term::DA1);
    if let Err(e) = term.write(&out) {
        return (Status::Failed(e.to_string()), false);
    }
    // Replies come in order, so the DA1 answer means ours has arrived if any.
    let mut buf = Vec::new();
    term.read_until(&mut buf, Duration::from_secs(3), term::has_da1);
    drop(raw);
    match kitty::reply(&buf, id) {
        Some(Ok(())) => (
            term.write(newline)
                .map_or_else(|e| Status::Failed(e.to_string()), |_| Status::Ok),
            false,
        ),
        Some(Err(e)) => (Status::Failed(e), true),
        None if term::has_da1(&buf) => (
            Status::Failed("terminal has no kitty graphics support".into()),
            false,
        ),
        None => {
            let _ = term.write(newline);
            (Status::Unverified, false)
        }
    }
}

/// `text` dimmed and cut to `cols` columns.
pub fn caption(text: &str, cols: u16) -> String {
    let cut: String = text.chars().take(cols as usize).collect();
    format!("\x1b[2m{cut}\x1b[22m")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: Size = Size {
        cols: 100,
        rows: 40,
        cell_w: 10.0,
        cell_h: 20.0,
    };

    #[test]
    fn small_images_keep_natural_size() {
        let f = fit(200, 100, &CELL, 100, 40);
        assert_eq!((f.cols, f.rows), (20, 5));
    }

    #[test]
    fn large_images_shrink_to_the_tighter_side() {
        // 4000x1000 is width-bound: 100 cols = 1000 px, so 250 px = 12.5 rows.
        let f = fit(4000, 1000, &CELL, 100, 40);
        assert_eq!(f.cols, 100);
        assert!(f.rows == 12 || f.rows == 13);
        // 1000x4000 is height-bound: 40 rows = 800 px, so 200 px = 20 cols.
        let f = fit(1000, 4000, &CELL, 100, 40);
        assert_eq!((f.cols, f.rows), (20, 40));
        assert!(f.by_height);
        assert!(!fit(4000, 1000, &CELL, 100, 40).by_height);
        assert!(
            !fit(200, 100, &CELL, 100, 40).by_height,
            "natural size sends width"
        );
    }
}
