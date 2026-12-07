//! The preview pane: a viewer running in a split beside the caller's pane,
//! for callers with no terminal of their own (such as an agent's tool runner).
//!
//! One viewer serves each anchor pane. It listens on a Unix socket keyed by
//! that pane, so later requests replace the picture instead of piling up
//! splits. The viewer answers each request with the terminal's verdict.

use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::media::{self, Seek};
use crate::render::{self, Status};
use crate::term::{self, Term};

/// What to show, as sent from client to viewer.
pub struct Request {
    pub files: Vec<PathBuf>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub seek: Seek,
    pub caption: bool,
}

#[derive(Clone, Copy)]
pub enum Side {
    Right,
    Below,
}

/// The multiplexer or terminal that can open a pane beside the caller.
enum Host {
    Tmux { pane: String },
    Rex { block: String },
    Ghostty { tty: String },
}

impl Host {
    fn detect() -> Result<Host, String> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if var("TMUX").is_some() {
            let pane = var("TMUX_PANE").ok_or("in tmux but TMUX_PANE is unset")?;
            return Ok(Host::Tmux { pane });
        }
        if let Some(block) = var("REX_BLOCK") {
            return Ok(Host::Rex { block });
        }
        if var("TERM_PROGRAM").is_some_and(|t| t.eq_ignore_ascii_case("ghostty")) {
            let tty = ancestor_tty().ok_or("no ancestor process has a terminal")?;
            return Ok(Host::Ghostty { tty });
        }
        Err(
            "no terminal attached, and not inside tmux, Rex or Ghostty (try --tty /dev/ttysN)"
                .into(),
        )
    }

    fn key(&self) -> String {
        match self {
            Host::Tmux { pane } => {
                format!("tmux:{}:{pane}", std::env::var("TMUX").unwrap_or_default())
            }
            Host::Rex { block } => format!("rex:{block}"),
            Host::Ghostty { tty } => format!("ghostty:{tty}"),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Host::Tmux { .. } => "tmux",
            Host::Rex { .. } => "Rex",
            Host::Ghostty { .. } => "Ghostty",
        }
    }

    /// Open a split beside the anchor running `exe --serve sock`, without
    /// taking focus.
    fn spawn(&self, exe: &Path, sock: &Path, side: Side) -> Result<(), String> {
        let path = std::env::var("PATH").unwrap_or_default();
        let out = match self {
            Host::Tmux { pane } => Command::new("tmux")
                .args([
                    "split-window",
                    "-d",
                    if matches!(side, Side::Right) {
                        "-h"
                    } else {
                        "-v"
                    },
                    "-l",
                    "45%",
                    "-t",
                    pane,
                ])
                .arg("-e")
                .arg(format!("PATH={path}"))
                .arg(exe)
                .arg("--serve")
                .arg(sock)
                .output(),
            Host::Rex { block } => {
                let rex = std::env::var_os("REX_BIN_DIR")
                    .map(|d| PathBuf::from(d).join("rex"))
                    .filter(|p| p.exists());
                Command::new(rex.as_deref().unwrap_or(Path::new("rex")))
                    .args([
                        "split",
                        "-b",
                        block,
                        "--ratio",
                        "45",
                        "--focus=false",
                        "--label",
                        "imgpeek",
                        "--shell=none",
                        "--env",
                        "PATH",
                    ])
                    .arg(format!(
                        "--split={}",
                        if matches!(side, Side::Right) {
                            "right"
                        } else {
                            "below"
                        }
                    ))
                    .arg("--")
                    .arg(exe)
                    .arg("--serve")
                    .arg(sock)
                    .output()
            }
            Host::Ghostty { tty } => {
                let cmd = format!(
                    "{} --serve {}",
                    sh_quote(&exe.to_string_lossy()),
                    sh_quote(&sock.to_string_lossy())
                );
                Command::new("osascript")
                    .args([
                        "-e",
                        GHOSTTY_SPLIT,
                        tty,
                        &cmd,
                        if matches!(side, Side::Right) {
                            "right"
                        } else {
                            "down"
                        },
                    ])
                    .arg(format!("PATH={path}"))
                    .output()
            }
        };
        let out = out.map_err(|e| format!("{}: {e}", self.name()))?;
        if !out.status.success() {
            return Err(format!(
                "{} split failed: {}",
                self.name(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }
}

const GHOSTTY_SPLIT: &str = r#"
on run argv
  set ttyPath to item 1 of argv
  tell application "Ghostty"
    set anchor to missing value
    repeat with t in terminals
      if tty of t is ttyPath then
        set anchor to t
        exit repeat
      end if
    end repeat
    if anchor is missing value then error "no Ghostty terminal on " & ttyPath
    set cfg to new surface configuration
    set command of cfg to item 2 of argv
    set environment variables of cfg to {item 4 of argv}
    if item 3 of argv is "down" then
      split anchor direction down with configuration cfg
    else
      split anchor direction right with configuration cfg
    end if
    focus anchor
  end tell
end run
"#;

/// Show files in the preview pane, opening it if needed. Returns the
/// viewer's report, one line per file.
pub fn show(req: &Request, side: Side) -> Result<String, String> {
    let host = Host::detect()?;
    let sock = socket_path(&host.key())?;
    let msg = encode(req);
    if let Ok(reply) = send(&sock, &msg) {
        return Ok(format!("{} preview pane (reused)\n{reply}", host.name()));
    }
    let _ = fs::remove_file(&sock);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    host.spawn(&exe, &sock, side)?;
    let start = Instant::now();
    loop {
        match send(&sock, &msg) {
            Ok(reply) => return Ok(format!("{} preview pane (opened)\n{reply}", host.name())),
            Err(e) if start.elapsed() > Duration::from_secs(10) => {
                return Err(format!("viewer did not start: {e}"));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

/// Close the preview pane opened from this pane, if any.
pub fn close() -> Result<String, String> {
    let host = Host::detect()?;
    let sock = socket_path(&host.key())?;
    match send(&sock, "imgpeek1\nclose\n") {
        Ok(_) => Ok(format!("closed the {} preview pane", host.name())),
        Err(_) => {
            let _ = fs::remove_file(&sock);
            Ok("no preview pane open".into())
        }
    }
}

fn send(sock: &Path, msg: &str) -> std::io::Result<String> {
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    s.write_all(msg.as_bytes())?;
    s.shutdown(std::net::Shutdown::Write)?;
    let mut reply = String::new();
    s.read_to_string(&mut reply)?;
    Ok(reply)
}

fn encode(req: &Request) -> String {
    let mut m = format!(
        "imgpeek1\nseek {}\ncaption {}\n",
        req.seek, req.caption as u8
    );
    if let Some(w) = req.width {
        m += &format!("width {w}\n");
    }
    if let Some(h) = req.height {
        m += &format!("height {h}\n");
    }
    for f in &req.files {
        m += &format!("file {}\n", f.display());
    }
    m
}

enum Msg {
    Show(Request),
    Close,
}

fn decode(msg: &str) -> Option<Msg> {
    let mut lines = msg.lines();
    if lines.next()? != "imgpeek1" {
        return None;
    }
    let mut req = Request {
        files: vec![],
        width: None,
        height: None,
        seek: Seek::Fraction(0.1),
        caption: true,
    };
    for line in lines {
        let (k, v) = line.split_once(' ').unwrap_or((line, ""));
        match k {
            "close" => return Some(Msg::Close),
            "file" => req.files.push(PathBuf::from(v)),
            "width" => req.width = v.parse().ok(),
            "height" => req.height = v.parse().ok(),
            "seek" => req.seek = Seek::parse(v)?,
            "caption" => req.caption = v == "1",
            _ => {}
        }
    }
    Some(Msg::Show(req))
}

/// A private directory for sockets, the same for every caller of one user.
fn socket_path(key: &str) -> Result<PathBuf, String> {
    let dir = PathBuf::from(format!("/tmp/imgpeek-{}", unsafe { libc::getuid() }));
    let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
    let m = fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } || m.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} is not a private directory of ours",
            dir.display()
        ));
    }
    let mut h = std::hash::DefaultHasher::new();
    key.hash(&mut h);
    Ok(dir.join(format!("{:016x}.sock", h.finish())))
}

/// The terminal of the nearest ancestor that has one, e.g. `/dev/ttys010`.
pub fn ancestor_tty() -> Option<String> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,tty="])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let table: Vec<(u32, u32, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((
                it.next()?.parse().ok()?,
                it.next()?.parse().ok()?,
                it.next().unwrap_or("??").to_string(),
            ))
        })
        .collect();
    let mut pid = std::process::id();
    for _ in 0..64 {
        let (_, ppid, tty) = table.iter().find(|(p, _, _)| *p == pid)?;
        if tty != "??" && tty != "-" {
            return Some(if tty.starts_with('/') {
                tty.clone()
            } else {
                format!("/dev/{tty}")
            });
        }
        if *ppid <= 1 {
            return None;
        }
        pid = *ppid;
    }
    None
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ---- the viewer, running inside the pane -------------------------------

