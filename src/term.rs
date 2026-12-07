//! The terminal device: writing escapes, reading replies, size, and environment.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Term {
    file: File,
    /// We own the terminal's input and can read its replies. False in tmux,
    /// which swallows graphics replies, and for a device opened with `--tty`,
    /// whose input belongs to another program.
    pub replies: bool,
    /// Escapes must be wrapped in tmux's passthrough.
    pub tmux: bool,
    /// The terminal runs on another machine, so it can't read our files or
    /// shared memory and pixels must travel in-band.
    pub remote: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    /// Cell size in the pixels the terminal reports (points on some terminals).
    pub cell_w: f32,
    pub cell_h: f32,
}

impl Term {
    /// The controlling terminal, or None when the process has none
    /// (as under an agent's tool runner).
    pub fn controlling() -> Option<Term> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
            .open("/dev/tty")
            .ok()?;
        let tmux = in_tmux();
        Some(Term {
            file,
            replies: !tmux,
            tmux,
            remote: is_remote(),
        })
    }

    /// A terminal device named explicitly. Its input belongs to whatever runs
    /// there, so replies are suppressed rather than read.
    pub fn device(path: &Path) -> io::Result<Term> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
            .open(path)?;
        if unsafe { libc::isatty(file.as_raw_fd()) } != 1 {
            return Err(io::Error::other(format!(
                "{} is not a terminal",
                path.display()
            )));
        }
        Ok(Term {
            file,
            replies: false,
            tmux: in_tmux(),
            remote: is_remote(),
        })
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<()> {
        (&self.file).write_all(buf)
    }

    pub fn size(&self) -> Size {
        size_of_fd(self.fd())
    }

    /// Stop the line discipline from echoing or buffering input. `full` also
    /// turns off signals and output processing, for the interactive viewer.
    pub fn raw(&self, full: bool) -> io::Result<RawGuard> {
        let fd = self.fd();
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let saved = t;
        if full {
            unsafe { libc::cfmakeraw(&mut t) };
        } else {
            t.c_lflag &= !(libc::ICANON | libc::ECHO);
        }
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(RawGuard { fd, saved })
    }

    /// Read input until `done` accepts the buffer or `timeout` passes.
    pub fn read_until(&self, buf: &mut Vec<u8>, timeout: Duration, done: impl Fn(&[u8]) -> bool) {
        let end = Instant::now() + timeout;
        let mut chunk = [0u8; 4096];
        while !done(buf) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match readable(&[self.fd()], Some(left)) {
                Ok(r) if r[0] => {}
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            match (&self.file).read(&mut chunk) {
                Ok(0) => break,
                Ok(k) => buf.extend_from_slice(&chunk[..k]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
}

fn size_of_fd(fd: RawFd) -> Size {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0;
    let (cols, rows) = if ok && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col, ws.ws_row)
    } else {
        (80, 24)
    };
    let (cell_w, cell_h) = if ok && ws.ws_xpixel > 0 && ws.ws_ypixel > 0 {
        (
            ws.ws_xpixel as f32 / cols as f32,
            ws.ws_ypixel as f32 / rows as f32,
        )
    } else {
        (8.0, 16.0)
    };
    Size {
        cols,
        rows,
        cell_w,
        cell_h,
    }
}

/// The size of another terminal, named by its device (a parent's tty), or
/// None when it can't be opened.
pub fn device_size(path: &Path) -> Option<Size> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    (unsafe { libc::isatty(f.as_raw_fd()) } == 1).then(|| size_of_fd(f.as_raw_fd()))
}

pub struct RawGuard {
    fd: RawFd,
    saved: libc::termios,
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved) };
    }
}

/// Wait until any of `fds` can be read, or `timeout` passes (None waits
/// forever); returns which are ready. This is select(), not poll(): macOS
/// poll() answers POLLNVAL for terminal devices.
pub fn readable(fds: &[RawFd], timeout: Option<Duration>) -> io::Result<Vec<bool>> {
    unsafe {
        let mut set: libc::fd_set = std::mem::zeroed();
        libc::FD_ZERO(&mut set);
        for &fd in fds {
            libc::FD_SET(fd, &mut set);
        }
        let mut tv = timeout.map(|t| libc::timeval {
            tv_sec: t.as_secs() as libc::time_t,
            tv_usec: t.subsec_micros() as libc::suseconds_t,
        });
        let tvp = tv
            .as_mut()
            .map_or(std::ptr::null_mut(), |t| t as *mut libc::timeval);
        let max = fds.iter().copied().max().unwrap_or(0);
        if libc::select(
            max + 1,
            &mut set,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            tvp,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(fds.iter().map(|&fd| libc::FD_ISSET(fd, &set)).collect())
    }
}

/// Primary device attributes request. Terminals answer in order, so its reply
/// arriving means every earlier request has been answered.
pub const DA1: &[u8] = b"\x1b[c";

/// Whether `buf` holds a DA1 reply (`ESC [ ? digits ; ... c`).
pub fn has_da1(buf: &[u8]) -> bool {
    let mut from = 0;
    while let Some(p) = find(&buf[from..], b"\x1b[?") {
        let mut j = from + p + 3;
        while j < buf.len() && (buf[j].is_ascii_digit() || buf[j] == b';') {
            j += 1;
        }
        if buf.get(j) == Some(&b'c') {
            return true;
        }
        from = from + p + 3;
    }
    false
}

/// Wrap one escape sequence in tmux's DCS passthrough, doubling its ESCs.
pub fn tmux_wrap(seq: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1bPtmux;");
    for &b in seq {
        if b == 0x1b {
            out.push(0x1b);
        }
        out.push(b);
    }
    out.extend_from_slice(b"\x1b\\");
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

pub fn in_tmux() -> bool {
    env_set("TMUX")
}

fn is_remote() -> bool {
    env_set("SSH_CONNECTION") || env_set("SSH_TTY")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn da1_is_detected_amid_other_replies() {
        assert!(has_da1(b"\x1b_Gi=1;OK\x1b\\\x1b[?62;22c"));
        assert!(!has_da1(b"\x1b_Gi=1;OK\x1b\\\x1b[?62;22"));
        assert!(!has_da1(b"\x1b[6;16;8t"));
    }

    #[test]
    fn tmux_wrap_doubles_escapes() {
        let mut out = Vec::new();
        tmux_wrap(b"\x1b_Ga=d\x1b\\", &mut out);
        assert_eq!(out, b"\x1bPtmux;\x1b\x1b_Ga=d\x1b\x1b\\\x1b\\");
    }
}
