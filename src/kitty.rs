//! Kitty graphics protocol: encoding uploads, placements, placeholders and
//! deletes, and parsing the terminal's replies.

use std::ffi::CString;
use std::io;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

use crate::diacritics::DIACRITICS;
use crate::term::{find, tmux_wrap};

/// Where the terminal gets the pixels from.
pub enum Source<'a> {
    /// A PNG file the terminal reads itself (`t=f`). No pixels pass through us.
    File(&'a Path),
    /// A POSIX shared-memory object the terminal reads and unlinks (`t=s`):
    /// PNG when `rgba` is None, otherwise raw RGBA of that width and height.
    Shm {
        name: &'a str,
        len: usize,
        rgba: Option<(u32, u32)>,
    },
    /// PNG bytes sent in-band, base64 in 4096-byte chunks (`t=d`).
    Inline(&'a [u8]),
}

pub struct Place {
    /// Cells to scale into. With one side left out, the terminal derives it
    /// from the image's aspect ratio.
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    /// Create a virtual placement, drawn wherever Unicode placeholders are
    /// printed (for tmux, which only knows about text).
    pub virt: bool,
    /// Leave the cursor where it is instead of moving it past the image.
    pub keep_cursor: bool,
}

/// Append the escapes that transmit image `id` and place it at the cursor.
/// `quiet` asks the terminal not to reply at all.
pub fn upload(out: &mut Vec<u8>, id: u32, src: &Source, place: &Place, quiet: bool, tmux: bool) {
    let mut keys = format!("a=T,i={id}");
    if let Some(c) = place.cols {
        keys.push_str(&format!(",c={c}"));
    }
    if let Some(r) = place.rows {
        keys.push_str(&format!(",r={r}"));
    }
    if place.virt {
        keys.push_str(",U=1");
    }
    if place.keep_cursor {
        keys.push_str(",C=1");
    }
    let q = if quiet { ",q=2" } else { "" };
    keys.push_str(q);
    match src {
        Source::File(path) => {
            keys.push_str(",f=100,t=f");
            apc(
                out,
                &keys,
                B64.encode(path.as_os_str().as_encoded_bytes()).as_bytes(),
                tmux,
            );
        }
        Source::Shm { name, len, rgba } => {
            match rgba {
                Some((w, h)) => keys.push_str(&format!(",f=32,s={w},v={h},t=s,S={len}")),
                None => keys.push_str(&format!(",f=100,t=s,S={len}")),
            }
            apc(out, &keys, B64.encode(name).as_bytes(), tmux);
        }
        Source::Inline(png) => {
            keys.push_str(",f=100");
            let data = B64.encode(png);
            let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
            for (i, chunk) in chunks.iter().enumerate() {
                let more = if i + 1 < chunks.len() { 1 } else { 0 };
                let k = if i == 0 {
                    format!("{keys},m={more}")
                } else {
                    format!("m={more}{q}")
                };
                apc(out, &k, chunk, tmux);
            }
        }
    }
}

/// Delete image `id` and free its data.
pub fn delete(out: &mut Vec<u8>, id: u32, tmux: bool) {
    apc(out, &format!("a=d,d=I,i={id},q=2"), b"", tmux);
}

/// Print the Unicode placeholder cells for a virtual placement of `id`.
/// With `at`, each row starts at that 0-based (col, row) offset; without it,
/// rows are separated by CR LF starting at the cursor.
pub fn placeholders(out: &mut Vec<u8>, id: u32, cols: u16, rows: u16, at: Option<(u16, u16)>) {
    // Ids are chosen so the colour carries the low byte and the third
    // diacritic carries the high byte; this survives 256-colour multiplexers.
    let colour = format!("\x1b[38;5;{}m", id & 0xff);
    let msb = DIACRITICS[(id >> 24) as usize];
    let mut cell = [0u8; 4];
    for r in 0..rows.min(DIACRITICS.len() as u16) {
        match at {
            Some((x, y)) => {
                out.extend_from_slice(format!("\x1b[{};{}H", y + r + 1, x + 1).as_bytes())
            }
            None if r > 0 => out.extend_from_slice(b"\r\n"),
            None => {}
        }
        out.extend_from_slice(colour.as_bytes());
        for c in 0..cols.min(DIACRITICS.len() as u16) {
            out.extend_from_slice('\u{10EEEE}'.encode_utf8(&mut cell).as_bytes());
            // Later cells inherit row and high byte and take the next column.
            if c == 0 {
                for d in [DIACRITICS[r as usize], DIACRITICS[0], msb] {
                    out.extend_from_slice(d.encode_utf8(&mut cell).as_bytes());
                }
            }
        }
        out.extend_from_slice(b"\x1b[39m");
    }
}

/// A fresh image id whose bits 8..24 are zero (see `placeholders`), so it can
/// be named by a 256-colour index plus one diacritic.
pub fn new_id() -> u32 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = t ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    let lo = 1 + (x % 255) as u32;
    let hi = 1 + ((x >> 8) % 255) as u32;
    (hi << 24) | lo
}

