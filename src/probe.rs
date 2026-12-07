//! Probe with libavformat (linked). The structs are read by src/shim.c; the log goes to a buffer, never into the
//! result.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};

use crate::json::Json;

/// Keep in sync with mmp_stream_info_t in src/shim.c.
#[repr(C)]
struct StreamInfo {
    index: i32,
    media_type: *const c_char,
    codec: *const c_char,
    width: i32,
    height: i32,
    pix_fmt: *const c_char,
    color_transfer: *const c_char,
    color_primaries: *const c_char,
    has_rotation: i32,
    rotation: f64,
    nb_frames: i64,
    frame_rate_num: i32,
    frame_rate_den: i32,
    sample_rate: i32,
    channels: i32,
    bit_rate: i64,
}

extern "C" {
    fn mmp_log_capture(level: c_int);
    fn mmp_log_take(out: *mut c_char, capacity: usize) -> usize;
    fn mmp_strerror(code: c_int, out: *mut c_char, capacity: usize);
    fn mmp_open(path: *const c_char, out: *mut *mut c_void) -> c_int;
    fn mmp_close(ctx: *mut c_void);
    fn mmp_format_name(ctx: *const c_void) -> *const c_char;
    fn mmp_duration_us(ctx: *const c_void) -> i64;
    fn mmp_bit_rate(ctx: *const c_void) -> i64;
    fn mmp_stream_count(ctx: *const c_void) -> c_uint;
    fn mmp_stream_info(ctx: *const c_void, index: c_uint, out: *mut StreamInfo) -> c_int;
}

const AV_LOG_WARNING: c_int = 24;

/// Sends the ffmpeg log (warnings and errors) to a buffer. Call once in the worker process.
pub fn capture_log() {
    unsafe { mmp_log_capture(AV_LOG_WARNING) }
}

/// The ffmpeg log lines since the last call.
pub fn take_log() -> Vec<String> {
    let mut buffer = vec![0u8; 32768];
    let n = unsafe { mmp_log_take(buffer.as_mut_ptr().cast(), buffer.len()) };
    String::from_utf8_lossy(&buffer[..n])
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn text(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
    }
}

fn av_error(code: c_int) -> String {
    let mut buffer = [0 as c_char; 256];
    unsafe { mmp_strerror(code, buffer.as_mut_ptr(), buffer.len()) };
    text(buffer.as_ptr()).unwrap_or_else(|| format!("error {code}"))
}

/// Container and streams. Error when ffmpeg cannot open the file.
pub fn probe(path: &str) -> Result<Json, String> {
    let c_path = CString::new(path).map_err(|_| "path has a zero byte")?;
    let mut ctx: *mut c_void = std::ptr::null_mut();
    let ret = unsafe { mmp_open(c_path.as_ptr(), &mut ctx) };
    if ret < 0 {
        return Err(format!("ffmpeg cannot read the file: {}", av_error(ret)));
    }

    let duration_us = unsafe { mmp_duration_us(ctx) };
    let bit_rate = unsafe { mmp_bit_rate(ctx) };
    let mut streams = Vec::new();
    let mut first_video: Option<Json> = None;
    for i in 0..unsafe { mmp_stream_count(ctx) } {
        let mut s: StreamInfo = unsafe { std::mem::zeroed() };
        if unsafe { mmp_stream_info(ctx, i, &mut s) } != 0 {
            continue;
        }
        let media_type = text(s.media_type);
        let mut stream = Json::obj()
            .with("index", s.index)
            .with("type", media_type.clone())
            .with("codec", text(s.codec))
            .with("bit_rate", (s.bit_rate > 0).then_some(s.bit_rate));
        match media_type.as_deref() {
            Some("video") => {
                let fps = (s.frame_rate_den > 0 && s.frame_rate_num > 0)
                    .then(|| s.frame_rate_num as f64 / s.frame_rate_den as f64);
                stream = stream
                    .with("width", s.width)
                    .with("height", s.height)
                    .with("rotation", (s.has_rotation != 0).then_some(s.rotation))
                    .with("pix_fmt", text(s.pix_fmt))
                    .with("color_transfer", text(s.color_transfer))
                    .with("color_primaries", text(s.color_primaries))
                    .with("nb_frames", (s.nb_frames > 0).then_some(s.nb_frames))
                    .with("frame_rate", fps);
                if first_video.is_none() {
                    first_video = Some(stream.clone());
                }
            }
            Some("audio") => {
                stream = stream.with("sample_rate", s.sample_rate).with("channels", s.channels);
            }
            _ => {}
        }
        streams.push(stream);
    }
    let format_name = text(unsafe { mmp_format_name(ctx) });
    unsafe { mmp_close(ctx) };

    // The fields that core's probeDimensionsAndRotation needs, from the first video stream.
    let duration = (duration_us > 0).then(|| duration_us as f64 / 1_000_000.0);
    let summary = first_video.as_ref().map(|v| {
        Json::obj()
            .with("width", v.get("width").cloned().unwrap_or(Json::Null))
            .with("height", v.get("height").cloned().unwrap_or(Json::Null))
            .with("rotation", v.get("rotation").cloned().unwrap_or(Json::Null))
            .with("duration_seconds", duration)
    });
    Ok(Json::obj()
        .with("format_name", format_name)
        .with("duration_seconds", duration)
        .with("bit_rate", (bit_rate > 0).then_some(bit_rate))
        .with("video", summary.unwrap_or(Json::Null))
        .with("streams", Json::Arr(streams)))
}
