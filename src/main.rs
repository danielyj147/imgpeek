//! imgpeek: show images and video thumbnails in the terminal with the kitty
//! graphics protocol (kitty, Ghostty and other terminals that speak it; tmux
//! via passthrough).

mod diacritics;
mod kitty;
mod media;
mod pane;
mod prepare;
mod render;
mod term;

use std::path::PathBuf;
use std::process::ExitCode;

use media::Seek;
use pane::{Request, Side};
use render::Status;
use term::Term;

const USAGE: &str = "\
imgpeek: show images and video thumbnails in the terminal

Usage:
  imgpeek [options] FILE...   show files inline, or in a preview pane when no
                           terminal is attached (agents, scripts)
  imgpeek --close             close the preview pane opened from this pane

Options:
  -w, --width COLS     at most COLS columns wide
  -H, --height ROWS    at most ROWS rows tall
  -t, --time T         video frame to show: 10% (default), 12.5, 1:05
  -p, --pane           use the preview pane even with a terminal attached
      --split SIDE     open the pane to the right (default) or below
      --tty DEVICE     draw on this terminal device instead (unverified)
      --no-caption     don't print the name and size line
      --prepare        print JSON for a host that draws itself (Claude Code mod):
                       each file as an immutable PNG sized for -H rows
      --max-bytes N    with --prepare, keep each PNG under N bytes (default 1 MiB)
  -h, --help           show this help
  -V, --version        show the version

Images: PNG, JPEG, GIF, WebP, BMP, TIFF, QOI; HEIC, AVIF and other formats
through macOS sips. Videos: anything ffmpeg reads.";

enum Mode {
    Auto,
    Pane,
    Device(PathBuf),
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("imgpeek: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, String> {
    use lexopt::prelude::*;
    let mut req = Request {
        files: vec![],
        width: None,
        height: None,
        seek: Seek::Fraction(0.1),
        caption: true,
    };
    let mut mode = Mode::Auto;
    let mut side = Side::Right;
    let mut close = false;
    let mut prepare = false;
    let mut budget = media::SNAPSHOT_BUDGET;
    let mut serve: Option<PathBuf> = None;

    let mut args = lexopt::Parser::from_env();
    let num = |v: std::ffi::OsString| -> Result<u16, String> {
        v.to_string_lossy()
            .parse::<u16>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| "expected a positive number".to_string())
    };
    while let Some(arg) = args.next().map_err(|e| e.to_string())? {
        match arg {
            Short('w') | Long("width") => req.width = Some(num(val(&mut args)?)?),
            Short('H') | Long("height") => req.height = Some(num(val(&mut args)?)?),
            Short('t') | Long("time") => {
                let v = val(&mut args)?;
                req.seek = Seek::parse(&v.to_string_lossy())
                    .ok_or_else(|| format!("bad --time {:?}", v))?;
            }
            Short('p') | Long("pane") => mode = Mode::Pane,
            Long("split") => {
                side = match val(&mut args)?.to_string_lossy().as_ref() {
                    "right" => Side::Right,
                    "below" | "down" => Side::Below,
                    s => return Err(format!("--split takes right or below, not {s:?}")),
                }
            }
            Long("tty") => mode = Mode::Device(val(&mut args)?.into()),
            Long("no-caption") => req.caption = false,
            Long("close") => close = true,
            Long("prepare") => prepare = true,
            Long("max-bytes") => {
                budget = val(&mut args)?
                    .to_string_lossy()
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 4096)
                    .ok_or("--max-bytes takes a number of bytes, at least 4096")?
            }
            Long("serve") => serve = Some(val(&mut args)?.into()),
            Short('h') | Long("help") => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            Short('V') | Long("version") => {
                println!("imgpeek {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            Value(v) => req.files.push(v.into()),
            _ => return Err(arg.unexpected().to_string()),
        }
    }

    if let Some(sock) = serve {
        pane::serve(&sock)?;
        return Ok(ExitCode::SUCCESS);
    }
    if close {
        println!("{}", pane::close()?);
        return Ok(ExitCode::SUCCESS);
    }
    if req.files.is_empty() {
        return Err(format!("no files given\n\n{USAGE}"));
    }
    // Absolute paths, since a pane viewer runs elsewhere. Report missing
    // files but still show the rest.
    let mut missing = false;
    req.files.retain_mut(|f| match std::fs::canonicalize(&*f) {
        Ok(abs) => {
            *f = abs;
            true
        }
        Err(e) => {
            eprintln!("imgpeek: {}: {e}", f.display());
            missing = true;
            false
        }
    });
    if req.files.is_empty() {
        return Ok(ExitCode::FAILURE);
    }

    if prepare {
        let ok = prepare::run(&req.files, req.height.unwrap_or(24), req.seek, budget);
        return Ok(if ok && !missing {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let term = match mode {
        Mode::Device(path) => {
            Some(Term::device(&path).map_err(|e| format!("{}: {e}", path.display()))?)
        }
        Mode::Pane => None,
        Mode::Auto => Term::controlling(),
    };
    let ok = match term {
        Some(term) => inline(&term, &req),
        None => {
            let report = pane::show(&req, side)?;
            print!("{report}");
            !report.lines().any(|l| l.starts_with("err"))
        }
    };
    Ok(if ok && !missing {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Draw each file at the cursor, with its caption below. False if any failed.
fn inline(term: &Term, req: &Request) -> bool {
    if term.tmux && !tmux_passthrough_on() {
        eprintln!(
            "imgpeek: tmux allow-passthrough is off; images won't reach the terminal (tmux set -g allow-passthrough on)"
        );
    }
    let mut ok = true;
    for file in &req.files {
        let size = term.size();
        let cols = req.width.unwrap_or(size.cols).min(size.cols);
        let rows = req
            .height
            .unwrap_or(size.rows.saturating_sub(2))
            .min(size.rows.saturating_sub(1))
            .max(1);
        let loaded = match media::load(file, render::pixel_box(&size, cols, rows), req.seek) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("imgpeek: {e}");
                ok = false;
                continue;
            }
        };
        let fit = render::fit(loaded.w, loaded.h, &size, cols, rows);
        match render::draw(term, &loaded, fit, None).1 {
            Status::Failed(e) => {
                eprintln!("imgpeek: {}: {e}", file.display());
                ok = false;
            }
            _ if req.caption => {
                let _ = term
                    .write(format!("{}\r\n", render::caption(&loaded.label, size.cols)).as_bytes());
            }
            _ => {}
        }
    }
    ok
}

fn val(args: &mut lexopt::Parser) -> Result<std::ffi::OsString, String> {
    args.value().map_err(|e| e.to_string())
}

fn tmux_passthrough_on() -> bool {
    std::process::Command::new("tmux")
        .args(["show", "-Apv", "allow-passthrough"])
        .output()
        .map(|o| matches!(String::from_utf8_lossy(&o.stdout).trim(), "on" | "all"))
        .unwrap_or(true)
}
