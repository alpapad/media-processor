//! The fixed rules of the file formats, ported from core: the crop, the trim, the overlay header, the remux rules,
//! the allowlist type names, the ICC gamut test, the WebP ICC embed and the type sniff. No library runs here: these
//! functions read bytes and numbers only, so they are safe on any upload. The limits are not here: the caller sends
//! them in each request.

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

/// Slack for a crop the app computed to end at an edge, whose sum lands a rounding error past it.
const CROP_EDGE_TOLERANCE: f64 = 1e-6;
/// The smallest side a crop may keep, as a fraction of the video.
const CROP_MIN_SIDE: f64 = 0.01;

impl Crop {
    pub fn is_inside_the_video(&self) -> bool {
        let Crop { left, top, width, height } = *self;
        [left, top, width, height].iter().all(|v| v.is_finite())
            && left >= 0.0
            && top >= 0.0
            && width >= CROP_MIN_SIDE
            && height >= CROP_MIN_SIDE
            && left + width <= 1.0 + CROP_EDGE_TOLERANCE
            && top + height <= 1.0 + CROP_EDGE_TOLERANCE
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

/// What the client sends: either end may be missing (and may be negative, which is refused).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrimRequest {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}

/// How far an end may lie past the probed length and still mean the end.
pub const TRIM_END_TOLERANCE_MS: i64 = 200;
/// The shortest span kept: under it FFmpeg can cut no whole frame.
pub const TRIM_MIN_SPAN_MS: i64 = 100;

impl Trim {
    /// core's VideoTrim.within: the span asked for in a video `duration_ms` long; None when it lies outside the
    /// video or is too short.
    pub fn within(start_ms: Option<i64>, end_ms: Option<i64>, duration_ms: i64) -> Option<Trim> {
        let start = start_ms.unwrap_or(0);
        let end = end_ms.map_or(duration_ms, |e| e.min(duration_ms));
        let inside = start >= 0 && end >= 0 && end_ms.is_none_or(|e| e <= duration_ms + TRIM_END_TOLERANCE_MS);
        (inside && end.checked_sub(start)? >= TRIM_MIN_SPAN_MS).then_some(Trim { start_ms: start as u64, end_ms: end as u64 })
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

// ---------------------------------------------------------------- overlay (core's PngHeader and the 9:16 check)

/// Widest side an overlay PNG may declare, which bounds the decode that follows.
pub const OVERLAY_MAX_SIDE: u32 = 4096;
const OVERLAY_RATIO: f64 = 9.0 / 16.0;
const OVERLAY_RATIO_TOLERANCE: f64 = 0.02;
const OVERLAY_RATIO_EPSILON: f64 = 1e-9;

/// The declared size of a PNG (from its first 24 bytes), when it is positive and at most 4096 a side.
pub fn png_header(head: &[u8]) -> Option<(u32, u32)> {
    const SIG_IHDR: [u8; 16] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
    if head.len() < 24 || head[..16] != SIG_IHDR {
        return None;
    }
    let w = i32::from_be_bytes(head[16..20].try_into().unwrap());
    let h = i32::from_be_bytes(head[20..24].try_into().unwrap());
    (w > 0 && h > 0 && w as u32 <= OVERLAY_MAX_SIDE && h as u32 <= OVERLAY_MAX_SIDE).then_some((w as u32, h as u32))
}

/// A PNG of the 9:16 story frame, within 2 %.
pub fn is_overlay_png(head: &[u8]) -> bool {
    png_header(head).is_some_and(|(w, h)| {
        let ratio = w as f64 / h as f64;
        (ratio - OVERLAY_RATIO).abs() / OVERLAY_RATIO <= OVERLAY_RATIO_TOLERANCE + OVERLAY_RATIO_EPSILON
    })
}

// ---------------------------------------------------------------- type names (core's UploadMimeAllowlist)

/// core's normalize: lower case, no parameters, `image/jpg` is `image/jpeg`.
pub fn normalize_type(t: &str) -> String {
    let base = t.split(';').next().unwrap_or("").trim().to_lowercase();
    if base == "image/jpg" { "image/jpeg".into() } else { base }
}

/// An allowlist as core parses it: exact `<prefix><subtype>` entries only.
pub fn parse_allowlist(entries: &[String], prefix: &str) -> Vec<String> {
    entries
        .iter()
        .map(|e| normalize_type(e))
        .filter(|t| !t.contains('*') && t.starts_with(prefix) && t.len() > prefix.len())
        .collect()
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
/// `nb_frames`, which its GIF demuxer does not fill, so core finds no animated GIF; this count does.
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
    if data.len() < 30 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" || &data[12..16] != b"VP8X" {
        return false;
    }
    if data[20] & 0x02 == 0 {
        return false;
    }
    let mut frames = 0;
    let mut i = 12;
    while i + 8 <= data.len() {
        let size = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
        if &data[i..i + 4] == b"ANMF" {
            frames += 1;
            if frames > 1 {
                return true;
            }
        }
        i = i.saturating_add(8).saturating_add(size).saturating_add(size & 1);
    }
    false
}

// ---------------------------------------------------------------- remux (core's VideoRemuxPolicy)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoPath {
    Remux,
    RemuxReencodeAudio,
    Transcode,
}

const H264_PROFILES: [&str; 4] = ["baseline", "constrained baseline", "main", "high"];
/// FFmpeg reports the H.264 level ×10: 42 = level 4.2.
const MAX_H264_LEVEL: i64 = 42;
const SDR_COLOUR_TAGS: [&str; 6] = ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""];
const MAX_FPS: f64 = 60.0;
/// VFR phone captures average slightly above their nominal rate.
const FPS_TOLERANCE: f64 = 0.5;
const MAX_AUDIO_CHANNELS: i64 = 2;

fn lower(v: &Value) -> String {
    v.as_str().unwrap_or("").trim().to_lowercase()
}

/// Java's text of a value in a reason: null, or the value (a double always with a decimal point).
fn java(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap();
            if f.fract() == 0.0 { format!("{f:.1}") } else { format!("{f}") }
        }
        other => other.to_string(),
    }
}

