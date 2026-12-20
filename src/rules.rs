//! Facts of a file and the arithmetic of the edits: the type sniff, the frame counts, the ICC gamut test, the
//! first decodable audio stream, the crop and trim arithmetic, the PNG header. No library runs here: these
//! functions read bytes and numbers only, so they are safe on any upload. No limit or choice is here: the caller
//! sends them in each `/v1/media/run` request.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------- crop (core's VideoCrop)

/// The part of a video to keep, as fractions of the upright video's width and height.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crop {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

impl Crop {
    /// Finite, not negative, each side at least `min_side`, at most `tolerance` past an edge.
    pub fn is_inside(&self, min_side: f64, tolerance: f64) -> bool {
        let Crop { left, top, width, height } = *self;
        [left, top, width, height].iter().all(|v| v.is_finite())
            && left >= 0.0
            && top >= 0.0
            && width >= min_side
            && height >= min_side
            && left + width <= 1.0 + tolerance
            && top + height <= 1.0 + tolerance
    }

    /// An FFmpeg `crop` filter of the autorotated input; a crop a hair past the edge is pulled back inside.
    pub fn ffmpeg_filter(&self) -> String {
        format!(
            "crop=iw*{:.6}:ih*{:.6}:iw*{:.6}:ih*{:.6}",
            self.width.min(1.0 - self.left),
            self.height.min(1.0 - self.top),
            self.left,
            self.top
        )
    }
}

// ---------------------------------------------------------------- trim (core's VideoTrim)

/// The span of a video to keep, in milliseconds of the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trim {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl Trim {
    /// core's VideoTrim.within: the span asked for in a video `duration_ms` long; None when it lies outside the
    /// video (an end at most `end_tolerance_ms` past it means the end) or is shorter than `min_span_ms`.
    pub fn within_limits(start_ms: Option<i64>, end_ms: Option<i64>, duration_ms: i64, end_tolerance_ms: i64, min_span_ms: i64) -> Option<Trim> {
        let start = start_ms.unwrap_or(0);
        let end = end_ms.map_or(duration_ms, |e| e.min(duration_ms));
        let inside = start >= 0 && end >= 0 && end_ms.is_none_or(|e| e <= duration_ms + end_tolerance_ms);
        (inside && end.checked_sub(start)? >= min_span_ms).then_some(Trim { start_ms: start as u64, end_ms: end as u64 })
    }

    pub fn keeps_all_of(&self, duration_ms: i64) -> bool {
        self.start_ms == 0 && self.end_ms as i64 >= duration_ms
    }

    pub fn span_seconds(&self) -> f64 {
        (self.end_ms - self.start_ms) as f64 / 1000.0
    }
}

/// core's VideoTrim.millis: a length in seconds, in whole milliseconds.
pub fn millis(seconds: f64) -> i64 {
    (seconds * 1000.0).round() as i64
}

// ---------------------------------------------------------------- PNG header (core's PngHeader)

/// Rounding slack of a ratio comparison.
const RATIO_EPSILON: f64 = 1e-9;

/// The declared size of a PNG (from its first 24 bytes), when it is positive and at most `max_side` a side.
pub fn png_header_within(head: &[u8], max_side: u32) -> Option<(u32, u32)> {
    const SIG_IHDR: [u8; 16] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
    if head.len() < 24 || head[..16] != SIG_IHDR {
        return None;
    }
    let w = i32::from_be_bytes(head[16..20].try_into().unwrap());
    let h = i32::from_be_bytes(head[20..24].try_into().unwrap());
    (w > 0 && h > 0 && w as u32 <= max_side && h as u32 <= max_side).then_some((w as u32, h as u32))
}

/// `w / h` within `tolerance` (relative) of `aspect[0] / aspect[1]`.
pub fn ratio_within(w: u32, h: u32, aspect: [f64; 2], tolerance: f64) -> bool {
    let want = aspect[0] / aspect[1];
    ((w as f64 / h as f64) - want).abs() / want <= tolerance + RATIO_EPSILON
}

// ---------------------------------------------------------------- type names (core's UploadMimeAllowlist)

/// core's normalize: lower case, no parameters, `image/jpg` is `image/jpeg`.
pub fn normalize_type(t: &str) -> String {
    let base = t.split(';').next().unwrap_or("").trim().to_lowercase();
    if base == "image/jpg" { "image/jpeg".into() } else { base }
}

// ---------------------------------------------------------------- type sniff (not in core)

