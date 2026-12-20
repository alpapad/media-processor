//! The clean original of an upload: the same picture with no metadata (GPS, camera, dates, comments). JPEG, PNG,
//! WebP and GIF are cleaned here in Rust, with no decode and no re-encode: only whole chunks or segments are copied.
//! HEIC (a re-encode with libvips) and video (a stream copy with FFmpeg) are in vips.rs and ff.rs.
//!
//! The JPEG rules are core's JpegMetadataStripper. The PNG, WebP and GIF rules are new: core stores these files as
//! they are uploaded.

/// Above any image a user uploads; a larger file gets no clean original.
pub const MAX_BYTES: usize = 256 << 20;
/// Markers outside the scan data (core's MAX_MARKERS).
const MAX_MARKERS: usize = 1024;

// ---------------------------------------------------------------- JPEG (core's JpegMetadataStripper)

const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;
const APP0: u8 = 0xE0;
const APP1: u8 = 0xE1;
const APP2: u8 = 0xE2;
const APP14: u8 = 0xEE;
const TEM: u8 = 0x01;

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    markers: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.data.get(self.pos).ok_or("truncated JPEG")?;
        self.pos += 1;
        Ok(b)
    }

    fn count_marker(&mut self) -> Result<(), String> {
        self.markers += 1;
        if self.markers > MAX_MARKERS {
            return Err(format!("JPEG has more than {MAX_MARKERS} markers"));
        }
        Ok(())
    }

    /// The next marker with a length, or EOI; fill bytes and standalone markers are skipped.
    fn next_marker(&mut self) -> Result<u8, String> {
        loop {
            self.count_marker()?;
            if self.byte()? != 0xFF {
                return Err("malformed JPEG: expected a marker".into());
            }
            let mut m = self.byte()?;
            while m == 0xFF {
                m = self.byte()?;
            }
            if m != TEM && !is_restart(m) {
                return Ok(m);
            }
        }
    }

    fn payload(&mut self) -> Result<&'a [u8], String> {
        let len = ((self.byte()? as usize) << 8) | self.byte()? as usize;
        if len < 2 {
            return Err(format!("malformed JPEG: segment length {len}"));
        }
        let end = self.pos + len - 2;
        let data: &'a [u8] = self.data;
        let p = data.get(self.pos..end).ok_or("truncated JPEG segment")?;
        self.pos = end;
        Ok(p)
    }
}

fn is_restart(m: u8) -> bool {
    (0xD0..=0xD7).contains(&m)
}

fn is_decoding_segment(marker: u8, payload: &[u8]) -> bool {
    match marker {
        APP2 => payload.starts_with(b"ICC_PROFILE\0"),
        APP14 => payload.starts_with(b"Adobe"),
        APP0 => payload.starts_with(b"JFIF\0"),
        _ => ((0xC0..=0xCF).contains(&marker) && marker != 0xC8) || (0xDB..=0xDF).contains(&marker),
    }
}

fn is_frame_header(m: u8) -> bool {
    (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC
}

fn segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    let len = payload.len() + 2;
    out.extend_from_slice(&[0xFF, marker, (len >> 8) as u8, len as u8]);
    out.extend_from_slice(payload);
}

/// IFD0 Orientation of an EXIF APP1 payload; `fallback` when absent or unreadable.
pub fn exif_orientation(exif: &[u8], fallback: u8) -> u8 {
    let tiff = 6;
    if exif.len() < tiff + 8 {
        return fallback;
    }
    let big = &exif[tiff..tiff + 2] == b"MM";
    if !big && &exif[tiff..tiff + 2] != b"II" {
        return fallback;
    }
    let read = |at: usize, size: usize| -> Option<u64> {
        let b = exif.get(at..at + size)?;
        Some(if big {
            b.iter().fold(0, |v, x| (v << 8) | *x as u64)
        } else {
            b.iter().rev().fold(0, |v, x| (v << 8) | *x as u64)
        })
    };
    let Some(ifd0) = read(tiff + 4, 4) else { return fallback };
    let entries_at = tiff as u64 + ifd0;
    if ifd0 < 8 || entries_at + 2 > exif.len() as u64 {
        return fallback;
    }
    let entries_at = entries_at as usize;
    let count = read(entries_at, 2).unwrap_or(0) as usize;
    for i in 0..count {
        let e = entries_at + 2 + i * 12;
        if e + 12 > exif.len() {
            return fallback;
        }
        if read(e, 2) == Some(0x0112) {
            let v = read(e + 8, 2).unwrap_or(0);
            return if (1..=8).contains(&v) { v as u8 } else { fallback };
        }
    }
    fallback
}

