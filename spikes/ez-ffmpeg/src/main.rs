//! Spike: core's ffmpeg operations through ez-ffmpeg, in one static binary.
//!
//! Usage: ezff-spike <op> <args...>   (prints one JSON object on stdout)
//!   probe      <in>
//!   transcode  <in> <out.mp4> <sdr|unknown|hdr>
//!   remux      <in> <out.mp4> <audio-spec|-> <copy|aac>
//!   story      <in> <overlay.png> <out.mp4>
//!   thumb      <in> <out.png> <seek-ms>
//!   webp       <in> <out.webp> <width>
//!   decodes    <in> <stream-spec>
//!
//! Env: SPIKE_CPUS=n forces FFmpeg's CPU count (this limits every "auto"
//! thread count, including the filter graph, which ez-ffmpeg sets to auto).

use ez_ffmpeg::{container_info, stream_info, FfmpegContext, Input, Output, StreamMap};
use ffmpeg_sys_next as sys;
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::sync::Mutex;
use std::time::Instant;

// ---- log capture: FFmpeg messages go to a buffer, never to stdout ----

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;
impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        let line = format!("{} {}: {}", r.level(), r.target(), r.args());
        let mut v = LOG.lock().unwrap();
        if v.len() < 500 {
            v.push(line.trim_end().to_string());
        }
    }
    fn flush(&self) {}
}

// ---- colour filters, the same strings as core's FfmpegRunner ----

const HDR_CHAIN: &str = "zscale=t=linear:npl=100,format=gbrpf32le,\
zscale=p=bt709,tonemap=tonemap=hable:desat=0,\
zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

fn colour_filter(kind: &str) -> &'static str {
    match kind {
        "hdr" => HDR_CHAIN,
        "unknown" => "colorspace=all=bt709:iall=bt709",
        _ => "colorspace=bt709",
    }
}

/// Output settings shared by transcode and story (core's MP4 output args).
fn mp4_out(out: &str) -> Output {
    Output::from(out)
        .set_video_codec("libx264")
        .set_video_codec_opt("crf", "23")
        .set_video_codec_opt("preset", "veryfast")
        .set_video_codec_opt("threads", "2")
        // -color_primaries/-color_trc/-colorspace are AVCodecContext options.
        .set_video_codec_opt("color_primaries", "bt709")
        .set_video_codec_opt("color_trc", "bt709")
        .set_video_codec_opt("colorspace", "bt709")
        .set_pix_fmt("yuv420p")
        .set_format_opt("movflags", "+faststart")
}

fn run(ctx: ez_ffmpeg::error::Result<FfmpegContext>) -> Result<(), String> {
    let ctx = ctx.map_err(|e| format!("build: {e}"))?;
    let sched = ctx.start().map_err(|e| format!("start: {e}"))?;
    sched.wait().map_err(|e| format!("run: {e}"))
}

fn op(args: &[String]) -> Result<Value, String> {
    let a = |i: usize| args.get(i).map(String::as_str).ok_or(format!("missing argument {i}"));
    match a(0)? {
        "probe" => probe(a(1)?),
        "transcode" => {
            let (input, out, kind) = (a(1)?, a(2)?, a(3)?);
            run(FfmpegContext::builder()
                .input(Input::from(input)) // autorotate is on by default
                .output(
                    mp4_out(out)
                        .add_stream_map("0:v:0")
                        .add_stream_map(StreamMap::new("0:a:0?").codec("aac"))
                        .set_video_filter(colour_filter(kind)),
                )
                .build())?;
            Ok(json!({ "output": probe(out)? }))
        }
        "remux" => {
            let (input, out, audio, mode) = (a(1)?, a(2)?, a(3)?, a(4)?);
            let mut o = Output::from(out)
                .add_stream_map_with_copy("0:v:0")
                .set_format_opt("movflags", "+faststart");
            if audio != "-" {
                let spec = format!("0:{audio}");
                o = if mode == "copy" {
                    o.add_stream_map_with_copy(spec)
                } else {
                    o.add_stream_map(StreamMap::new(spec).codec("aac"))
                };
            }
            run(FfmpegContext::builder().input(Input::from(input)).output(o).build())?;
            Ok(json!({ "output": probe(out)? }))
        }
        "story" => {
            let (input, png, out) = (a(1)?, a(2)?, a(3)?);
            // Same shape as core's story graph: colour fix, crop, canvas, overlay.
            let graph = "[0:v]colorspace=all=bt709:iall=bt709,crop=iw:min(ih\\,iw*16/9),\
scale=720:1280:force_original_aspect_ratio=decrease,\
pad=720:1280:(ow-iw)/2:(oh-ih)/2:black[bg];\
[1:v]scale=360:-1[ov];[bg][ov]overlay=(W-w)/2:H-h-80:format=auto[outv]";
            run(FfmpegContext::builder()
                .input(Input::from(input))
                .input(Input::from(png))
                .filter_desc(graph)
                .output(
                    mp4_out(out)
                        .add_stream_map("[outv]")
                        .add_stream_map(StreamMap::new("0:a:0?").codec("aac")),
                )
                .build())?;
            Ok(json!({ "output": probe(out)? }))
        }
        "thumb" => {
            let (input, out, ms) = (a(1)?, a(2)?, a(3)?);
            let us: i64 = ms.parse::<i64>().map_err(|e| e.to_string())? * 1000;
            run(FfmpegContext::builder()
                .input(Input::from(input).set_start_time_us(us))
                .output(
                    Output::from(out)
                        .add_stream_map("0:v:0")
                        .set_video_filter("scale=320:-1")
                        .set_max_video_frames(1)
                        .set_format_opt("update", "1"),
                )
                .build())?;
            Ok(json!({ "output": probe(out)? }))
        }
        "webp" => {
            let (input, out, width) = (a(1)?, a(2)?, a(3)?);
            run(FfmpegContext::builder()
                .input(Input::from(input))
                .output(
                    Output::from(out)
                        .add_stream_map("0:v:0")
                        .set_video_filter(format!("scale={width}:-1:flags=lanczos"))
                        .set_video_codec("libwebp_anim")
                        .set_video_codec_opt("quality", "75")
                        .set_format_opt("loop", "0"),
                )
                .build())?;
            Ok(json!({ "output": probe(out)? }))
        }
        "decodes" => {
            let (input, spec) = (a(1)?, a(2)?);
            let r = run(FfmpegContext::builder()
                .input(Input::from(input))
                .output(Output::from("-").set_format("null").add_stream_map(spec.to_string()))
                .build());
            Ok(json!({ "decodes": r.is_ok(), "error": r.err() }))
        }
        other => Err(format!("unknown op {other}")),
    }
}