/// The real type of a file from its first bytes. Core trusts the type that the client sends; the service reads the
/// file. The names are those of core's default allowlists. None: a type the service does not know.
pub fn sniff_type(head: &[u8]) -> Option<&'static str> {
    let at = |i: usize, s: &[u8]| head.len() >= i + s.len() && &head[i..i + s.len()] == s;
    if at(0, &[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if at(0, &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']) {
        return Some("image/png");
    }
    if at(0, b"GIF87a") || at(0, b"GIF89a") {
        return Some("image/gif");
    }
    if at(0, b"RIFF") && at(8, b"WEBP") {
        return Some("image/webp");
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some("video/x-msvideo");
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        // EBML: the DocType element (0x4282) says "webm" or "matroska".
        let doc = head.windows(6).position(|w| w[..2] == [0x42, 0x82]).map(|i| &head[i + 3..]);
        return Some(match doc {
            Some(d) if d.starts_with(b"webm") => "video/webm",
            _ => "video/x-matroska",
        });
    }
    if at(0, b"FLV\x01") {
        return Some("video/x-flv");
    }
    if at(0, &[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11]) {
        return Some("video/x-ms-wmv");
    }
    if at(4, b"ftyp") {
        return ftyp_type(head);
    }
    // Old QuickTime files start with another atom.
    if [b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot"].iter().any(|a| at(4, *a)) {
        return Some("video/quicktime");
    }
    None
}

fn heic_brand(b: &[u8]) -> bool {
    matches!(b, b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx")
}

fn ftyp_type(head: &[u8]) -> Option<&'static str> {
    if head.len() < 12 {
        return None;
    }
    let size = u32::from_be_bytes(head[0..4].try_into().unwrap()) as usize;
    let major = &head[8..12];
    let end = size.clamp(16, head.len());
    let compatible: Vec<&[u8]> = (16..end).step_by(4).filter(|i| i + 4 <= end).map(|i| &head[i..i + 4]).collect();
    if heic_brand(major) {
        return Some("image/heic");
    }
    if matches!(major, b"avif" | b"avis") {
        return Some("image/avif");
    }
    if matches!(major, b"mif1" | b"msf1" | b"mif2") {
        if compatible.iter().any(|b| heic_brand(b)) {
            return Some("image/heic");
        }
        if compatible.iter().any(|b| matches!(*b, b"avif" | b"avis")) {
            return Some("image/avif");
        }
        return Some("image/heif");
    }
    if major == b"qt  " {
        return Some("video/quicktime");
    }
    if major.starts_with(b"3gp") || major.starts_with(b"3g2") {
        return Some("video/3gpp");
    }
    if major.starts_with(b"M4V") {
        return Some("video/x-m4v");
    }
    if major.starts_with(b"M4A") || major.starts_with(b"M4B") {
        return Some("audio/mp4");
    }
    Some("video/mp4")
}

/// The file extension that core's storage gives a type.
pub fn extension(t: &str) -> &'static str {
    match t {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/avif" => "avif",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/x-msvideo" => "avi",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/x-flv" => "flv",
        "video/x-ms-wmv" => "wmv",
        "video/3gpp" => "3gp",
        "video/x-m4v" => "m4v",
        _ => "bin",
    }
}

// ---------------------------------------------------------------- animated images (not core's test)

/// The number of frames of a GIF, counted from its blocks (no decode), at most `limit`. Core asks ffprobe for
/// `nb_frames` (`isAnimatedImage`); this gives the same answer without a probe.
pub fn gif_frames(data: &[u8], limit: usize) -> usize {
    if data.len() < 13 || !(data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return 0;
    }
    let mut i = 13;
    if data[10] & 0x80 != 0 {
        i += 3 << ((data[10] & 7) + 1);
    }
    let mut frames = 0;
    let skip_sub_blocks = |mut i: usize| -> Option<usize> {
        loop {
            let n = *data.get(i)? as usize;
            i += 1;
            if n == 0 {
                return Some(i);
            }
            i += n;
        }
    };
    while let Some(&b) = data.get(i) {
        match b {
            0x2C => {
                frames += 1;
                if frames >= limit {
                    return frames;
                }
                let Some(&flags) = data.get(i + 9) else { break };
                i += 10;
                if flags & 0x80 != 0 {
                    i += 3 << ((flags & 7) + 1);
                }
                i += 1; // LZW minimum code size
                match skip_sub_blocks(i) {
                    Some(n) => i = n,
                    None => break,
                }
            }
            0x21 => match skip_sub_blocks(i + 2) {
                Some(n) => i = n,
                None => break,
            },
            _ => break, // 0x3B trailer, or bad data
        }
    }
    frames
}