static WINCH_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_winch(_: libc::c_int) {
    let fd = WINCH_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::write(fd, b"w".as_ptr().cast(), 1) };
    }
}

/// Run the viewer: draw what clients ask for until closed, `q` or Ctrl-C.
pub fn serve(sock: &Path) -> Result<(), String> {
    let term = Term::controlling().ok_or("the viewer needs a terminal")?;
    if term.tmux {
        // Graphics escapes reach the outer terminal only with passthrough on.
        let mut c = Command::new("tmux");
        c.args(["set", "-p", "allow-passthrough", "on"]);
        if let Ok(p) = std::env::var("TMUX_PANE") {
            c.args(["-t", &p]);
        }
        let _ = c.stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).map_err(|e| format!("{}: {e}", sock.display()))?;

    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err("pipe failed".into());
    }
    WINCH_PIPE.store(fds[1], Ordering::Relaxed);
    unsafe { libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t) };

    let _raw = term.raw(true).map_err(|e| e.to_string())?;
    let _ = term.write(b"\x1b[?1049h\x1b[?25l\x1b[H\x1b[2J");
    let mut ids: Vec<u32> = Vec::new();
    let mut current: Option<Request> = None;
    status_line(&term, "imgpeek: waiting for an image…");

    let listen_fd = std::os::fd::AsRawFd::as_raw_fd(&listener);
    let result = loop {
        let ready = match term::readable(&[term.fd(), listen_fd, fds[0]], None) {
            Ok(r) => r,
            Err(_) => continue, // EINTR from SIGWINCH; the pipe has the event.
        };
        if ready[0] {
            let mut keys = [0u8; 64];
            let n = unsafe { libc::read(term.fd(), keys.as_mut_ptr().cast(), keys.len()) };
            // EOF or an error means the pane is gone.
            if n <= 0 || keys[..n as usize].iter().any(|&b| b == b'q' || b == 3) {
                break Ok(());
            }
        }
        if ready[2] {
            // Let a drag-resize settle, then drain and redraw once.
            std::thread::sleep(Duration::from_millis(40));
            let mut sink = [0u8; 64];
            unsafe { libc::read(fds[0], sink.as_mut_ptr().cast(), sink.len()) };
            if let Some(req) = &current {
                draw_all(&term, req, &mut ids);
            }
        }
        if ready[1] {
            let Ok((mut conn, _)) = listener.accept() else {
                continue;
            };
            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
            let mut msg = String::new();
            let _ = conn.read_to_string(&mut msg);
            match decode(&msg) {
                Some(Msg::Close) => {
                    let _ = conn.write_all(b"bye\n");
                    break Ok(());
                }
                Some(Msg::Show(req)) => {
                    let report = draw_all(&term, &req, &mut ids);
                    let _ = conn.write_all(report.as_bytes());
                    current = Some(req);
                }
                None => {
                    let _ = conn.write_all(b"err bad request\n");
                }
            }
        }
    };

    let mut out = Vec::new();
    for id in ids {
        crate::kitty::delete(&mut out, id, term.tmux);
    }
    out.extend_from_slice(b"\x1b[?25h\x1b[?1049l");
    let _ = term.write(&out);
    let _ = fs::remove_file(sock);
    result
}