/// The terminal's answer for image `id` in `buf`: Some(Ok) for `OK`, Some(Err)
/// with its message otherwise, None if it hasn't answered.
pub fn reply(buf: &[u8], id: u32) -> Option<Result<(), String>> {
    let mut rest = buf;
    while let Some(start) = find(rest, b"\x1b_G") {
        let body = &rest[start + 3..];
        let end = find(body, b"\x1b\\")?;
        let msg = &body[..end];
        rest = &body[end + 2..];
        let (keys, text) = match msg.iter().position(|&b| b == b';') {
            Some(p) => (&msg[..p], &msg[p + 1..]),
            None => (msg, &b""[..]),
        };
        let wanted = format!("i={id}");
        if keys.split(|&b| b == b',').any(|k| k == wanted.as_bytes()) {
            let text = String::from_utf8_lossy(text).into_owned();
            return Some(if text == "OK" { Ok(()) } else { Err(text) });
        }
    }
    None
}

fn apc(out: &mut Vec<u8>, keys: &str, payload: &[u8], tmux: bool) {
    let mut seq = Vec::with_capacity(keys.len() + payload.len() + 6);
    seq.extend_from_slice(b"\x1b_G");
    seq.extend_from_slice(keys.as_bytes());
    if !payload.is_empty() {
        seq.push(b';');
        seq.extend_from_slice(payload);
    }
    seq.extend_from_slice(b"\x1b\\");
    if tmux {
        tmux_wrap(&seq, out);
    } else {
        out.extend_from_slice(&seq);
    }
}

/// A POSIX shared-memory object holding image data. The terminal unlinks it
/// once read; dropping this unlinks it too, which is harmless afterwards and
/// keeps it from leaking when the terminal refused it.
pub struct Shm {
    pub name: String,
    pub len: usize,
}

impl Shm {
    pub fn create(id: u32, data: &[u8]) -> io::Result<Shm> {
        // macOS limits names to 31 bytes.
        let name = format!("/imgpeek-{}-{:x}", std::process::id(), id);
        let c = CString::new(name.clone()).map_err(io::Error::other)?;
        unsafe {
            let fd = libc::shm_open(
                c.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let shm = Shm {
                name,
                len: data.len(),
            };
            let res = (|| {
                if libc::ftruncate(fd, data.len() as libc::off_t) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    data.len(),
                    libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                );
                if p == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len());
                libc::munmap(p, data.len());
                Ok(())
            })();
            libc::close(fd);
            res.map(|_| shm)
        }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        if let Ok(c) = CString::new(self.name.as_str()) {
            unsafe { libc::shm_unlink(c.as_ptr()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_fit_placeholder_encoding() {
        for _ in 0..1000 {
            let id = new_id();
            assert_eq!(id & 0x00ff_ff00, 0);
            assert_ne!(id & 0xff, 0);
            assert!((id >> 24) < DIACRITICS.len() as u32);
        }
    }

    #[test]
    fn reply_matches_only_our_id() {
        let buf = b"\x1b_Gi=7;OK\x1b\\\x1b_Gi=42;ENOENT:nope\x1b\\\x1b[?62;22c";
        assert_eq!(reply(buf, 7), Some(Ok(())));
        assert_eq!(reply(buf, 42), Some(Err("ENOENT:nope".into())));
        assert_eq!(reply(buf, 4), None);
    }

    #[test]
    fn placeholders_encode_id_row_and_column() {
        let id = (3 << 24) | 42;
        let mut out = Vec::new();
        placeholders(&mut out, id, 3, 2, None);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with(
            "\x1b[38;5;42m\u{10EEEE}\u{0305}\u{0305}\u{0310}\u{10EEEE}\u{10EEEE}\x1b[39m\r\n"
        ));
        assert!(
            s.contains("\u{10EEEE}\u{030D}\u{0305}\u{0310}"),
            "second row starts with row 1, col 0"
        );
    }

    #[test]
    fn inline_upload_chunks_at_4096() {
        let png = vec![0u8; 6000]; // 8000 base64 bytes: two chunks
        let mut out = Vec::new();
        upload(
            &mut out,
            9,
            &Source::Inline(&png),
            &Place {
                cols: Some(2),
                rows: Some(1),
                virt: false,
                keep_cursor: false,
            },
            true,
            false,
        );
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("\x1b_Ga=T,i=9,c=2,r=1,q=2,f=100,m=1;"));
        assert!(s.contains("\x1b\\\x1b_Gm=0,q=2;"));
        assert_eq!(s.matches("\x1b_G").count(), 2);
    }
}
