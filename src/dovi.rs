//! Dolby Vision profile 5 on the CPU: a frame filter between the decoder and the filter graph that turns each frame
//! into plain HDR10 (yuv420p10, BT.2020, PQ, limited range), so the HDR tonemap of the video ops then works as for
//! any HDR10 source.
//!
//! Profile 5 has no backward compatible base layer: the decoded planes are IPT-PQ-c2, not Y'CbCr, and only the RPU
//! (FFmpeg exports it on each frame as AV_FRAME_DATA_DOVI_METADATA) converts them. Upstream FFmpeg applies it only in
//! vf_libplacebo, which needs Vulkan. This is a port of libplacebo's CPU-side mapping and GPU shaders
//! (libplacebo 7454763, src/shaders/colorspace.c pl_shader_dovi_reshape and the PL_COLOR_SYSTEM_DOLBYVISION case of
//! pl_shader_decode_color_ex; src/colorspace.c pl_color_repr_decode; utils/libav_internal.h pl_map_dovi_metadata):
//!
//! 1. x = sample code / 2^bl_bit_depth, clamped to each component's pivot range;
//! 2. per component, the piece of the curve that the value falls in: polynomial (order <= 2) of the component, or
//!    MMR (order <= 3) of all three components; clamped to 0..1;
//! 3. L'M'S' = ycc_to_rgb x (reshaped - ycc_to_rgb_offset);
//! 4. PQ EOTF, then (LMS -> BT.2020 matrix x rgb_to_lms) x LMS = linear BT.2020 RGB, then the inverse PQ EOTF;
//! 5. BT.2020 non-constant-luminance Y'CbCr, limited range, chroma averaged back to 4:2:0.
//!
//! Not done: the enhancement layer (profile 5 has none) and the NLQ composition; chroma is upsampled by nearest
//! sample. Only for profile 5: the other profiles have a base layer that is correct without the RPU.
//!
//! Origin and licence: the math is a port of libplacebo (https://code.videolan.org/videolan/libplacebo),
//! Copyright (C) the libplacebo authors, LGPL 2.1 or later.

use std::sync::atomic::{AtomicU32, Ordering};

use ez_ffmpeg::filter::frame_filter::{FrameFilter, FrameFilterError};
use ez_ffmpeg::filter::frame_filter_context::FrameFilterContext;
use ffmpeg_next::Frame;
use ffmpeg_sys_next as sys;