/// A big-endian TIFF with one IFD0 entry: Orientation (SHORT, count 1).
fn orientation_exif(o: u8) -> Vec<u8> {
    let mut e = b"Exif\0\0".to_vec();
    e.extend_from_slice(&[b'M', b'M', 0, 0x2A, 0, 0, 0, 8, 0, 1]);
    e.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, o, 0, 0]);
    e.extend_from_slice(&[0, 0, 0, 0]);
    e
}

/// The cleaned JPEG and the orientation that it keeps (1 when none).
pub fn jpeg(data: &[u8]) -> Result<(Vec<u8>, u8), String> {
    if data.len() > MAX_BYTES {
        return Err(format!("JPEG larger than {MAX_BYTES} bytes"));
    }
    let mut r = Reader { data, pos: 0, markers: 0 };
    if r.byte()? != 0xFF || r.byte()? != SOI {
        return Err("not a JPEG: no SOI marker".into());
    }
    let mut orientation = 1;
    let mut jfif: Option<&[u8]> = None;
    let mut frame_header = false;
    let mut kept = Vec::new();
    let mut marker = r.next_marker()?;
    while marker != SOS {
        if marker == EOI {
            return Err("not a JPEG: EOI before the first scan".into());
        }
        let p = r.payload()?;
        if marker == APP0 && p.starts_with(b"JFIF\0") {
            jfif = jfif.or(Some(p));
        } else if marker == APP1 && p.starts_with(b"Exif\0\0") {
            orientation = exif_orientation(p, orientation);
        } else if is_decoding_segment(marker, p) {
            frame_header |= is_frame_header(marker);
            segment(&mut kept, marker, p);
        }
        marker = r.next_marker()?;
    }
    if !frame_header {
        return Err("unsupported JPEG: no known frame header before the first scan".into());
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&[0xFF, SOI]);
    if let Some(j) = jfif {
        segment(&mut out, APP0, j);
    }
    if orientation != 1 {
        segment(&mut out, APP1, &orientation_exif(orientation));
    }
    out.extend_from_slice(&kept);
    let sos = r.payload()?;
    segment(&mut out, SOS, sos);
    loop {
        // entropy-coded data: stuffed 0xFF00 and restart markers stay inside the scan
        let marker = loop {
            let b = r.byte()?;
            if b != 0xFF {
                out.push(b);
                continue;
            }
            let mut next = r.byte()?;
            while next == 0xFF {
                next = r.byte()?;
            }
            if next == 0x00 || is_restart(next) {
                out.extend_from_slice(&[0xFF, next]);
                continue;
            }
            break next;
        };
        if marker == EOI {
            out.extend_from_slice(&[0xFF, EOI]);
            return Ok((out, orientation));
        }
        r.count_marker()?;
        let p = r.payload()?;
        if marker == SOS || is_decoding_segment(marker, p) {
            segment(&mut out, marker, p);
        }
    }
}

// ---------------------------------------------------------------- PNG and APNG

/// The ancillary chunks that change how the picture looks or moves. All critical chunks stay too.
const PNG_KEEP: [&[u8; 4]; 13] =
    [b"tRNS", b"cHRM", b"gAMA", b"iCCP", b"sBIT", b"sRGB", b"cICP", b"mDCV", b"cLLI", b"pHYs", b"acTL", b"fcTL", b"fdAT"];