/// A WebP with the animation flag and at least two ANMF chunks.
pub fn webp_animated(data: &[u8]) -> bool {
    webp_frames(data, 2) > 1
}

/// The number of ANMF frames of an animated WebP (VP8X with the animation flag), at most `limit`; 0 otherwise.
pub fn webp_frames(data: &[u8], limit: usize) -> usize {
    if data.len() < 30 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" || &data[12..16] != b"VP8X" {
        return 0;
    }
    if data[20] & 0x02 == 0 {
        return 0;
    }
    let mut frames = 0;
    let mut i = 12;
    while i + 8 <= data.len() && frames < limit {
        let size = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
        if &data[i..i + 4] == b"ANMF" {
            frames += 1;
        }
        i = i.saturating_add(8).saturating_add(size).saturating_add(size & 1);
    }
    frames
}

// ---------------------------------------------------------------- audio

fn lower(v: &Value) -> String {
    v.as_str().unwrap_or("").trim().to_lowercase()
}

/// The audio stream that core uses: the first audio stream whose codec FFmpeg knows and can decode.
pub fn first_decodable_audio(probe: &Value) -> Option<&Value> {
    probe["audio_streams"].as_array()?.iter().find(|a| {
        a["decodable"].as_bool().unwrap_or(false) && !matches!(lower(&a["codec"]).as_str(), "" | "unknown" | "none")
    })
}

// ---------------------------------------------------------------- ICC gamut (core's IccGamut)

const SRGB_PRIMARIES: [(f64, f64, f64); 3] =
    [(0.4361, 0.2225, 0.0139), (0.3851, 0.7169, 0.0971), (0.1431, 0.0606, 0.7141)];
const GAMUT_TOLERANCE: f64 = 0.002;

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn chromaticity((x, y, z): (f64, f64, f64)) -> (f64, f64) {
    let s = x + y + z;
    (x / s, y / s)
}

fn inside_srgb(p: (f64, f64)) -> bool {
    (0..3).all(|i| {
        let a = chromaticity(SRGB_PRIMARIES[i]);
        let b = chromaticity(SRGB_PRIMARIES[(i + 1) % 3]);
        let cross = (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0);
        cross / (b.0 - a.0).hypot(b.1 - a.1) >= -GAMUT_TOLERANCE
    })
}

/// True when a colorant lies outside the sRGB triangle, or the RGB profile has no colorant tags (table-based).
/// Non-RGB and malformed profiles are false.
pub fn icc_wider_than_srgb(icc: &[u8]) -> bool {
    icc_wider(icc).unwrap_or(false)
}