/// The audio stream that core uses: the first audio stream whose codec FFmpeg knows and can decode.
pub fn first_decodable_audio(probe: &Value) -> Option<&Value> {
    probe["audio_streams"].as_array()?.iter().find(|a| {
        a["decodable"].as_bool().unwrap_or(false) && !matches!(lower(&a["codec"]).as_str(), "" | "unknown" | "none")
    })
}

/// core's VideoRemuxPolicy.decide, on the service's probe.
pub fn remux_decision(probe: &Value, max_short_side: u32, max_bitrate: u64) -> (VideoPath, String) {
    if let Some(reason) = video_rejection(probe, max_short_side, max_bitrate) {
        return (VideoPath::Transcode, reason);
    }
    match first_decodable_audio(probe) {
        None => (VideoPath::Remux, "compliant".into()),
        Some(a) => {
            let ok = lower(&a["codec"]) == "aac"
                && lower(&a["profile"]) == "lc"
                && a["channels"].as_i64().is_some_and(|c| c <= MAX_AUDIO_CHANNELS);
            if ok {
                (VideoPath::Remux, "compliant".into())
            } else {
                (
                    VideoPath::RemuxReencodeAudio,
                    format!("audio={}/{}/{}", java(&a["codec"]), java(&a["profile"]), java(&a["channels"])),
                )
            }
        }
    }
}

fn video_rejection(probe: &Value, max_short_side: u32, max_bitrate: u64) -> Option<String> {
    let v = &probe["video"];
    let format = lower(&probe["format_name"]);
    if !format.split(',').any(|f| f == "mp4" || f == "mov") {
        return Some(format!("container={}", java(&probe["format_name"])));
    }
    if lower(&v["codec"]) != "h264" {
        return Some(format!("codec={}", java(&v["codec"])));
    }
    if !H264_PROFILES.contains(&lower(&v["profile"]).as_str()) {
        return Some(format!("profile={}", java(&v["profile"])));
    }
    if v["level"].as_i64().is_none_or(|l| l > MAX_H264_LEVEL) {
        return Some(format!("level={}", java(&v["level"])));
    }
    if lower(&v["pix_fmt"]) != "yuv420p" {
        return Some(format!("pix_fmt={}", java(&v["pix_fmt"])));
    }
    for (key, name) in [("color_transfer", "transfer"), ("color_primaries", "primaries"), ("color_space", "colorspace")]
    {
        if !SDR_COLOUR_TAGS.contains(&lower(&v[key]).as_str()) {
            return Some(format!("{name}={}", java(&v[key])));
        }
    }
    let (Some(w), Some(h)) = (v["width"].as_i64(), v["height"].as_i64()) else {
        return Some("size=unknown".into());
    };
    let short = w.min(h);
    if max_short_side > 0 && short > max_short_side as i64 {
        return Some(format!("short_side={short}"));
    }
    if v["fps"].as_f64().is_none_or(|f| f > MAX_FPS + FPS_TOLERANCE) {
        return Some(format!("fps={}", java(&v["fps"])));
    }
    let bitrate = v["bit_rate"].as_u64().or(probe["bit_rate"].as_u64());
    if bitrate.is_none_or(|b| b > max_bitrate) {
        return Some(format!("bitrate={}", bitrate.map_or("null".into(), |b| b.to_string())));
    }
    None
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

// ---------------------------------------------------------------- WebP ICC (core's WebpIcc)

fn chunk(four_cc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut c = Vec::with_capacity(8 + payload.len() + 1);
    c.extend_from_slice(four_cc);
    c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    c.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        c.push(0);
    }
    c
}