// ---- probe: ez-ffmpeg for the basics, raw FFI for what core also needs ----

unsafe fn cstr(p: *const std::os::raw::c_char) -> Option<String> {
    (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
}

fn probe(path: &str) -> Result<Value, String> {
    let duration_us = container_info::get_duration_us(path).map_err(|e| e.to_string())?;
    let format = container_info::get_format(path).map_err(|e| e.to_string())?;
    let infos = stream_info::find_all_stream_infos(path).map_err(|e| e.to_string())?;
    let extra = probe_extra(path)?;

    let mut streams = Vec::new();
    for s in &infos {
        let mut v = match s {
            stream_info::StreamInfo::Video { index, codec_name, width, height, fps, rotate, bit_rate, .. } => json!({
                "index": index, "type": "video", "codec": codec_name, "width": width,
                "height": height, "fps": (fps * 1000.0).round() / 1000.0, "rotation": rotate, "bit_rate": bit_rate }),
            stream_info::StreamInfo::Audio { index, codec_name, sample_rate, bit_rate, .. } => json!({
                "index": index, "type": "audio", "codec": codec_name, "sample_rate": sample_rate, "bit_rate": bit_rate }),
            other => json!({ "index": other.index(), "type": other.stream_type() }),
        };
        if let Some(e) = extra.get(s.index() as usize) {
            v.as_object_mut().unwrap().extend(e.as_object().unwrap().clone());
        }
        streams.push(v);
    }
    Ok(json!({ "format": format, "duration_s": duration_us as f64 / 1e6, "streams": streams }))
}

/// Fields that ez-ffmpeg's StreamInfo does not give (profile, level, pixel
/// format and colour tag names, channels). Core's remux policy needs them.
fn probe_extra(path: &str) -> Result<Vec<Value>, String> {
    unsafe {
        let c = CString::new(path).unwrap();
        let mut ctx: *mut sys::AVFormatContext = std::ptr::null_mut();
        if sys::avformat_open_input(&mut ctx, c.as_ptr(), std::ptr::null(), std::ptr::null_mut()) < 0 {
            return Err("open failed".into());
        }
        sys::avformat_find_stream_info(ctx, std::ptr::null_mut());
        let mut out = Vec::new();
        for i in 0..(*ctx).nb_streams as usize {
            let par = (*(*(*ctx).streams.add(i))).codecpar;
            let p = &*par;
            let mut v = json!({
                "profile": cstr(sys::avcodec_profile_name(p.codec_id, p.profile)),
                "level": (p.level > 0).then_some(p.level),
            });
            let o = v.as_object_mut().unwrap();
            if p.codec_type == sys::AVMediaType::AVMEDIA_TYPE_VIDEO {
                let pix: sys::AVPixelFormat = std::mem::transmute(p.format);
                o.insert("pix_fmt".into(), json!(cstr(sys::av_get_pix_fmt_name(pix))));
                o.insert("color_primaries".into(), json!(cstr(sys::av_color_primaries_name(p.color_primaries))));
                o.insert("color_transfer".into(), json!(cstr(sys::av_color_transfer_name(p.color_trc))));
                o.insert("color_space".into(), json!(cstr(sys::av_color_space_name(p.color_space))));
            } else if p.codec_type == sys::AVMediaType::AVMEDIA_TYPE_AUDIO {
                o.insert("channels".into(), json!(p.ch_layout.nb_channels));
            }
            out.push(v);
        }
        sys::avformat_close_input(&mut ctx);
        Ok(out)
    }
}

fn main() {
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    ez_ffmpeg::set_ffmpeg_log_level(ez_ffmpeg::FfmpegLogLevel::Warning);
    if let Some(n) = std::env::var("SPIKE_CPUS").ok().and_then(|v| v.parse().ok()) {
        unsafe { sys::av_cpu_force_count(n) };
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let t = Instant::now();
    let result = op(&args);
    let log = std::mem::take(&mut *LOG.lock().unwrap());
    let body = match result {
        Ok(v) => json!({ "ok": true, "op": args.first(), "elapsed_ms": t.elapsed().as_millis() as u64, "result": v, "log": log }),
        Err(e) => json!({ "ok": false, "op": args.first(), "error": e, "log": log }),
    };
    println!("{body}");
    std::process::exit(if body["ok"] == true { 0 } else { 1 });
}