#[repr(C)]
#[derive(Clone, Copy)]
struct Curve {
    num_pivots: i32,
    pivots: [f32; 9],
    method: [i32; 8],
    poly: [[f32; 3]; 8],
    mmr_order: [i32; 8],
    mmr_constant: [f32; 8],
    mmr: [[[f32; 7]; 3]; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Meta {
    bl_bit_depth: i32,
    vdr_rpu_profile: i32,
    disable_residual: i32,
    ycc_to_rgb: [f32; 9],
    ycc_to_rgb_offset: [f32; 3],
    rgb_to_lms: [f32; 9],
    comp: [Curve; 3],
}

extern "C" {
    fn mmp_dovi_from_frame(frame: *const sys::AVFrame, out: *mut Meta) -> i32;
    fn mmp_dovi_strip(frame: *mut sys::AVFrame);
    fn mmp_dovi_conf(
        par: *const sys::AVCodecParameters,
        profile: *mut i32,
        level: *mut i32,
        bl_compat_id: *mut i32,
        el_present: *mut i32,
    ) -> i32;
}

/// The stream's Dolby Vision configuration record, for the probe: (profile, level, base layer compatibility id,
/// enhancement layer present).
pub fn stream_config(par: *const sys::AVCodecParameters) -> Option<(i32, i32, i32, bool)> {
    let (mut p, mut l, mut c, mut e) = (0, 0, 0, 0);
    (unsafe { mmp_dovi_conf(par, &mut p, &mut l, &mut c, &mut e) } == 1).then_some((p, l, c, e != 0))
}

static THREADS: AtomicU32 = AtomicU32::new(2);

pub fn set_threads(n: u32) {
    THREADS.store(n.max(1), Ordering::Relaxed);
}

// ITU-R BT.2100 PQ.
const M1: f32 = 2610.0 / 16384.0;
const M2: f32 = 2523.0 / 4096.0 * 128.0;
const C1: f32 = 3424.0 / 4096.0;
const C2: f32 = 2413.0 / 4096.0 * 32.0;
const C3: f32 = 2392.0 / 4096.0 * 32.0;

/// PQ signal (0..1) -> linear light (0..1 of 10000 cd/m2).
fn pq_eotf(e: f32) -> f32 {
    let p = e.clamp(0.0, 1.0).powf(1.0 / M2);
    ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

/// Linear light (0..1 of 10000 cd/m2) -> PQ signal.
fn pq_oetf(y: f32) -> f32 {
    let p = y.clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * p) / (1.0 + C3 * p)).powf(M2)
}

const LUT: usize = 4096;

/// A table with linear interpolation over 0..1.
struct Table(Vec<f32>);

impl Table {
    fn new(f: impl Fn(f32) -> f32) -> Self {
        Table((0..=LUT).map(|i| f(i as f32 / LUT as f32)).collect())
    }
    #[inline]
    fn get(&self, x: f32) -> f32 {
        let t = x.clamp(0.0, 1.0) * LUT as f32;
        let i = (t as usize).min(LUT - 1);
        let f = t - i as f32;
        self.0[i] + (self.0[i + 1] - self.0[i]) * f
    }
}

// Inverse of libplacebo's HPE LMS -> BT.2020 matrix is not needed: libplacebo multiplies this fixed matrix with the
// RPU's rgb_to_lms matrix (pl_matrix3x3_mul(&dovi_lms2rgb, &repr->dovi->linear)) and applies the product to LMS.
const LMS2RGB: [[f32; 3]; 3] = [
    [3.064396767855625, -2.165961226711146, 0.1015574148869036],
    [-0.65613130540261551, 1.7855694129834121, -0.12943951030147041],
    [0.017360633500538487, -0.047244531564539943, 1.0298894699757705],
];

fn mat(m: &[f32; 9]) -> [[f32; 3]; 3] {
    [[m[0], m[1], m[2]], [m[3], m[4], m[5]], [m[6], m[7], m[8]]]
}

fn mul(a: &[[f32; 3]; 3], b: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut r = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            r[i][j] = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    r
}

#[inline]
fn apply(m: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

/// What one frame's RPU gives, ready for the pixels.
struct Plan {
    meta: Meta,
    lo: [f32; 3],
    hi: [f32; 3],
    /// Per component: Some(table over the sample code) when every piece is a polynomial of that component only.
    poly_lut: [Option<Vec<f32>>; 3],
    scale: f32,
    nonlinear: [[f32; 3]; 3],
    lms2rgb: [[f32; 3]; 3],
}

impl Plan {
    fn new(meta: Meta) -> Self {
        let mut lo = [0.0f32; 3];
        let mut hi = [1.0f32; 3];
        for c in 0..3 {
            let k = &meta.comp[c];
            if k.num_pivots >= 2 {
                lo[c] = k.pivots[0];
                hi[c] = k.pivots[k.num_pivots as usize - 1];
            }
        }
        let scale = 1.0 / (1u32 << meta.bl_bit_depth.clamp(8, 16)) as f32;
        let codes = 1usize << meta.bl_bit_depth.clamp(8, 16);
        let mut poly_lut: [Option<Vec<f32>>; 3] = [None, None, None];
        for c in 0..3 {
            let k = &meta.comp[c];
            let n = k.num_pivots as usize;
            if n >= 2 && (0..n - 1).all(|i| k.method[i] == 0) {
                poly_lut[c] = Some(
                    (0..codes)
                        .map(|code| {
                            let s = (code as f32 * scale).clamp(lo[c], hi[c]);
                            let p = &k.poly[piece(k, s)];
                            ((p[2] * s + p[1]) * s + p[0]).clamp(0.0, 1.0)
                        })
                        .collect(),
                );
            }
        }
        Plan {
            nonlinear: mat(&meta.ycc_to_rgb),
            lms2rgb: mul(&LMS2RGB, &mat(&meta.rgb_to_lms)),
            meta,
            lo,
            hi,
            poly_lut,
            scale,
        }
    }

    /// The reshaped signal of one pixel (sample codes in).
    #[inline]
    fn reshape(&self, code: [u16; 3]) -> [f32; 3] {
        let x = [code[0] as f32 * self.scale, code[1] as f32 * self.scale, code[2] as f32 * self.scale];
        let sig = [
            x[0].clamp(self.lo[0], self.hi[0]),
            x[1].clamp(self.lo[1], self.hi[1]),
            x[2].clamp(self.lo[2], self.hi[2]),
        ];
        let mut out = x;
        for c in 0..3 {
            let k = &self.meta.comp[c];
            if k.num_pivots < 2 {
                continue;
            }
            if let Some(lut) = &self.poly_lut[c] {
                out[c] = lut[(code[c] as usize).min(lut.len() - 1)];
                continue;
            }
            let i = piece(k, sig[c]);
            let s = if k.method[i] == 0 {
                let p = &k.poly[i];
                (p[2] * sig[c] + p[1]) * sig[c] + p[0]
            } else {
                mmr(k, i, sig)
            };
            out[c] = s.clamp(0.0, 1.0);
        }
        out
    }
}

/// The piece of the curve that `s` falls in: the number of inner pivots at or below it.
#[inline]
fn piece(k: &Curve, s: f32) -> usize {
    let n = k.num_pivots as usize;
    (1..n.saturating_sub(1)).filter(|&p| s >= k.pivots[p]).count()
}

/// libplacebo's reshape_mmr: constant + weights of sig, sigX = (y*cb, y*cr, cb*cr, y*cb*cr), and their squares and
/// cubes for orders 2 and 3.
#[inline]
fn mmr(k: &Curve, i: usize, sig: [f32; 3]) -> f32 {
    let sx = [sig[0] * sig[1], sig[0] * sig[2], sig[1] * sig[2], sig[0] * sig[1] * sig[2]];
    let mut s = k.mmr_constant[i];
    let mut p = sig;
    let mut px = sx;
    for j in 0..(k.mmr_order[i].clamp(1, 3) as usize) {
        let w = &k.mmr[i][j];
        s += w[0] * p[0] + w[1] * p[1] + w[2] * p[2];
        s += w[3] * px[0] + w[4] * px[1] + w[5] * px[2] + w[6] * px[3];
        for c in 0..3 {
            p[c] *= sig[c];
        }
        for c in 0..4 {
            px[c] *= sx[c];
        }
    }
    s
}

struct Planes {
    y: *mut u8,
    u: *mut u8,
    v: *mut u8,
    ls: [usize; 3],
    w: usize,
    h: usize,
}
unsafe impl Send for Planes {}
unsafe impl Sync for Planes {}

/// The frame filter. Keeps the last RPU for a frame that has none.
pub struct DoviP5 {
    last: Option<Meta>,
    eotf: Table,
    oetf: Table,
    warned: bool,
    frames: u64,
}

impl DoviP5 {
    pub fn new() -> Self {
        DoviP5 {
            last: None,
            eotf: Table::new(pq_eotf),
            // The inverse EOTF is steep near 0: index the table by the 4th root of the light.
            oetf: Table::new(|t| pq_oetf(t * t * t * t)),
            warned: false,
            frames: 0,
        }
    }

    fn convert(&self, plan: &Plan, p: &Planes) {
        let blocks_y = p.h / 2;
        let threads = (THREADS.load(Ordering::Relaxed) as usize).clamp(1, 16).min(blocks_y.max(1));
        let per = blocks_y.div_ceil(threads);
        std::thread::scope(|scope| {
            for t in 0..threads {
                let (from, to) = (t * per, ((t + 1) * per).min(blocks_y));
                let p = &*p;
                scope.spawn(move || unsafe { self.rows(plan, p, from, to) });
            }
        });
    }

    /// Block rows [from, to): each 2x2 block of luma and its chroma sample, converted in place.
    unsafe fn rows(&self, plan: &Plan, p: &Planes, from: usize, to: usize) {
        let max = (1u32 << plan.meta.bl_bit_depth.clamp(8, 16)) as u16 - 1;
        for by in from..to {
            let yr = [p.y.add(2 * by * p.ls[0]) as *mut u16, p.y.add((2 * by + 1) * p.ls[0]) as *mut u16];
            let ur = p.u.add(by * p.ls[1]) as *mut u16;
            let vr = p.v.add(by * p.ls[2]) as *mut u16;
            for bx in 0..p.w / 2 {
                let cb = (*ur.add(bx)).min(max);
                let cr = (*vr.add(bx)).min(max);
                let (mut sb, mut sr) = (0.0f32, 0.0f32);
                for row in yr {
                    for dx in 0..2 {
                        let px = row.add(2 * bx + dx);
                        let (y, b, r) = self.pixel(plan, [(*px).min(max), cb, cr]);
                        *px = (64.0 + 876.0 * y).round().clamp(0.0, 1023.0) as u16;
                        sb += b;
                        sr += r;
                    }
                }
                *ur.add(bx) = (512.0 + 896.0 * sb / 4.0).round().clamp(0.0, 1023.0) as u16;
                *vr.add(bx) = (512.0 + 896.0 * sr / 4.0).round().clamp(0.0, 1023.0) as u16;
            }
        }
    }

    /// One pixel: sample codes -> BT.2020 PQ Y'CbCr (Y' 0..1, Cb/Cr -0.5..0.5).
    #[inline]
    fn pixel(&self, plan: &Plan, code: [u16; 3]) -> (f32, f32, f32) {
        let r = plan.reshape(code);
        let o = plan.meta.ycc_to_rgb_offset;
        let lms_pq = apply(&plan.nonlinear, [r[0] - o[0], r[1] - o[1], r[2] - o[2]]);
        let lms = [self.eotf.get(lms_pq[0]), self.eotf.get(lms_pq[1]), self.eotf.get(lms_pq[2])];
        let rgb = apply(&plan.lms2rgb, lms);
        let q = |x: f32| self.oetf.get(x.clamp(0.0, 1.0).sqrt().sqrt());
        let (r, g, b) = (q(rgb[0]), q(rgb[1]), q(rgb[2]));
        let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
        (y, (b - y) / 1.8814, (r - y) / 1.4746)
    }
}

impl FrameFilter for DoviP5 {
    fn media_type(&self) -> sys::AVMediaType {
        sys::AVMediaType::AVMEDIA_TYPE_VIDEO
    }

    fn filter_frame(&mut self, mut frame: Frame, _ctx: &mut FrameFilterContext) -> Result<Option<Frame>, FrameFilterError> {
        if ez_ffmpeg::util::ffmpeg_utils::frame_is_eof_marker(&frame) {
            return Ok(Some(frame));
        }
        unsafe {
            let f = frame.as_mut_ptr();
            let mut meta = std::mem::MaybeUninit::<Meta>::zeroed();
            if mmp_dovi_from_frame(f, meta.as_mut_ptr()) == 1 {
                self.last = Some(meta.assume_init());
            }
            let fmt = (*f).format;
            let Some(meta) = self.last else {
                if !self.warned {
                    log::warn!(target: "mmp", "Dolby Vision profile 5: a frame without RPU before any RPU; left as is");
                    self.warned = true;
                }
                return Ok(Some(frame));
            };
            if fmt != sys::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as i32 || meta.bl_bit_depth != 10 {
                if !self.warned {
                    log::warn!(target: "mmp", "Dolby Vision profile 5: format {fmt} / depth {} not handled; left as is",
                        meta.bl_bit_depth);
                    self.warned = true;
                }
                return Ok(Some(frame));
            }
            if sys::av_frame_make_writable(f) < 0 {
                return Err("Dolby Vision profile 5: cannot make the frame writable".into());
            }
            let planes = Planes {
                y: (*f).data[0],
                u: (*f).data[1],
                v: (*f).data[2],
                ls: [(*f).linesize[0] as usize, (*f).linesize[1] as usize, (*f).linesize[2] as usize],
                w: (*f).width as usize & !1,
                h: (*f).height as usize & !1,
            };
            self.convert(&Plan::new(meta), &planes);
            mmp_dovi_strip(f);
            (*f).color_primaries = sys::AVColorPrimaries::AVCOL_PRI_BT2020;
            (*f).color_trc = sys::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
            (*f).colorspace = sys::AVColorSpace::AVCOL_SPC_BT2020_NCL;
            (*f).color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;
        }
        self.frames += 1;
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_round_trip() {
        for x in [0.0f32, 0.001, 0.01, 0.1, 0.5, 1.0] {
            assert!((pq_eotf(pq_oetf(x)) - x).abs() < 1e-4 * (1.0 + x), "{x}");
        }
        // 100 cd/m2 is PQ 0.508
        assert!((pq_oetf(0.01) - 0.508).abs() < 0.001);
        let d = DoviP5::new();
        for x in [0.0f32, 0.0001, 0.01, 0.2, 0.9] {
            assert!((d.oetf.get(x.sqrt().sqrt()) - pq_oetf(x)).abs() < 2e-3, "{x}");
        }
    }

    fn curve(pivots: &[f32]) -> Curve {
        let mut c = Curve {
            num_pivots: pivots.len() as i32,
            pivots: [0.0; 9],
            method: [0; 8],
            poly: [[0.0; 3]; 8],
            mmr_order: [0; 8],
            mmr_constant: [0.0; 8],
            mmr: [[[0.0; 7]; 3]; 8],
        };
        c.pivots[..pivots.len()].copy_from_slice(pivots);
        c
    }

    #[test]
    fn piece_and_mmr() {
        let k = curve(&[0.0, 0.25, 0.5, 1.0]);
        assert_eq!(piece(&k, 0.1), 0);
        assert_eq!(piece(&k, 0.25), 1);
        assert_eq!(piece(&k, 0.7), 2);
        assert_eq!(piece(&k, 1.0), 2);
        let mut m = curve(&[0.0, 1.0]);
        m.method[0] = 1;
        m.mmr_order[0] = 2;
        m.mmr_constant[0] = 0.1;
        m.mmr[0][0] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        m.mmr[0][1] = [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let sig = [0.5, 0.4, 0.2];
        // 0.1 + y + y*cb*cr + cb^2
        let want = 0.1 + 0.5 + 0.5 * 0.4 * 0.2 + 0.4 * 0.4;
        assert!((mmr(&m, 0, sig) - want).abs() < 1e-6);
    }
}
