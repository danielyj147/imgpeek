//! Turning a file into pixels a terminal can take, doing as little work as
//! possible: PNGs and video thumbnails go by path, other images are decoded
//! and shrunk to what the screen can show.

use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use image::{DynamicImage, ImageDecoder, ImageReader};

pub enum Pixels {
    /// A PNG file on disk the terminal can read directly.
    PngFile(PathBuf),
    /// Encoded PNG in memory.
    Png(Vec<u8>),
    /// Raw RGBA, 4 bytes per pixel.
    Rgba(Vec<u8>),
}

pub struct Loaded {
    pub pixels: Pixels,
    /// Size of `pixels`.
    pub w: u32,
    pub h: u32,
    /// One-line description for captions: name, source size, kind, bytes.
    pub label: String,
}

#[derive(Clone, Copy, Debug)]
pub enum Seek {
    Secs(f64),
    Fraction(f64),
}

impl Seek {
    /// `10%`, `12.5`, `12.5s` or `1:02:03`.
    pub fn parse(s: &str) -> Option<Seek> {
        let s = s.trim();
        if let Some(p) = s.strip_suffix('%') {
            let f: f64 = p.parse().ok()?;
            return (0.0..=100.0)
                .contains(&f)
                .then_some(Seek::Fraction(f / 100.0));
        }
        let mut secs = 0.0;
        for part in s.strip_suffix('s').unwrap_or(s).split(':') {
            secs = secs * 60.0 + part.parse::<f64>().ok()?;
        }
        (secs >= 0.0).then_some(Seek::Secs(secs))
    }
}

impl std::fmt::Display for Seek {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            // 4s, 12.5s, 1:05, 1:02:03.5
            Seek::Secs(s) if *s < 60.0 => write!(f, "{}s", (s * 10.0).round() / 10.0),
            Seek::Secs(s) => {
                let tenths = (s * 10.0).round() as u64;
                let (whole, tenth) = (tenths / 10, tenths % 10);
                let (h, m, sec) = (whole / 3600, whole / 60 % 60, whole % 60);
                if h > 0 {
                    write!(f, "{h}:{m:02}:{sec:02}")?
                } else {
                    write!(f, "{m}:{sec:02}")?
                }
                if tenth > 0 {
                    write!(f, ".{tenth}")?
                }
                Ok(())
            }
            Seek::Fraction(x) => write!(f, "{}%", (x * 1e4).round() / 100.0),
        }
    }
}

/// Load `path` for display in a box of `max` pixels (width, height).
pub fn load(path: &Path, max: (u32, u32), seek: Seek) -> Result<Loaded, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a file", path.display()));
    }
    let mut head = [0u8; 64];
    let n = File::open(path)
        .and_then(|mut f| read_up_to(&mut f, &mut head))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let head = &head[..n];
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let label =
        |w: u32, h: u32, kind: &str| format!("{name}  {w}×{h} {kind}  {}", human(meta.len()));

    match sniff(head, path) {
        Kind::Png => {
            let (w, h) = png_size(head).ok_or_else(|| format!("{name}: truncated PNG"))?;
            if fits(w, h, max, 1.5) {
                return Ok(Loaded {
                    pixels: Pixels::PngFile(path.to_path_buf()),
                    w,
                    h,
                    label: label(w, h, "PNG"),
                });
            }
            decode(path, max).map(|(pixels, w, h, sw, sh, _)| Loaded {
                pixels,
                w,
                h,
                label: label(sw, sh, "PNG"),
            })
        }
        Kind::Video => {
            let (png, w, h) = video_frame(path, &meta, max, seek)?;
            Ok(Loaded {
                pixels: Pixels::PngFile(png),
                w,
                h,
                label: format!("{name}  video @ {seek}  {}", human(meta.len())),
            })
        }
        Kind::Other => match decode(path, max) {
            Ok((pixels, w, h, sw, sh, fmt)) => Ok(Loaded {
                pixels,
                w,
                h,
                label: label(sw, sh, &fmt),
            }),
            Err(e) if cfg!(target_os = "macos") => {
                // ImageIO reads what the image crate can't: HEIC, AVIF, PSD, RAW...
                let (png, w, h) = sips(path, max).map_err(|e2| format!("{e}; sips: {e2}"))?;
                let kind = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_uppercase())
                    .unwrap_or_default();
                Ok(Loaded {
                    pixels: Pixels::Png(png),
                    w,
                    h,
                    label: format!("{name}  {kind}  {}", human(meta.len())),
                })
            }
            Err(e) => Err(e),
        },
    }
}