fn icc_wider(icc: &[u8]) -> Option<bool> {
    let count = be_u32(icc, 128)? as i32;
    if be_u32(icc, 16)? != u32::from_be_bytes(*b"RGB ") || count <= 0 {
        return Some(false);
    }
    let tags = [*b"rXYZ", *b"gXYZ", *b"bXYZ"].map(u32::from_be_bytes);
    let mut entries = Vec::new();
    for i in 0..count as usize {
        let entry = 132 + i * 12;
        if tags.contains(&be_u32(icc, entry)?) {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return Some(true);
    }
    let mut sigs: Vec<u32> = entries.iter().filter_map(|e| be_u32(icc, *e)).collect();
    sigs.sort();
    sigs.dedup();
    if entries.len() != 3 || sigs.len() != 3 {
        return Some(false);
    }
    let mut all_inside = true;
    for e in entries {
        let offset = be_u32(icc, e + 4)? as usize;
        if be_u32(icc, offset)? != u32::from_be_bytes(*b"XYZ ") {
            return None;
        }
        let fixed = |at: usize| be_u32(icc, at).map(|v| v as i32 as f64 / 65536.0);
        let p = chromaticity((fixed(offset + 8)?, fixed(offset + 12)?, fixed(offset + 16)?));
        all_inside &= inside_srgb(p);
    }
    Some(!all_inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_matches_core() {
        let c = |l, t, w, h| Crop { left: l, top: t, width: w, height: h };
        assert!(c(0.0, 0.0, 1.0, 1.0).is_inside(0.01, 1e-6));
        assert!(c(0.5, 0.5, 0.5, 0.5 + 1e-7).is_inside(0.01, 1e-6));
        assert!(!c(0.5, 0.5, 0.5, 0.5 + 1e-5).is_inside(0.01, 1e-6));
        assert!(!c(0.0, 0.0, 0.009, 1.0).is_inside(0.01, 1e-6));
        assert!(!c(-0.1, 0.0, 0.5, 0.5).is_inside(0.01, 1e-6));
        assert!(!c(f64::NAN, 0.0, 0.5, 0.5).is_inside(0.01, 1e-6));
        assert_eq!(c(0.5, 0.0, 0.5000001, 1.0).ffmpeg_filter(), "crop=iw*0.500000:ih*1.000000:iw*0.500000:ih*0.000000");
    }

    /// core's VideoTrimTest.
    #[test]
    fn trim_matches_core() {
        assert_eq!(Trim::within_limits(Some(1000), Some(5000), 10_000, 200, 100), Some(Trim { start_ms: 1000, end_ms: 5000 }));
        assert_eq!(Trim::within_limits(None, None, 10_000, 200, 100), Some(Trim { start_ms: 0, end_ms: 10_000 }));
        assert_eq!(Trim::within_limits(Some(2000), None, 10_000, 200, 100), Some(Trim { start_ms: 2000, end_ms: 10_000 }));
        // an end within the tolerance is pulled back to the end; past it, refused
        assert_eq!(Trim::within_limits(Some(0), Some(10_200), 10_000, 200, 100), Some(Trim { start_ms: 0, end_ms: 10_000 }));
        assert_eq!(Trim::within_limits(Some(0), Some(10_201), 10_000, 200, 100), None);
        // too short, negative, reversed
        assert_eq!(Trim::within_limits(Some(1000), Some(1099), 10_000, 200, 100), None);
        assert_eq!(Trim::within_limits(Some(1000), Some(1100), 10_000, 200, 100), Some(Trim { start_ms: 1000, end_ms: 1100 }));
        assert_eq!(Trim::within_limits(Some(-1), Some(5000), 10_000, 200, 100), None);
        assert_eq!(Trim::within_limits(Some(0), Some(-5), 10_000, 200, 100), None);
        assert_eq!(Trim::within_limits(Some(5000), Some(1000), 10_000, 200, 100), None);
        assert_eq!(Trim::within_limits(Some(0), Some(i64::MIN), 10_000, 200, 100), None);
        assert!(Trim { start_ms: 0, end_ms: 10_000 }.keeps_all_of(10_000));
        assert!(!Trim { start_ms: 1, end_ms: 10_000 }.keeps_all_of(10_000));
        assert_eq!(millis(1.2345), 1235);
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b
    }

    /// core's overlay check: a PNG header of at most 4096 a side, 9:16 within 2 %.
    #[test]
    fn overlay_header() {
        let overlay = |head: &[u8]| png_header_within(head, 4096).is_some_and(|(w, h)| ratio_within(w, h, [9.0, 16.0], 0.02));
        assert!(overlay(&png(1080, 1920)));
        assert!(overlay(&png(1101, 1920))); // +1.96 %
        assert!(!overlay(&png(1103, 1920)));
        assert!(!overlay(&png(2304, 4097)));
        assert!(!overlay(&png(0, 1920)));
        assert!(!overlay(&png(1080, 1920)[..20]));
        assert!(!overlay(b"GIF89a................."));
    }

    #[test]
    fn type_names() {
        assert_eq!(normalize_type(" Image/JPG ; q=1"), "image/jpeg");
    }

    #[test]
    fn sniff() {
        let ftyp = |major: &[u8; 4], compat: &[&[u8; 4]]| {
            let mut b = ((16 + 4 * compat.len()) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(b"ftyp");
            b.extend_from_slice(major);
            b.extend_from_slice(&[0, 0, 0, 0]);
            for c in compat {
                b.extend_from_slice(*c);
            }
            b.extend_from_slice(&[0; 16]);
            b
        };
        assert_eq!(sniff_type(&ftyp(b"heic", &[b"mif1"])), Some("image/heic"));
        assert_eq!(sniff_type(&ftyp(b"mif1", &[b"heic"])), Some("image/heic"));
        assert_eq!(sniff_type(&ftyp(b"mif1", &[b"miaf"])), Some("image/heif"));
        assert_eq!(sniff_type(&ftyp(b"avif", &[])), Some("image/avif"));
        assert_eq!(sniff_type(&ftyp(b"qt  ", &[b"qt  "])), Some("video/quicktime"));
        assert_eq!(sniff_type(&ftyp(b"isom", &[b"iso2", b"avc1"])), Some("video/mp4"));
        assert_eq!(sniff_type(&ftyp(b"3gp4", &[])), Some("video/3gpp"));
        assert_eq!(sniff_type(&ftyp(b"M4V ", &[])), Some("video/x-m4v"));
        assert_eq!(sniff_type(b"\xFF\xD8\xFF\xE0\0\x10JFIF"), Some("image/jpeg"));
        assert_eq!(sniff_type(b"GIF89a\x01\0\x01\0"), Some("image/gif"));
        assert_eq!(sniff_type(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_type(b"RIFF\0\0\0\0AVI LIST"), Some("video/x-msvideo"));
        assert_eq!(sniff_type(b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01\x42\x82\x84webm"), Some("video/webm"));
        assert_eq!(sniff_type(b"\x1A\x45\xDF\xA3\xA3\x42\x82\x88matroska"), Some("video/x-matroska"));
        assert_eq!(sniff_type(b"\0\0\0\x08wide\0\0\0\0mdat"), Some("video/quicktime"));
        assert_eq!(sniff_type(b"%PDF-1.7"), None);
        assert_eq!(sniff_type(b""), None);
    }

    #[test]
    fn gif_frame_count() {
        // header, logical screen (no colour table), then image descriptors with one empty sub-block each
        let mut g = b"GIF89a\x01\0\x01\0\0\0\0".to_vec();
        let image = [0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 0x44, 0];
        g.extend_from_slice(&[0x21, 0xFF, 11]);
        g.extend_from_slice(b"NETSCAPE2.0");
        g.extend_from_slice(&[3, 1, 0, 0, 0]);
        g.extend_from_slice(&image);
        assert_eq!(gif_frames(&g, 10), 1);
        g.extend_from_slice(&[0x21, 0xF9, 4, 0, 10, 0, 0, 0]);
        g.extend_from_slice(&image);
        g.push(0x3B);
        assert_eq!(gif_frames(&g, 10), 2);
        assert_eq!(gif_frames(&g[..20], 10), 0);
    }

    fn icc_with(colorants: &[([u8; 4], (f64, f64, f64))], space: &[u8; 4]) -> Vec<u8> {
        let mut icc = vec![0u8; 132 + 12 * colorants.len()];
        icc[16..20].copy_from_slice(space);
        icc[128..132].copy_from_slice(&(colorants.len() as u32).to_be_bytes());
        for (i, (sig, (x, y, z))) in colorants.iter().enumerate() {
            let offset = icc.len() + 0;
            let entry = 132 + i * 12;
            icc[entry..entry + 4].copy_from_slice(sig);
            icc[entry + 4..entry + 8].copy_from_slice(&(offset as u32).to_be_bytes());
            icc[entry + 8..entry + 12].copy_from_slice(&20u32.to_be_bytes());
            icc.extend_from_slice(b"XYZ \0\0\0\0");
            for v in [x, y, z] {
                icc.extend_from_slice(&((v * 65536.0).round() as i32).to_be_bytes());
            }
        }
        icc
    }

    /// core's IccGamutTest: sRGB is not wider, Display P3 is, a table profile is, a broken one is not.
    #[test]
    fn icc_gamut_matches_core() {
        let srgb = [(*b"rXYZ", (0.4361, 0.2225, 0.0139)), (*b"gXYZ", (0.3851, 0.7169, 0.0971)), (*b"bXYZ", (0.1431, 0.0606, 0.7141))];
        let p3 = [(*b"rXYZ", (0.5151, 0.2412, -0.0011)), (*b"gXYZ", (0.2920, 0.6922, 0.0419)), (*b"bXYZ", (0.1571, 0.0666, 0.7841))];
        assert!(!icc_wider_than_srgb(&icc_with(&srgb, b"RGB ")));
        assert!(icc_wider_than_srgb(&icc_with(&p3, b"RGB ")));
        assert!(!icc_wider_than_srgb(&icc_with(&p3, b"GRAY")));
        assert!(icc_wider_than_srgb(&icc_with(&[(*b"A2B0", (0.0, 0.0, 0.0))], b"RGB ")));
        assert!(!icc_wider_than_srgb(&icc_with(&p3[..2], b"RGB ")));
        assert!(!icc_wider_than_srgb(&icc_with(&[p3[0], p3[0], p3[1]], b"RGB ")));
        assert!(!icc_wider_than_srgb(&[0u8; 20]));
        let mut truncated = icc_with(&p3, b"RGB ");
        truncated.truncate(150);
        assert!(!icc_wider_than_srgb(&truncated));
    }
}