pub fn png(data: &[u8]) -> Result<Vec<u8>, String> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
    if data.len() > MAX_BYTES || !data.starts_with(&SIG) {
        return Err("not a PNG".into());
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&SIG);
    let mut i = 8;
    while i + 12 <= data.len() {
        let len = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        let end = i.checked_add(12 + len).filter(|e| *e <= data.len()).ok_or("truncated PNG chunk")?;
        let kind: &[u8; 4] = data[i + 4..i + 8].try_into().unwrap();
        // critical chunks have an upper-case first letter (IHDR, PLTE, IDAT, IEND)
        let critical = kind[0].is_ascii_uppercase();
        if critical || PNG_KEEP.contains(&kind) {
            out.extend_from_slice(&data[i..end]);
        }
        i = end;
        if kind == b"IEND" {
            return Ok(out);
        }
    }
    Err("PNG has no IEND chunk".into())
}

// ---------------------------------------------------------------- WebP

const WEBP_KEEP: [&[u8; 4]; 7] = [b"VP8 ", b"VP8L", b"VP8X", b"ALPH", b"ANIM", b"ANMF", b"ICCP"];

pub fn webp(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() > MAX_BYTES || data.len() < 20 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return Err("not a WebP".into());
    }
    let riff_end = (u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize + 8).min(data.len());
    let mut body = b"WEBP".to_vec();
    let mut vp8x_at = None;
    let mut i = 12;
    while i + 8 <= riff_end {
        let len = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
        let end = i.checked_add(8 + len + (len & 1)).ok_or("bad WebP chunk")?;
        if i + 8 + len > riff_end {
            return Err("truncated WebP chunk".into());
        }
        let kind: &[u8; 4] = data[i..i + 4].try_into().unwrap();
        if WEBP_KEEP.contains(&kind) {
            if kind == b"VP8X" {
                vp8x_at = Some(body.len());
            }
            body.extend_from_slice(&data[i..end.min(riff_end)]);
            if len & 1 == 1 && end > riff_end {
                body.push(0);
            }
        }
        i = end;
    }
    if let Some(at) = vp8x_at {
        // flags: ICC 0x20, alpha 0x10, EXIF 0x08, XMP 0x04, animation 0x02. EXIF and XMP are gone.
        body[at + 8] &= !(0x08 | 0x04);
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

// ---------------------------------------------------------------- GIF

pub fn gif(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() > MAX_BYTES || data.len() < 13 || !(data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return Err("not a GIF".into());
    }
    let table = |flags: u8| if flags & 0x80 != 0 { 3usize << ((flags & 7) + 1) } else { 0 };
    let sub_blocks = |mut i: usize| -> Result<usize, String> {
        loop {
            let n = *data.get(i).ok_or("truncated GIF")? as usize;
            i += 1 + n;
            if n == 0 {
                return Ok(i);
            }
        }
    };
    let head = 13 + table(data[10]);
    let mut out = data.get(..head).ok_or("truncated GIF")?.to_vec();
    let mut i = head;
    loop {
        match *data.get(i).ok_or("GIF has no trailer")? {
            0x3B => {
                out.push(0x3B);
                return Ok(out);
            }
            0x2C => {
                let flags = *data.get(i + 9).ok_or("truncated GIF")?;
                let end = sub_blocks(i + 10 + table(flags) + 1)?;
                out.extend_from_slice(data.get(i..end).ok_or("truncated GIF")?);
                i = end;
            }
            0x21 => {
                let label = *data.get(i + 1).ok_or("truncated GIF")?;
                let end = sub_blocks(i + 2)?;
                // graphic control (timing, transparency) stays; application blocks only for the loop count
                let keep = match label {
                    0xF9 => true,
                    0xFF => matches!(data.get(i + 3..i + 14), Some(b"NETSCAPE2.0") | Some(b"ANIMEXTS1.0")),
                    _ => false, // 0xFE comment, 0x01 plain text, others
                };
                if keep {
                    out.extend_from_slice(data.get(i..end).ok_or("truncated GIF")?);
                }
                i = end;
            }
            b => return Err(format!("bad GIF block 0x{b:02X}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        segment(&mut v, marker, payload);
        v
    }

    fn exif(orientation: u8, big: bool) -> Vec<u8> {
        let mut e = b"Exif\0\0".to_vec();
        if big {
            e.extend_from_slice(&[b'M', b'M', 0, 0x2A, 0, 0, 0, 8, 0, 2]);
            e.extend_from_slice(&[0x01, 0x0F, 0, 2, 0, 0, 0, 4, b'A', b'p', b'p', 0]); // Make
            e.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, orientation, 0, 0]);
        } else {
            e.extend_from_slice(&[b'I', b'I', 0x2A, 0, 8, 0, 0, 0, 1, 0]);
            e.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, orientation, 0, 0, 0]);
        }
        e.extend_from_slice(&[0, 0, 0, 0]);
        e
    }

    /// A small JPEG layout: the decoder segments are dummies, the scan has a stuffed byte and a restart marker.
    fn phone_jpeg() -> Vec<u8> {
        let mut j = vec![0xFF, SOI];
        j.extend(seg(APP1, &exif(6, true)));
        j.extend(seg(APP0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        j.extend(seg(APP1, b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta GPS/>"));
        j.extend(seg(APP2, b"ICC_PROFILE\0\x01\x01icc"));
        j.extend(seg(APP2, b"MPF\0index"));
        j.extend(seg(0xED, b"Photoshop 3.0\0iptc"));
        j.extend(seg(0xFE, b"a comment"));
        j.extend(seg(0xDB, &[0; 65]));
        j.extend(seg(0xC0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]));
        j.extend(seg(0xC4, &[0; 20]));
        j.extend(seg(SOS, &[1, 1, 0, 0, 63, 0]));
        j.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
        j.extend_from_slice(&[0xFF, EOI]);
        j.extend_from_slice(b"\xFF\xD8 second image of the MPF");
        j
    }

    #[test]
    fn jpeg_keeps_only_the_orientation() {
        let (out, o) = jpeg(&phone_jpeg()).unwrap();
        assert_eq!(o, 6);
        let text = String::from_utf8_lossy(&out);
        for gone in ["xmpmeta", "MPF", "iptc", "a comment", "App", "second image"] {
            assert!(!text.contains(gone), "{gone} still there");
        }
        assert!(text.contains("ICC_PROFILE") && text.contains("JFIF"));
        assert_eq!(&out[out.len() - 9..], &[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56, 0xFF, EOI]);
        // JFIF first, then the one-tag EXIF
        assert_eq!(&out[2..4], &[0xFF, APP0]);
        let (again, o2) = jpeg(&out).unwrap();
        assert_eq!((again, o2), (out, 6));
    }

    #[test]
    fn jpeg_upright_gets_no_exif() {
        let mut j = phone_jpeg();
        let e = exif(6, true);
        let at = j.windows(e.len()).position(|w| w == e.as_slice()).unwrap();
        j[at + e.len() - 7] = 1;
        let (out, o) = jpeg(&j).unwrap();
        assert_eq!(o, 1);
        assert!(!String::from_utf8_lossy(&out).contains("Exif"));
    }

    #[test]
    fn jpeg_little_endian_orientation() {
        assert_eq!(exif_orientation(&exif(8, false), 1), 8);
        assert_eq!(exif_orientation(&exif(9, false), 1), 1);
        assert_eq!(exif_orientation(b"Exif\0\0MM", 3), 3);
    }

    #[test]
    fn jpeg_bad_input_is_refused() {
        assert!(jpeg(b"not a jpeg").is_err());
        let j = phone_jpeg();
        assert!(jpeg(&j[..j.len() / 2]).is_err());
        // a flood of standalone markers
        let mut flood = vec![0xFF, SOI];
        for _ in 0..2000 {
            flood.extend_from_slice(&[0xFF, TEM]);
        }
        assert!(jpeg(&flood).unwrap_err().contains("markers"));
        // no frame header
        let mut nf = vec![0xFF, SOI];
        nf.extend(seg(0xDB, &[0; 65]));
        nf.extend(seg(SOS, &[0]));
        nf.extend_from_slice(&[0, 0xFF, EOI]);
        assert!(jpeg(&nf).unwrap_err().contains("frame header"));
        // a segment length under 2
        let mut bad = vec![0xFF, SOI, 0xFF, 0xDB, 0, 1];
        bad.extend_from_slice(&[0; 10]);
        assert!(jpeg(&bad).is_err());
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut c = (data.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(data);
        c.extend_from_slice(&[0, 0, 0, 0]); // CRC (not checked here)
        c
    }

    #[test]
    fn png_drops_text_and_exif() {
        let mut p = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
        p.extend(png_chunk(b"IHDR", &[0; 13]));
        p.extend(png_chunk(b"iCCP", b"profile"));
        p.extend(png_chunk(b"tEXt", b"Author\0me"));
        p.extend(png_chunk(b"eXIf", b"GPS"));
        p.extend(png_chunk(b"acTL", &[0; 8]));
        p.extend(png_chunk(b"IDAT", b"pixels"));
        p.extend(png_chunk(b"zTXt", b"later"));
        p.extend(png_chunk(b"IEND", b""));
        p.extend_from_slice(b"trailing junk");
        let out = String::from_utf8_lossy(&png(&p).unwrap()).into_owned();
        assert!(out.contains("IHDR") && out.contains("iCCP") && out.contains("acTL") && out.ends_with("IEND\0\0\0\0"));
        assert!(!out.contains("tEXt") && !out.contains("eXIf") && !out.contains("zTXt") && !out.contains("junk"));
        assert!(png(&p[..40]).is_err());
    }

    fn riff(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        for (k, d) in chunks {
            body.extend_from_slice(*k);
            body.extend_from_slice(&(d.len() as u32).to_le_bytes());
            body.extend_from_slice(d);
            if d.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn webp_drops_exif_and_xmp() {
        let vp8x = [0x2C, 0, 0, 0, 1, 0, 0, 1, 0, 0]; // ICC + EXIF + XMP
        let w = riff(&[(b"VP8X", &vp8x), (b"ICCP", b"icc"), (b"VP8 ", b"frame"), (b"EXIF", b"GPS!"), (b"XMP ", b"xmp")]);
        let out = webp(&w).unwrap();
        assert_eq!(out[20], 0x20);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("ICCP") && text.contains("frame") && !text.contains("GPS") && !text.contains("XMP"));
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize, out.len() - 8);
        assert!(webp(b"RIFF\0\0\0\0WAVE").is_err());
    }

    #[test]
    fn gif_drops_comments_and_xmp_and_keeps_the_loop() {
        let mut g = b"GIF89a\x01\0\x01\0\x80\0\0".to_vec();
        g.extend_from_slice(&[0; 6]); // 2-colour table
        g.extend_from_slice(&[0x21, 0xFF, 11]);
        g.extend_from_slice(b"NETSCAPE2.0");
        g.extend_from_slice(&[3, 1, 0, 0, 0]);
        g.extend_from_slice(&[0x21, 0xFF, 11]);
        g.extend_from_slice(b"XMP DataXMP");
        g.extend_from_slice(&[4, b'G', b'P', b'S', b'!', 0]);
        g.extend_from_slice(&[0x21, 0xFE, 5]);
        g.extend_from_slice(b"hello");
        g.push(0);
        g.extend_from_slice(&[0x21, 0xF9, 4, 0, 10, 0, 0, 0]);
        g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 0x01, 0]);
        g.push(0x3B);
        let out = gif(&g).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("NETSCAPE2.0") && !text.contains("XMP") && !text.contains("hello"));
        assert_eq!(crate::rules::gif_frames(&out, 10), 1);
        assert_eq!(*out.last().unwrap(), 0x3B);
        assert!(gif(&g[..30]).is_err());
    }
}