/// A PNG in the cache that will never change: what a host that keeps
/// drawing a path (a chat transcript redrawn on scroll) can safely hold.
pub struct Snapshot {
    pub file: PathBuf,
    pub w: u32,
    pub h: u32,
    pub label: String,
}

/// Most bytes one snapshot takes unless asked otherwise. A host may carry
/// the picture itself: Claude Code allows 2 MiB of PNG per drawing, so two
/// of these always fit.
pub const SNAPSHOT_BUDGET: usize = 1 << 20;

/// Load `path` and leave it as an immutable PNG sized for `max` pixels and
/// at most `budget` bytes: a small PNG is cloned (copy-on-write on
/// APFS), anything else encoded, and shrunk further if it is still too big.
pub fn snapshot(
    path: &Path,
    max: (u32, u32),
    seek: Seek,
    budget: usize,
) -> Result<Snapshot, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let img = load(path, max, seek)?;
    let dir = cache_dir();
    let png_len = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.len() as usize)
            .unwrap_or(usize::MAX)
    };
    if let Pixels::PngFile(p) = &img.pixels
        && p.starts_with(&dir)
        && png_len(p) <= budget
    {
        // Video thumbnails are cache entries already.
        return Ok(Snapshot {
            file: p.clone(),
            w: img.w,
            h: img.h,
            label: img.label,
        });
    }
    let mut h = std::hash::DefaultHasher::new();
    (path, meta.len(), meta.modified().ok(), img.w, img.h, budget).hash(&mut h);
    let out = dir.join(format!("{:016x}.png", h.finish()));
    if let Some((w, h)) = fs::File::open(&out).ok().and_then(|mut f| {
        let mut head = [0u8; 64];
        let n = read_up_to(&mut f, &mut head).ok()?;
        png_size(&head[..n])
    }) {
        return Ok(Snapshot {
            file: out,
            w,
            h,
            label: img.label,
        });
    }
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = out.with_extension("part.png");
    let (w, h) = match img.pixels {
        Pixels::PngFile(p) if png_len(&p) <= budget => {
            fs::copy(&p, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
            (img.w, img.h)
        }
        Pixels::Png(bytes) if bytes.len() <= budget => {
            fs::write(&tmp, &bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
            (img.w, img.h)
        }
        pixels => {
            let decoded = match pixels {
                Pixels::PngFile(p) => {
                    image::open(&p).map_err(|e| format!("{}: {e}", p.display()))?
                }
                Pixels::Png(bytes) => image::load_from_memory(&bytes).map_err(|e| e.to_string())?,
                Pixels::Rgba(rgba) => DynamicImage::ImageRgba8(
                    image::RgbaImage::from_raw(img.w, img.h, rgba)
                        .ok_or("pixel buffer size mismatch")?,
                ),
            };
            let (png, w, h) = compact_png(decoded, budget)?;
            fs::write(&tmp, png).map_err(|e| format!("{}: {e}", tmp.display()))?;
            (w, h)
        }
    };
    fs::rename(&tmp, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    prune(&dir, 512);
    Ok(Snapshot {
        file: out,
        w,
        h,
        label: img.label,
    })
}

/// Encode as small a PNG as is quick to make (RGB when nothing is
/// transparent), scaling down until it fits `budget` bytes.
fn compact_png(mut img: DynamicImage, budget: usize) -> Result<(Vec<u8>, u32, u32), String> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let opaque = !img.color().has_alpha() || img.to_rgba8().pixels().all(|p| p[3] == 255);
    loop {
        let (w, h) = (img.width(), img.height());
        let mut png = Vec::new();
        let enc =
            PngEncoder::new_with_quality(&mut png, CompressionType::Default, FilterType::Adaptive);
        if opaque {
            enc.write_image(img.to_rgb8().as_raw(), w, h, image::ExtendedColorType::Rgb8)
        } else {
            enc.write_image(
                img.to_rgba8().as_raw(),
                w,
                h,
                image::ExtendedColorType::Rgba8,
            )
        }
        .map_err(|e| e.to_string())?;
        if png.len() <= budget || w.max(h) <= 64 {
            return Ok((png, w, h));
        }
        let k = ((budget as f64 / png.len() as f64).sqrt() * 0.92).min(0.9);
        let (nw, nh) = (
            ((w as f64 * k) as u32).max(1),
            ((h as f64 * k) as u32).max(1),
        );
        img = img.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
    }
}

enum Kind {
    Png,
    Video,
    Other,
}

fn sniff(head: &[u8], path: &Path) -> Kind {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Kind::Png;
    }
    let at = |i: usize, s: &[u8]| head.get(i..i + s.len()) == Some(s);
    if at(4, b"ftyp") {
        // ISO media: HEIF/AVIF stills share the container with MP4/MOV.
        let still = [
            &b"heic"[..],
            b"heix",
            b"heim",
            b"heis",
            b"hevc",
            b"hevx",
            b"mif1",
            b"msf1",
            b"avif",
            b"avis",
        ];
        return if still.iter().any(|b| at(8, b)) {
            Kind::Other
        } else {
            Kind::Video
        };
    }
    if at(0, b"\x1a\x45\xdf\xa3") // Matroska / WebM
        || (at(0, b"RIFF") && at(8, b"AVI "))
        || at(0, b"FLV")
        || at(0, b"\x30\x26\xb2\x75") // ASF / WMV
        || at(0, b"\x00\x00\x01\xba") // MPEG program stream
        || (head.first() == Some(&0x47) && path_ext_in(path, &["ts", "m2ts", "mts"]))
    {
        return Kind::Video;
    }
    if path_ext_in(
        path,
        &[
            "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts",
            "mts", "3gp", "ogv",
        ],
    ) {
        return Kind::Video;
    }
    Kind::Other
}