fn vp8x(flags: u8, width: u32, height: u32) -> Vec<u8> {
    let mut p = vec![flags, 0, 0, 0];
    p.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
    p.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
    chunk(b"VP8X", &p)
}

/// Adds an ICC profile to a WebP without one, in libwebp's extended layout: VP8X, ICCP, then the other chunks.
pub fn webp_embed_icc(webp: &[u8], icc: &[u8]) -> Result<Vec<u8>, String> {
    const FLAG_ICC: u8 = 0x20;
    const FLAG_ALPHA: u8 = 0x10;
    let payload = 20;
    if webp.len() < payload + 10 || &webp[0..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        return Err("not a WebP file".into());
    }
    let le16 = |at: usize| u16::from_le_bytes([webp[at], webp[at + 1]]) as u32;
    let (head, rest) = match &webp[12..16] {
        b"VP8X" => {
            if webp[payload] & FLAG_ICC != 0 {
                return Err("the WebP already has an ICC profile".into());
            }
            let mut h = webp[12..payload + 10].to_vec();
            h[8] |= FLAG_ICC;
            (h, payload + 10)
        }
        b"VP8 " => (vp8x(FLAG_ICC, le16(payload + 6) & 0x3FFF, le16(payload + 8) & 0x3FFF), 12),
        b"VP8L" => {
            let bits = u32::from_le_bytes(webp[payload + 1..payload + 5].try_into().unwrap());
            let flags = FLAG_ICC | if bits & (1 << 28) != 0 { FLAG_ALPHA } else { 0 };
            (vp8x(flags, (bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1), 12)
        }
        other => return Err(format!("unexpected first WebP chunk {:?}", String::from_utf8_lossy(other))),
    };
    let mut body = b"WEBP".to_vec();
    body.extend_from_slice(&head);
    body.extend_from_slice(&chunk(b"ICCP", icc));
    body.extend_from_slice(&webp[rest..]);
    Ok(chunk(b"RIFF", &body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn crop_matches_core() {
        let c = |l, t, w, h| Crop { left: l, top: t, width: w, height: h };
        assert!(c(0.0, 0.0, 1.0, 1.0).is_inside_the_video());
        assert!(c(0.5, 0.5, 0.5, 0.5 + 1e-7).is_inside_the_video());
        assert!(!c(0.5, 0.5, 0.5, 0.5 + 1e-5).is_inside_the_video());
        assert!(!c(0.0, 0.0, 0.009, 1.0).is_inside_the_video());
        assert!(!c(-0.1, 0.0, 0.5, 0.5).is_inside_the_video());
        assert!(!c(f64::NAN, 0.0, 0.5, 0.5).is_inside_the_video());
        assert_eq!(c(0.5, 0.0, 0.5000001, 1.0).ffmpeg_filter(), "crop=iw*0.500000:ih*1.000000:iw*0.500000:ih*0.000000");
    }

    /// core's VideoTrimTest.
    #[test]
    fn trim_matches_core() {
        assert_eq!(Trim::within(Some(1000), Some(5000), 10_000), Some(Trim { start_ms: 1000, end_ms: 5000 }));
        assert_eq!(Trim::within(None, None, 10_000), Some(Trim { start_ms: 0, end_ms: 10_000 }));
        assert_eq!(Trim::within(Some(2000), None, 10_000), Some(Trim { start_ms: 2000, end_ms: 10_000 }));
        // an end within the tolerance is pulled back to the end; past it, refused
        assert_eq!(Trim::within(Some(0), Some(10_200), 10_000), Some(Trim { start_ms: 0, end_ms: 10_000 }));
        assert_eq!(Trim::within(Some(0), Some(10_201), 10_000), None);
        // too short, negative, reversed
        assert_eq!(Trim::within(Some(1000), Some(1099), 10_000), None);
        assert_eq!(Trim::within(Some(1000), Some(1100), 10_000), Some(Trim { start_ms: 1000, end_ms: 1100 }));
        assert_eq!(Trim::within(Some(-1), Some(5000), 10_000), None);
        assert_eq!(Trim::within(Some(0), Some(-5), 10_000), None);
        assert_eq!(Trim::within(Some(5000), Some(1000), 10_000), None);
        assert_eq!(Trim::within(Some(0), Some(i64::MIN), 10_000), None);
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

    #[test]
    fn overlay_header() {
        assert!(is_overlay_png(&png(1080, 1920)));
        assert!(is_overlay_png(&png(1101, 1920))); // +1.96 %
        assert!(!is_overlay_png(&png(1103, 1920)));
        assert!(!is_overlay_png(&png(2304, 4097)));
        assert!(!is_overlay_png(&png(0, 1920)));
        assert!(!is_overlay_png(&png(1080, 1920)[..20]));
        assert!(!is_overlay_png(b"GIF89a................."));
    }

    /// core's UploadMimeAllowlistTest.
    #[test]
    fn type_names() {
        assert_eq!(normalize_type(" Image/JPG ; q=1"), "image/jpeg");
        let list = parse_allowlist(&["image/*".into(), "video/mp4".into(), "image/png".into(), "image/".into()], "image/");
        assert_eq!(list, vec!["image/png"]);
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

    fn probe() -> Value {
        json!({
            "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "bit_rate": 4_200_000,
            "video": { "codec": "h264", "profile": "High", "level": 40, "pix_fmt": "yuv420p",
                       "color_transfer": "bt709", "color_primaries": "bt709", "color_space": "bt709",
                       "width": 1920, "height": 1080, "fps": 30.0, "bit_rate": 4_000_000 },
            "audio_streams": [{ "codec": "aac", "profile": "LC", "channels": 2, "decodable": true }],
        })
    }

    /// core's VideoRemuxPolicyTest table.
    #[test]
    fn remux_matches_core() {
        let case = |change: &dyn Fn(&mut Value)| {
            let mut p = probe();
            change(&mut p);
            let (path, reason) = remux_decision(&p, 1080, 8_000_000);
            (path, reason)
        };
        use VideoPath::*;
        let remux = (Remux, "compliant".to_string());
        assert_eq!(case(&|_| {}), remux);
        assert_eq!(case(&|p| p["audio_streams"] = json!([])), remux);
        assert_eq!(case(&|p| { p["video"]["color_transfer"] = Value::Null; p["video"]["color_space"] = Value::Null; }), remux);
        assert_eq!(case(&|p| p["video"]["color_primaries"] = json!("unknown")), remux);
        assert_eq!(case(&|p| { p["video"]["color_transfer"] = json!("smpte170m"); p["video"]["color_primaries"] = json!("bt470bg"); }), remux);
        assert_eq!(case(&|p| { p["video"]["profile"] = json!("Constrained Baseline"); p["video"]["level"] = json!(31); }), remux);
        assert_eq!(case(&|p| { p["video"]["profile"] = json!("Main"); p["video"]["level"] = json!(42); p["video"]["fps"] = json!(60.0); }), remux);
        assert_eq!(case(&|p| p["video"]["fps"] = json!(60.02)), remux);
        assert_eq!(case(&|p| p["video"]["bit_rate"] = json!(8_000_000)), remux);
        assert_eq!(case(&|p| p["video"]["bit_rate"] = Value::Null), remux);
        assert_eq!(case(&|p| { p["video"]["width"] = json!(1080); p["video"]["height"] = json!(1920); }), remux);
        assert_eq!(case(&|p| p["audio_streams"][0]["channels"] = json!(1)), remux);

        let t = |r: &str| (Transcode, r.to_string());
        assert_eq!(case(&|p| p["video"]["codec"] = json!("hevc")), t("codec=hevc"));
        assert_eq!(case(&|p| p["video"]["color_transfer"] = json!("arib-std-b67")), t("transfer=arib-std-b67"));
        assert_eq!(case(&|p| p["video"]["color_primaries"] = json!("bt2020")), t("primaries=bt2020"));
        assert_eq!(case(&|p| p["video"]["color_space"] = json!("bt2020nc")), t("colorspace=bt2020nc"));
        assert_eq!(case(&|p| p["video"]["bit_rate"] = json!(18_000_000)), t("bitrate=18000000"));
        assert_eq!(case(&|p| { p["video"]["bit_rate"] = Value::Null; p["bit_rate"] = Value::Null; }), t("bitrate=null"));
        assert_eq!(case(&|p| { p["video"]["profile"] = json!("High 10"); p["video"]["pix_fmt"] = json!("yuv420p10le"); }), t("profile=High 10"));
        assert_eq!(case(&|p| p["video"]["pix_fmt"] = json!("yuvj420p")), t("pix_fmt=yuvj420p"));
        assert_eq!(case(&|p| p["video"]["level"] = json!(51)), t("level=51"));
        assert_eq!(case(&|p| p["video"]["level"] = Value::Null), t("level=null"));
        assert_eq!(case(&|p| { p["video"]["width"] = json!(3840); p["video"]["height"] = json!(2160); }), t("short_side=2160"));
        assert_eq!(case(&|p| p["video"]["fps"] = json!(120.0)), t("fps=120.0"));
        assert_eq!(case(&|p| p["video"]["fps"] = Value::Null), t("fps=null"));
        assert_eq!(case(&|p| p["format_name"] = json!("matroska,webm")), t("container=matroska,webm"));
        assert_eq!(case(&|p| p["video"]["width"] = Value::Null), t("size=unknown"));
        assert_eq!(case(&|p| { p["video"]["codec"] = json!("hevc"); p["audio_streams"][0]["codec"] = json!("ac3"); }), t("codec=hevc"));

        let a = |r: &str| (RemuxReencodeAudio, r.to_string());
        assert_eq!(case(&|p| p["audio_streams"][0] = json!({ "codec": "ac3", "profile": null, "channels": 6, "decodable": true })), a("audio=ac3/null/6"));
        assert_eq!(case(&|p| p["audio_streams"][0]["channels"] = json!(6)), a("audio=aac/LC/6"));
        assert_eq!(case(&|p| p["audio_streams"][0]["profile"] = json!("HE-AAC")), a("audio=aac/HE-AAC/2"));
        // an APAC track with no decoder before the AAC fallback: the AAC one counts
        assert_eq!(case(&|p| p["audio_streams"] = json!([{ "codec": "apac", "decodable": false }, { "codec": "aac", "profile": "LC", "channels": 2, "decodable": true }])), remux);

        let mut p = probe();
        p["video"]["width"] = json!(3840);
        p["video"]["height"] = json!(2160);
        assert_eq!(remux_decision(&p, 0, 8_000_000).0, Remux);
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

    /// core's WebpIccTest: lossy and lossless get a VP8X with the ICC flag and the size; VP8X gets the flag.
    #[test]
    fn webp_icc_matches_core() {
        // VP8: 3-byte frame tag, start code 9D 01 2A, then 14-bit width and height (little-endian)
        let mut vp8 = vec![0, 0, 0, 0x9D, 0x01, 0x2A];
        vp8.extend_from_slice(&640u16.to_le_bytes());
        vp8.extend_from_slice(&480u16.to_le_bytes());
        let mut riff = b"WEBP".to_vec();
        riff.extend_from_slice(&chunk(b"VP8 ", &vp8));
        let lossy = chunk(b"RIFF", &riff);
        let icc = vec![7u8; 5];
        let out = webp_embed_icc(&lossy, &icc).unwrap();
        assert_eq!(&out[12..16], b"VP8X");
        assert_eq!(out[20], 0x20);
        assert_eq!(&out[24..27], &[0x7F, 0x02, 0x00]); // 639
        assert_eq!(&out[27..30], &[0xDF, 0x01, 0x00]); // 479
        assert_eq!(&out[30..34], b"ICCP");
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize, out.len() - 8);
        assert!(webp_embed_icc(&out, &icc).is_err());

        // VP8L with the alpha bit: 0x2F, then 14-bit width-1, 14-bit height-1, alpha bit 28
        let bits: u32 = 99 | (49 << 14) | (1 << 28);
        let mut vp8l = vec![0x2F];
        vp8l.extend_from_slice(&bits.to_le_bytes());
        vp8l.extend_from_slice(&[0; 5]);
        let mut riff = b"WEBP".to_vec();
        riff.extend_from_slice(&chunk(b"VP8L", &vp8l));
        let out = webp_embed_icc(&chunk(b"RIFF", &riff), &icc).unwrap();
        assert_eq!(out[20], 0x30);
        assert_eq!(&out[24..27], &[99, 0, 0]);
        assert_eq!(&out[27..30], &[49, 0, 0]);
        assert!(webp_embed_icc(b"RIFF\0\0\0\0WEBP", &icc).is_err());
    }
}