/// Clear the pane and stack the requested images in it, each centred with
/// its caption underneath. Returns one report line per file.
fn draw_all(term: &Term, req: &Request, ids: &mut Vec<u32>) -> String {
    let mut out = Vec::new();
    for id in ids.drain(..) {
        crate::kitty::delete(&mut out, id, term.tmux);
    }
    out.extend_from_slice(b"\x1b[H\x1b[2J");
    let _ = term.write(&out);

    let size = term.size();
    let n = req.files.len().max(1) as u16;
    let cap = req.caption as u16;
    let cols = req.width.unwrap_or(size.cols).min(size.cols).max(1);
    let avail = size.rows.saturating_sub(n * cap + (n - 1));
    let rows = req.height.unwrap_or(u16::MAX).min(avail / n).max(1);

    let mut report = String::new();
    let mut y = 0u16;
    for file in &req.files {
        let name = file.display();
        let t0 = Instant::now();
        let loaded = match media::load(file, render::pixel_box(&size, cols, rows), req.seek) {
            Ok(l) => l,
            Err(e) => {
                report += &format!("err {e}\n");
                let _ = term.write(
                    format!(
                        "\x1b[{};1H{}",
                        y + 1,
                        render::caption(&format!("imgpeek: {e}"), size.cols)
                    )
                    .as_bytes(),
                );
                y += 1 + cap;
                continue;
            }
        };
        let fit = render::fit(loaded.w, loaded.h, &size, cols, rows);
        let x = (size.cols - fit.cols) / 2;
        let (id, status) = render::draw(term, &loaded, fit, Some((x, y)));
        ids.push(id);
        if req.caption {
            let text = render::caption(&loaded.label, size.cols);
            let cx = size
                .cols
                .saturating_sub(loaded.label.chars().count() as u16)
                / 2;
            let _ = term.write(format!("\x1b[{};{}H{text}", y + fit.rows + 1, cx + 1).as_bytes());
        }
        let verdict = if matches!(status, Status::Failed(_)) {
            "err"
        } else {
            "ok"
        };
        let ms = t0.elapsed().as_millis();
        report += &format!(
            "{verdict} {name}  {}×{} px → {}×{} cells  ({status}, {ms} ms)\n",
            loaded.w, loaded.h, fit.cols, fit.rows
        );
        y += fit.rows + cap + 1;
    }
    report
}

fn status_line(term: &Term, text: &str) {
    let _ = term.write(format!("\x1b[H{}", render::caption(text, term.size().cols)).as_bytes());
}