fn path_ext_in(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn png_size(head: &[u8]) -> Option<(u32, u32)> {
    if head.get(12..16)? != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(head.get(16..20)?.try_into().ok()?);
    let h = u32::from_be_bytes(head.get(20..24)?.try_into().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Whether a `w`×`h` image is close enough to the box that shrinking it
/// first isn't worth the work.
fn fits(w: u32, h: u32, max: (u32, u32), slack: f32) -> bool {
    w as f32 <= max.0 as f32 * slack && h as f32 <= max.1 as f32 * slack
}

/// Decode with the image crate, honour EXIF orientation, shrink to fit.
/// Returns pixels, their size, the source size and the format name.
fn decode(path: &Path, max: (u32, u32)) -> Result<(Pixels, u32, u32, u32, u32, String), String> {
    let err = |e: image::ImageError| format!("{}: {e}", path.display());
    let reader = ImageReader::new(BufReader::new(
        File::open(path).map_err(|e| format!("{}: {e}", path.display()))?,
    ))
    .with_guessed_format()
    .map_err(|e| format!("{}: {e}", path.display()))?;
    let fmt = reader
        .format()
        .map(|f| format!("{f:?}").to_uppercase())
        .unwrap_or_default();
    let mut decoder = reader.into_decoder().map_err(err)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(err)?;
    img.apply_orientation(orientation);
    let (sw, sh) = (img.width(), img.height());
    if !fits(sw, sh, max, 1.0) {
        img = img.thumbnail(max.0.max(1), max.1.max(1));
    }
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((Pixels::Rgba(rgba.into_raw()), w, h, sw, sh, fmt))
}

/// Encode RGBA as PNG, favouring speed over size (for in-band transfer).
pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(rgba, w, h, image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Convert with macOS `sips` to a PNG no larger than the box.
fn sips(path: &Path, max: (u32, u32)) -> Result<(Vec<u8>, u32, u32), String> {
    let tmp = std::env::temp_dir().join(format!(
        "imgpeek-{}-{:x}.png",
        std::process::id(),
        crate::kitty::new_id()
    ));
    let mut cmd = Command::new("sips");
    cmd.args(["-s", "format", "png"]);
    // `-Z` caps the longest side and enlarges small images too, so pass the
    // longest side that fits the box, and only when shrinking.
    let longest = match sips_size(path) {
        Some((w, h)) if fits(w, h, max, 1.0) => None,
        Some((w, h)) => {
            Some((w.max(h) as f64 * (max.0 as f64 / w as f64).min(max.1 as f64 / h as f64)) as u32)
        }
        None => Some(max.0.min(max.1)),
    };
    if let Some(n) = longest {
        cmd.args(["-Z", &n.max(1).to_string()]);
    }
    let out = cmd
        .arg(path)
        .arg("--out")
        .arg(&tmp)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let png = fs::read(&tmp);
    let _ = fs::remove_file(&tmp);
    let png = match png {
        Ok(p) if out.status.success() => p,
        _ => return Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    };
    let (w, h) = png_size(&png).ok_or("sips wrote no PNG")?;
    Ok((png, w, h))
}

fn sips_size(path: &Path) -> Option<(u32, u32)> {
    let o = Command::new("sips")
        .args(["-g", "pixelWidth", "-g", "pixelHeight"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&o.stdout);
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key)?.trim().parse::<u32>().ok())
    };
    Some((get("pixelWidth:")?, get("pixelHeight:")?))
}

/// A PNG of one frame, cached by file identity, seek and size bucket.
fn video_frame(
    path: &Path,
    meta: &fs::Metadata,
    max: (u32, u32),
    seek: Seek,
) -> Result<(PathBuf, u32, u32), String> {
    // Buckets keep the cache useful across slightly different pane sizes.
    let want = max.0.max(max.1);
    let bucket = [480u32, 960, 1920]
        .into_iter()
        .find(|&b| b >= want)
        .unwrap_or(3840);
    let dir = cache_dir();
    let mut h = std::hash::DefaultHasher::new();
    (
        path,
        meta.len(),
        meta.modified().ok(),
        format!("{seek:?}"),
        bucket,
    )
        .hash(&mut h);
    let out = dir.join(format!("{:016x}.png", h.finish()));
    if let Some(size) = fs::File::open(&out).ok().and_then(|mut f| {
        let mut head = [0u8; 24];
        f.read_exact(&mut head).ok()?;
        png_size(&head)
    }) {
        return Ok((out, size.0, size.1));
    }
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;

    let at = match seek {
        Seek::Secs(s) => s,
        Seek::Fraction(f) => mp4_duration(path)
            .or_else(|| duration(path))
            .map_or(0.0, |d| d * f),
    };
    let tmp = out.with_extension("part.png");
    let extract = |at: f64| -> Result<(), String> {
        let o = Command::new("ffmpeg")
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-noaccurate_seek", "-ss", &format!("{at:.3}"), "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn", "-vf"])
            .arg(format!("scale=w='min({bucket},iw)':h='min({bucket},ih)':force_original_aspect_ratio=decrease"))
            .args(["-f", "image2", "-c:v", "png", "-update", "1", "-y"])
            .arg(&tmp)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        if o.status.success() && fs::metadata(&tmp).is_ok_and(|m| m.len() > 0) {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(format!(
                "ffmpeg: {}",
                if msg.is_empty() {
                    "no frame decoded"
                } else {
                    &msg
                }
            ))
        }
    };
    // Past the end of a short clip there is no frame; fall back to the start.
    extract(at).or_else(|e| if at > 0.0 { extract(0.0) } else { Err(e) })?;
    fs::rename(&tmp, &out).map_err(|e| e.to_string())?;
    prune(&dir, 512);
    let mut head = [0u8; 24];
    File::open(&out)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| e.to_string())?;
    let (w, h) = png_size(&head).ok_or("ffmpeg wrote no PNG")?;
    Ok((out, w, h))
}

/// Duration of an MP4/MOV from its movie header (`moov/mvhd`), which saves
/// launching ffprobe for the most common containers.
fn mp4_duration(path: &Path) -> Option<f64> {
    use std::io::{Seek as _, SeekFrom};
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    // Find box `kind` among the boxes in [pos, end); returns its payload span.
    let mut find = |mut pos: u64, end: u64, kind: &[u8; 4]| -> Option<(u64, u64)> {
        while pos + 8 <= end {
            f.seek(SeekFrom::Start(pos)).ok()?;
            let mut h = [0u8; 16];
            f.read_exact(&mut h[..8]).ok()?;
            let (mut size, mut header) = (u32::from_be_bytes(h[..4].try_into().ok()?) as u64, 8);
            if size == 1 {
                f.read_exact(&mut h[8..]).ok()?;
                (size, header) = (u64::from_be_bytes(h[8..].try_into().ok()?), 16);
            } else if size == 0 {
                size = end - pos;
            }
            if size < header {
                return None;
            }
            if &h[4..8] == kind {
                return Some((pos + header, pos + size.min(end - pos)));
            }
            pos = pos.checked_add(size)?;
        }
        None
    };
    let (start, end) = find(0, len, b"moov")?;
    let (mvhd, _) = find(start, end, b"mvhd")?;
    f.seek(SeekFrom::Start(mvhd)).ok()?;
    let mut b = [0u8; 32];
    f.read_exact(&mut b).ok()?;
    let be32 = |i: usize| u32::from_be_bytes(b[i..i + 4].try_into().unwrap());
    let (scale, dur) = if b[0] == 1 {
        (be32(20), u64::from_be_bytes(b[24..32].try_into().unwrap()))
    } else {
        (be32(12), be32(16) as u64)
    };
    let unknown = dur == u32::MAX as u64 || dur == u64::MAX;
    (scale > 0 && dur > 0 && !unknown).then(|| dur as f64 / scale as f64)
}

fn duration(path: &Path) -> Option<f64> {
    let o = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&o.stdout).trim().parse().ok()
}

fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    if cfg!(target_os = "macos") {
        return home.join("Library/Caches/imgpeek");
    }
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cache"))
        .join("imgpeek")
}

/// Keep at most `keep` thumbnails, dropping the oldest.
fn prune(dir: &Path, keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<_> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for (_, p) in &files[..files.len() - keep] {
        let _ = fs::remove_file(p);
    }
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

pub fn human(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.0} KB", b / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MB", b / 1_048_576.0),
        _ => format!("{:.2} GB", b / 1_073_741_824.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_parses_percent_seconds_and_clock() {
        assert!(matches!(Seek::parse("10%"), Some(Seek::Fraction(f)) if (f - 0.1).abs() < 1e-9));
        assert!(matches!(Seek::parse("12.5s"), Some(Seek::Secs(s)) if s == 12.5));
        assert!(matches!(Seek::parse("1:02:03"), Some(Seek::Secs(s)) if s == 3723.0));
        assert!(Seek::parse("150%").is_none());
        assert!(Seek::parse("abc").is_none());
    }

    #[test]
    fn seek_labels_read_as_times() {
        let label = |s: &str| Seek::parse(s).unwrap().to_string();
        assert_eq!(label("4"), "4s");
        assert_eq!(label("12.5"), "12.5s");
        assert_eq!(label("65"), "1:05");
        assert_eq!(label("1:02:03.5"), "1:02:03.5");
        assert_eq!(label("10%"), "10%");
        assert_eq!(label("33%"), "33%");
    }

    #[test]
    fn png_size_reads_ihdr() {
        let mut head = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        head.extend_from_slice(&640u32.to_be_bytes());
        head.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_size(&head), Some((640, 480)));
        assert_eq!(png_size(&head[..20]), None);
    }

    #[test]
    fn mp4_duration_matches_container() {
        let dir = std::env::temp_dir().join(format!("imgpeek-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (name, extra) in [
            ("a.mp4", &[][..]),
            ("b.mov", &["-movflags", "+faststart"][..]),
        ] {
            let out = dir.join(name);
            let ok = Command::new("ffmpeg")
                .args([
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=64x48:rate=10",
                    "-t",
                    "3.5",
                ])
                .args(extra)
                .arg(&out)
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                eprintln!("ffmpeg unavailable; skipping");
                return;
            }
            let d = mp4_duration(&out).expect("duration");
            assert!((d - 3.5).abs() < 0.15, "{name}: {d}");
        }
        assert_eq!(mp4_duration(Path::new("Cargo.toml")), None);
        let _ = fs::remove_dir_all(dir);
    }
}
