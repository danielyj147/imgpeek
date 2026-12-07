//! `--prepare`: hand files to a host that draws pictures itself (the Claude
//! Code mod, whose `Image` element writes the escapes with its own frames).
//! Each file becomes an immutable, display-sized PNG; one JSON line each.

use std::path::{Path, PathBuf};

use crate::media::{self, Seek};
use crate::pane::ancestor_tty;
use crate::render;
use crate::term::{self, Size};

/// Print `{"path","file","width","height","label","cell":[w,h]}` or
/// `{"path","error"}` per file. False if any failed.
pub fn run(files: &[PathBuf], max_rows: u16, seek: Seek, budget: usize) -> bool {
    // The host draws in the terminal of some ancestor (the agent's own).
    let size = ancestor_tty()
        .and_then(|t| term::device_size(Path::new(&t)))
        .unwrap_or(Size {
            cols: 100,
            rows: 40,
            cell_w: 8.0,
            cell_h: 16.0,
        });
    let max = render::pixel_box(&size, size.cols, max_rows);
    let mut ok = true;
    for f in files {
        let path = json(&f.to_string_lossy());
        match media::snapshot(f, max, seek, budget) {
            Ok(s) => println!(
                "{{\"path\":{path},\"file\":{},\"width\":{},\"height\":{},\"label\":{},\"cell\":[{},{}]}}",
                json(&s.file.to_string_lossy()),
                s.w,
                s.h,
                json(&s.label),
                size.cell_w,
                size.cell_h
            ),
            Err(e) => {
                ok = false;
                println!("{{\"path\":{path},\"error\":{}}}", json(&e));
            }
        }
    }
    ok
}

/// A JSON string literal.
fn json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_escapes() {
        assert_eq!(super::json("a\"b\\c\nd\u{1}é"), r#""a\"b\\c\nd\u0001é""#);
    }
}
