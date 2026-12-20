//! FFmpeg (linked statically). The probe reads the structs through ffmpeg-sys-next, in one pass. The
//! conversions are core's FfmpegRunner commands, built with ez-ffmpeg, which runs FFmpeg's own pipeline
//! (auto-rotate, audio framing, timestamps, faststart). Only this file uses ez-ffmpeg.

use std::ffi::{c_char, CStr, CString};

use ez_ffmpeg::core::context::output::VSyncMethod;
use ez_ffmpeg::{FfmpegContext, Input, Output, StreamMap};
use ffmpeg_sys_next as sys;
use serde_json::{json, Map, Value};

use crate::rules::{Crop, Trim};

// ---------------------------------------------------------------- probe

unsafe fn text(p: *const c_char) -> Option<String> {
    (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
}

fn rational(r: sys::AVRational) -> Option<f64> {
    (r.num > 0 && r.den > 0).then(|| (r.num as f64 / r.den as f64 * 1000.0).round() / 1000.0)
}

/// FFmpeg's CPU count for this process: every "auto" thread count follows it, including the filter graph that
/// ez-ffmpeg always sets to auto (there is no `-filter_threads` in ez-ffmpeg).
pub fn set_cpu_count(n: u32) {
    THREADS.store(n.max(1), std::sync::atomic::Ordering::Relaxed);
    crate::dovi::set_threads(n);
    unsafe { sys::av_cpu_force_count(n as i32) };
}

static THREADS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);

/// An input whose decoders use the worker's thread count. ez-ffmpeg opens decoders with `threads=auto`, and
/// FFmpeg's frame threading then starts cores + 1 threads.
fn open(path: &str) -> Input {
    let n = THREADS.load(std::sync::atomic::Ordering::Relaxed).to_string();
    Input::from(path).set_video_codec_opt("threads", n)
}

/// Dolby Vision profile 5: no backward compatible base layer, so the frames need the RPU (src/dovi.rs).
fn dovi_p5(probe: &Value) -> bool {
    probe["video"]["dolby_vision"]["profile"].as_i64() == Some(5)
}

/// `open` with, for Dolby Vision profile 5, the frame filter that turns the frames into HDR10.
fn open_video(path: &str, probe: &Value) -> Input {
    let input = open(path);
    if !dovi_p5(probe) {
        return input;
    }
    let mut pipeline: ez_ffmpeg::filter::frame_pipeline_builder::FramePipelineBuilder =
        sys::AVMediaType::AVMEDIA_TYPE_VIDEO.into();
    if let Some(index) = probe["video"]["index"].as_u64() {
        pipeline = pipeline.set_stream_index(index as usize);
    }
    input.add_frame_pipeline(pipeline.filter("dolby-vision-p5", Box::new(crate::dovi::DoviP5::new())))
}

pub fn version() -> String {
    unsafe { text(sys::av_version_info()) }.unwrap_or_default()
}

/// Container and every stream. Never fails because of a stream it cannot decode: `decodable` tells.
/// `video` is the first video stream (core's `-select_streams v:0`), with core's two rotation conventions:
/// `rotation` is clockwise (core's readRotation: the `rotate` tag, else the negated display matrix) and
/// `matrix_rotation` is the display matrix angle (core's probeVideo: the matrix, else the negated tag).
pub fn probe(path: &str) -> Result<Value, String> {
    let c_path = CString::new(path).map_err(|_| "path has a zero byte")?;
    unsafe {
        let mut ctx: *mut sys::AVFormatContext = std::ptr::null_mut();
        let ret = sys::avformat_open_input(&mut ctx, c_path.as_ptr(), std::ptr::null(), std::ptr::null_mut());
        if ret < 0 {
            return Err(format!("cannot open: {}", av_error(ret)));
        }
        let ret = sys::avformat_find_stream_info(ctx, std::ptr::null_mut());
        let result = describe(ctx, ret);
        sys::avformat_close_input(&mut ctx);
        Ok(result)
    }
}

unsafe fn describe(ctx: *mut sys::AVFormatContext, find_info_ret: i32) -> Value {
    let c = &*ctx;
    let duration = (c.duration != i64::MIN && c.duration > 0).then(|| c.duration as f64 / 1e6);
    let mut streams = Vec::new();
    for i in 0..c.nb_streams as usize {
        streams.push(stream(&**c.streams.add(i)));
    }
    let video = streams.iter().find(|s| s["type"] == "video").cloned();
    let audio = streams.iter().filter(|s| s["type"] == "audio").cloned().collect::<Vec<_>>();
    let mut out = json!({
        "format_name": text((*c.iformat).name),
        "duration_seconds": duration,
        "bit_rate": (c.bit_rate > 0).then_some(c.bit_rate),
        "streams": streams,
        "audio_streams": audio,
        "video": video,
    });
    if find_info_ret < 0 {
        out["find_stream_info_error"] = json!(av_error(find_info_ret));
    }
    out
}

unsafe fn stream(st: &sys::AVStream) -> Value {
    let p = &*st.codecpar;
    let kind = text(sys::av_get_media_type_string(p.codec_type)).unwrap_or_else(|| "unknown".into());
    let mut m = Map::new();
    m.insert("index".into(), json!(st.index));
    m.insert("type".into(), json!(kind));
    m.insert("codec".into(), json!(text(sys::avcodec_get_name(p.codec_id))));
    m.insert("profile".into(), json!(text(sys::avcodec_profile_name(p.codec_id, p.profile))));
    m.insert("level".into(), json!((p.level > 0).then_some(p.level)));
    m.insert("decodable".into(), json!(!sys::avcodec_find_decoder(p.codec_id).is_null()));
    m.insert("bit_rate".into(), json!((p.bit_rate > 0).then_some(p.bit_rate)));
    m.insert("nb_frames".into(), json!((st.nb_frames > 0).then_some(st.nb_frames)));
    if p.codec_type == sys::AVMediaType::AVMEDIA_TYPE_VIDEO {
        let pix: sys::AVPixelFormat = std::mem::transmute(p.format);
        let (rotation, matrix_rotation) = rotations(st, p);
        let swap = rotation.is_some_and(|r| r % 180 == 90);
        m.insert("width".into(), json!(p.width));
        m.insert("height".into(), json!(p.height));
        m.insert("display_width".into(), json!(if swap { p.height } else { p.width }));
        m.insert("display_height".into(), json!(if swap { p.width } else { p.height }));
        m.insert("rotation".into(), json!(rotation));
        // Pixel aspect ratio (stream, else codec), "num:den"; None when unknown.
        let sar = if st.sample_aspect_ratio.num > 0 { st.sample_aspect_ratio } else { p.sample_aspect_ratio };
        m.insert("sar".into(), json!((sar.num > 0 && sar.den > 0).then(|| format!("{}:{}", sar.num, sar.den))));
        if let Some((profile, level, compat, el)) = crate::dovi::stream_config(p) {
            m.insert(
                "dolby_vision".into(),
                json!({ "profile": profile, "level": level, "bl_compatibility_id": compat, "el_present": el }),
            );
        }
        m.insert("matrix_rotation".into(), json!(matrix_rotation));
        m.insert("pix_fmt".into(), json!(text(sys::av_get_pix_fmt_name(pix))));
        m.insert("color_range".into(), json!(text(sys::av_color_range_name(p.color_range))));
        m.insert("color_space".into(), json!(text(sys::av_color_space_name(p.color_space))));
        m.insert("color_transfer".into(), json!(text(sys::av_color_transfer_name(p.color_trc))));
        m.insert("color_primaries".into(), json!(text(sys::av_color_primaries_name(p.color_primaries))));
        m.insert("fps".into(), json!(rational(st.avg_frame_rate).or(rational(st.r_frame_rate))));
        m.insert("attached_pic".into(), json!(st.disposition & 0x0400 != 0));
    } else if p.codec_type == sys::AVMediaType::AVMEDIA_TYPE_AUDIO {
        m.insert("sample_rate".into(), json!(p.sample_rate));
        m.insert("channels".into(), json!(p.ch_layout.nb_channels));
    }
    Value::Object(m)
}

/// (clockwise as core's readRotation, display-matrix angle as core's probeVideo), both 0..359.
unsafe fn rotations(st: &sys::AVStream, p: &sys::AVCodecParameters) -> (Option<i32>, Option<i32>) {
    let key = CString::new("rotate").unwrap();
    let tag = sys::av_dict_get(st.metadata, key.as_ptr(), std::ptr::null(), 0);
    let tag: Option<i32> = if tag.is_null() { None } else { text((*tag).value).and_then(|v| v.trim().parse().ok()) };
    let sd = sys::av_packet_side_data_get(
        p.coded_side_data,
        p.nb_coded_side_data,
        sys::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
    );
    let matrix = if sd.is_null() || (*sd).size < 36 {
        None
    } else {
        let angle = sys::av_display_rotation_get((*sd).data as *const i32);
        angle.is_finite().then(|| angle.round() as i32)
    };
    let clockwise = tag.or(matrix.map(|a| -a)).map(|r| r.rem_euclid(360));
    let matrix_angle = matrix.or(tag.map(|t| -t)).map(|r| r.rem_euclid(360));
    (clockwise, matrix_angle)
}

fn av_error(code: i32) -> String {
    let mut buf = [0 as c_char; 128];
    unsafe {
        sys::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

// ---------------------------------------------------------------- filters (core's strings)

const HDR_TONEMAP: &str = "zscale=t=linear:npl=100,format=gbrpf32le,\
zscale=p=bt709,tonemap=tonemap=hable:desat=0,\
zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

fn unknown_tag(tag: &str) -> bool {
    matches!(tag.trim().to_lowercase().as_str(), "" | "unknown" | "unspecified" | "reserved")
}

/// core's buildVideoColorFilter.
pub fn color_filter(space: &str, primaries: &str, transfer: &str) -> &'static str {
    match transfer.trim() {
        "arib-std-b67" | "smpte2084" => HDR_TONEMAP,
        _ if unknown_tag(space) || unknown_tag(primaries) || unknown_tag(transfer) => {
            "colorspace=all=bt709:iall=bt709"
        }
        _ => "colorspace=bt709",
    }
}

fn parse_sar(s: Option<&str>) -> (i64, i64) {
    let mut it = s.unwrap_or("1:1").split(':').map(|x| x.parse::<i64>().unwrap_or(0));
    match (it.next(), it.next()) {
        (Some(n), Some(d)) if n > 0 && d > 0 => (n, d),
        _ => (1, 1),
    }
}

/// Square pixels, and with `even` an even size of at least 2 (yuv420p and the colorspace filter need it).
/// The pixel aspect ratio comes from the probe (stream, else codec): FFmpeg's frames do not carry a ratio that is
/// only in the container. Autorotate has already turned the frame, so a 90/270 rotation inverts the ratio.
/// Not in core: core keeps non-square pixels, and its colour filter fails on odd sizes.
fn square_pixels(probe: &Value, even: bool) -> String {
    let v = &probe["video"];
    let (mut n, mut d) = parse_sar(v["sar"].as_str());
    if v["rotation"].as_i64().is_some_and(|r| r.rem_euclid(180) == 90) {
        std::mem::swap(&mut n, &mut d);
    }
    let w = if n == d { "iw".to_string() } else { format!("iw*{n}/{d}") };
    if even {
        format!("scale=w=max(2\\,2*trunc({w}/2)):h=max(2\\,2*trunc(ih/2)),setsar=1")
    } else if n == d {
        "setsar=1".into()
    } else {
        format!("scale=w=max(1\\,round({w})):h=ih,setsar=1")
    }
}

/// The colour filter for a picture (PNG) of the video: the HDR tonemap of the video ops, else nothing
/// (swscale converts SDR to RGB with the frame's own tags). Not in core: core's thumbnails of HDR video are pale.
fn picture_color(probe: &Value) -> Option<&'static str> {
    (dovi_p5(probe) || matches!(probe["video"]["color_transfer"].as_str(), Some("arib-std-b67" | "smpte2084")))
        .then_some(HDR_TONEMAP)
}

/// core's shortEdgeCapFilter.
fn short_edge_cap(max: u32) -> String {
    let w = format!("2*trunc(min({max}\\,iw)/2)");
    let h = format!("2*trunc(min({max}\\,ih)/2)");
    format!("scale=w=if(lte(iw\\,ih)\\,{w}\\,-2):h=if(lte(iw\\,ih)\\,-2\\,{h})")
}

/// core's story frame, for the `story` op of `/v1/process` (`/v1/media/run` takes the canvas from the request).
pub const STORY_CANVAS: (i64, i64) = (1080, 1920);

fn even_at_least_two(v: i64) -> i64 {
    (v - v % 2).max(2)
}

/// core's storyCanvas, for a canvas of `cw × ch`: at most `cw` wide (and `max_short_side`), not wider than the
/// video needs.
fn story_canvas(display: Option<(i64, i64)>, max_short_side: u32, (cw, ch): (i64, i64)) -> String {
    let cap = if max_short_side > 0 { cw.min(max_short_side as i64) } else { cw };
    let fitted = match display {
        Some((w, h)) => w.max(h * cw / ch),
        None => cap,
    };
    let w = even_at_least_two(cap.min(fitted));
    let h = even_at_least_two(w * ch / cw);
    format!("{w}:{h}")
}

/// core's storyFilterGraph; the output label is `[v]`.
/// Changed from core: square pixels first, and the colour filter after the scale, so it gets an even size
/// (core's graph fails with "Invalid odd size" when the crop or the source has an odd size) and a small frame.
fn story_graph(square: &str, color: &str, frame: &str, crop: Option<Crop>, overlay: bool) -> String {
    let crop = crop
        .map(|c| {
            format!(
                "crop=iw*{:.6}:ih*{:.6}:iw*{:.6}:ih*{:.6},",
                c.width.min(1.0 - c.left),
                c.height.min(1.0 - c.top),
                c.left,
                c.top
            )
        })
        .unwrap_or_default();
    let video = format!(
        "[0:v:0]{square},{crop}scale={frame}:force_original_aspect_ratio=decrease:force_divisible_by=2,{color},\
pad={frame}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,format=yuv420p"
    );
    if !overlay {
        return format!("{video}[v]");
    }
    format!(
        "{video}[frame];[1:v:0]scale={frame}:out_color_matrix=bt709:out_range=tv,format=yuva420p[overlay];\
[frame][overlay]overlay=0:0:format=yuv420[v]"
    )
}

// ---------------------------------------------------------------- conversions

/// The start of the error text of a step that ran past its time limit (see `set_deadline`).
pub const TIMEOUT: &str = "timeout:";

thread_local! {
    static DEADLINE: std::cell::Cell<Option<(std::time::Instant, u64)>> = const { std::cell::Cell::new(None) };
}

/// The end of the time of the next FFmpeg runs of this thread (an output of `/v1/media/run`), or None. A run that is
/// still busy then is stopped, and its error starts with TIMEOUT. The worker exits after such a job, so no FFmpeg
/// thread of the stopped run stays.
pub fn set_deadline(secs: Option<u64>) {
    DEADLINE.with(|d| d.set(secs.map(|s| (std::time::Instant::now() + std::time::Duration::from_secs(s), s))));
}

fn run(ctx: ez_ffmpeg::error::Result<FfmpegContext>) -> Result<(), String> {
    let ctx = ctx.map_err(|e| format!("setup: {e}"))?;
    let scheduler = ctx.start().map_err(|e| format!("start: {e}"))?;
    let Some((deadline, secs)) = DEADLINE.with(|d| d.get()) else {
        return scheduler.wait().map_err(|e| format!("ffmpeg: {e}"));
    };
    while !scheduler.is_ended() {
        if std::time::Instant::now() >= deadline {
            scheduler.abort();
            return Err(format!("{TIMEOUT} the step took longer than {secs} s"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    scheduler.wait().map_err(|e| format!("ffmpeg: {e}"))
}

/// core's BT709_YUV420_FASTSTART + libx264, metadata not copied (STRIP_CONTAINER_METADATA).
fn h264_output(out: &str, crf: u32, preset: &str, threads: u32) -> Output {
    Output::from(out)
        .set_video_codec("libx264")
        .set_video_codec_opt("crf", crf.to_string())
        .set_video_codec_opt("preset", preset)
        .set_video_codec_opt("threads", threads.to_string())
        .set_video_codec_opt("color_primaries", "bt709")
        .set_video_codec_opt("color_trc", "bt709")
        .set_video_codec_opt("colorspace", "bt709")
        .set_video_codec_opt("color_range", "tv")
        .set_pix_fmt("yuv420p")
        .set_format_opt("movflags", "+faststart")
        .disable_auto_copy_metadata()
}

/// An FFmpeg run can end without an error and still write a file with no video (an input without frames).
fn has_video(out: &str) -> Result<(), String> {
    let p = probe(out)?;
    if p["video"].is_null() {
        return Err("the output has no video stream (the input has no decodable frames)".into());
    }
    Ok(())
}

fn video_tags(probe: &Value) -> (String, String, String, Option<(i64, i64)>) {
    let v = &probe["video"];
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let display = v["display_width"].as_i64().zip(v["display_height"].as_i64());
    if dovi_p5(probe) {
        // The frame filter makes them BT.2020 PQ before the filter graph.
        return ("bt2020nc".into(), "bt2020".into(), "smpte2084".into(), display);
    }
    if is_grey(probe) {
        // Not in core: a grey frame has no colour matrix after FFmpeg's conversion to YUV, so `colorspace=bt709`
        // fails ("Unsupported input colorspace 2"). An empty matrix gives core's other filter, which sets the input
        // tags itself (`iall=bt709`).
        return (String::new(), s("color_primaries"), s("color_transfer"), display);
    }
    (s("color_space"), s("color_primaries"), s("color_transfer"), display)
}

fn is_grey(probe: &Value) -> bool {
    probe["video"]["pix_fmt"].as_str().is_some_and(|p| p.starts_with("gray") || p.starts_with("ya"))
}

/// After the colour filter: limited range and 8-bit 4:2:0. Not in core: core's colour filter keeps the range of
/// the input, so a full-range source gave a full-range output (`yuvj420p`), which some players show with wrong
/// levels. `scale` converts the levels; it does nothing when the frame is already limited-range yuv420p.
const LIMITED_420: &str = "scale=out_range=tv,format=yuv420p";

pub struct Encode<'a> {
    pub crf: u32,
    pub preset: &'a str,
    pub include_audio: bool,
    pub audio_stream: Option<u32>,
    pub max_short_side: u32,
    pub threads: u32,
    /// Only this span of the input (core's VideoTrim input options: video and audio are cut alike).
    pub trim: Option<Trim>,
    /// The story frame (`story_mp4` only): width and height of its shape.
    pub canvas: (i64, i64),
}

/// `open_video` with core's trim: `-ss start -t span` as input options.
fn open_trimmed(path: &str, probe: &Value, trim: Option<Trim>) -> Input {
    let input = open_video(path, probe);
    match trim {
        Some(t) => input
            .set_start_time_us(t.start_ms as i64 * 1000)
            .set_recording_time_us((t.end_ms - t.start_ms) as i64 * 1000),
        None => input,
    }
}

/// core's EVEN_SIDES_FILTER, for a crop when there is no cap.
const EVEN_SIDES: &str = "scale=trunc(iw/2)*2:trunc(ih/2)*2";

/// core's transcodeToMp4 and transcodeEditedToMp4 (`crop`: the part of the upright picture to keep).
pub fn transcode_mp4(input: &str, out: &str, e: &Encode, crop: Option<Crop>) -> Result<Value, String> {
    let probe = probe(input)?;
    let (space, primaries, transfer, _) = video_tags(&probe);
    // Changed from core (crop, colour, then cap): square pixels, the crop and the cap first, so the colour filter
    // gets an even size and works on the small frame (an 8K source is converted at 1080p, not at 8K).
    let mut vf = square_pixels(&probe, true);
    if let Some(c) = crop {
        vf = format!("{vf},{}", c.ffmpeg_filter());
    }
    if e.max_short_side > 0 {
        vf = format!("{vf},{}", short_edge_cap(e.max_short_side));
    } else if crop.is_some() {
        vf = format!("{vf},{EVEN_SIDES}");
    }
    vf = format!("{vf},{},{LIMITED_420}", color_filter(&space, &primaries, &transfer));
    let mut o = h264_output(out, e.crf, e.preset, e.threads).add_stream_map("0:v:0").set_video_filter(vf.clone());
    if let (true, Some(a)) = (e.include_audio, e.audio_stream) {
        o = o.add_stream_map(StreamMap::new(format!("0:{a}")).codec("aac"));
    }
    run(FfmpegContext::builder().input(open_trimmed(input, &probe, e.trim)).output(o).build())?;
    has_video(out)?;
    Ok(json!({ "filter": vf, "dolby_vision_p5": dovi_p5(&probe) }))
}

pub fn story_mp4(input: &str, overlay: Option<&str>, crop: Option<Crop>, out: &str, e: &Encode) -> Result<Value, String> {
    let probe = probe(input)?;
    let (space, primaries, transfer, display) = video_tags(&probe);
    let color = color_filter(&space, &primaries, &transfer);
    let frame = story_canvas(display, e.max_short_side, e.canvas);
    let graph = story_graph(&square_pixels(&probe, false), color, &frame, crop, overlay.is_some());
    let mut b = FfmpegContext::builder().input(open_trimmed(input, &probe, e.trim));
    if let Some(png) = overlay {
        b = b.input(Input::from(png));
    }
    let mut o = h264_output(out, e.crf, e.preset, e.threads).add_stream_map("[v]");
    if let (true, Some(a)) = (e.include_audio, e.audio_stream) {
        o = o.add_stream_map(StreamMap::new(format!("0:{a}")).codec("aac"));
    }
    run(b.filter_desc(graph.as_str()).output(o).build())?;
    has_video(out)?;
    Ok(json!({ "canvas": frame, "filter_complex": graph }))
}

/// The MP4 muxer writes the Dolby Vision configuration record (dvcC/dvvC) of a copied stream only at this
/// compliance level. Without the record, a copied profile 5 stream is no longer known as Dolby Vision, and its
/// colours are wrong (IPT shown as YUV).
const KEEP_DOVI_STRICT: &str = "unofficial";

/// `reencode`: the audio to AAC, mixed down to `max_channels` when `channels` is more.
pub fn remux_mp4(input: &str, out: &str, audio: Option<u32>, reencode: bool, channels: Option<u32>, max_channels: u32) -> Result<Value, String> {
    let mut o = Output::from(out)
        .add_stream_map_with_copy("0:v:0")
        .set_format_opt("movflags", "+faststart")
        .set_format_opt("strict", KEEP_DOVI_STRICT)
        .disable_auto_copy_metadata();
    if let Some(a) = audio {
        let spec = format!("0:{a}");
        o = if reencode {
            let o = o.add_stream_map(StreamMap::new(spec).codec("aac"));
            if channels.is_some_and(|c| c > max_channels) { o.set_audio_channels(max_channels as i32) } else { o }
        } else {
            o.add_stream_map_with_copy(spec)
        };
    }
    run(FfmpegContext::builder().input(open(input)).output(o).build())?;
    has_video(out)?;
    Ok(json!({}))
}

/// Square pixels and the HDR tonemap (picture_filter), then core's `scale=<width>:-1` when `width` is set.
fn cut_frame(input: &str, probe: &Value, out: &str, seek_us: Option<i64>, width: Option<u32>, one_frame: bool) -> Result<bool, String> {
    let vf = picture_filter(probe);
    let mut i = open_video(input, probe);
    if let Some(us) = seek_us {
        i = i.set_start_time_us(us);
    }
    let vf = match width {
        Some(w) => format!("{vf},scale={w}:-1"),
        None => vf,
    };
    let mut o = Output::from(out).add_stream_map("0:v:0").set_format_opt("update", "1").set_video_filter(vf);
    if one_frame {
        o = o.set_max_video_frames(1);
    }
    run(FfmpegContext::builder().input(i).output(o).build())?;
    Ok(std::fs::metadata(out).map(|m| m.len() > 0).unwrap_or(false))
}

/// core's makeVideoThumbnailPng: the cover frame; past the end, the last frame; on an error, the first frame.
/// The filter before a picture of the video: square pixels, and the HDR tonemap when the video is HDR.
fn picture_filter(probe: &Value) -> String {
    match picture_color(probe) {
        // The tonemap needs an even size (yuv420p at its end).
        Some(tonemap) => format!("{},{tonemap}", square_pixels(probe, true)),
        None => square_pixels(probe, false),
    }
}

pub fn video_thumbnail(input: &str, out: &str, cover_time_ms: Option<u64>, width: u32) -> Result<Value, String> {
    let probe = probe(input)?;
    let w = Some(width);
    if let Some(ms) = cover_time_ms.filter(|ms| *ms > 0) {
        match cut_frame(input, &probe, out, Some(ms as i64 * 1000), w, true) {
            Ok(true) => return Ok(json!({ "frame": "cover" })),
            Ok(false) => {
                // core: -sseof -1 with -update 1, so the last frame of the last second stays.
                let last_second = probe["duration_seconds"].as_f64().map(|d| ((d - 1.0).max(0.0) * 1e6) as i64);
                if cut_frame(input, &probe, out, last_second, w, false).unwrap_or(false) {
                    return Ok(json!({ "frame": "last" }));
                }
            }
            Err(e) => log::warn!(target: "mmp", "cover frame failed, using the first frame: {e}"),
        }
    }
    if cut_frame(input, &probe, out, None, w, true)? {
        Ok(json!({ "frame": "first" }))
    } else {
        Err("ffmpeg produced an empty thumbnail".into())
    }
}

pub fn first_frame(input: &str, out: &str) -> Result<Value, String> {
    if cut_frame(input, &probe(input)?, out, None, None, true)? {
        Ok(json!({}))
    } else {
        Err("ffmpeg produced an empty frame".into())
    }
}

/// core's transcodeAnimatedToWebp: `-vf scale=W:-1 -an -vsync 0 -c:v libwebp -loop 0 -q:v Q -compression_level 6`.
pub fn animated_webp(input: &str, out: &str, width: u32, quality: u32) -> Result<Value, String> {
    let mut o = Output::from(out)
        .add_stream_map("0:v:0")
        .set_vsync_method(VSyncMethod::VsyncPassthrough)
        .set_video_codec("libwebp")
        .set_video_qscale(quality as i32)
        .set_video_codec_opt("compression_level", "6")
        .set_format_opt("loop", "0");
    if width > 0 {
        o = o.set_video_filter(format!("scale={width}:-1"));
    }
    run(FfmpegContext::builder().input(open(input)).output(o).build())?;
    Ok(json!({}))
}

/// core's transcodeImageToWebp: `-c:v libwebp -q:v <quality>` (core: 80).
pub fn image_webp(input: &str, out: &str, quality: u32) -> Result<Value, String> {
    let o = Output::from(out).add_stream_map("0:v:0").set_video_codec("libwebp").set_video_qscale(quality as i32);
    run(FfmpegContext::builder().input(open(input)).output(o).build())?;
    Ok(json!({}))
}

/// core's decodes: true when FFmpeg decodes the stream to its end. Decode warnings are in the job's `log`.
pub fn decodes(input: &str, stream: &str) -> Result<Value, String> {
    let o = Output::from("-").set_format("null").add_stream_map(stream.to_string());
    let r = run(FfmpegContext::builder().input(open(input)).output(o).build());
    Ok(json!({ "decodes": r.is_ok(), "error": r.err() }))
}

/// core's NsfwFrameExtractor.decode: `[-ss seek] -i in -vf <filter> -frames:v n -f rawvideo -pix_fmt rgb24`.
/// The bytes written (0 when FFmpeg found no frame).
pub fn raw_frames(input: &str, seek_s: Option<f64>, filter: &str, max_frames: u32, out: &str) -> Result<u64, String> {
    let mut i = open(input);
    if let Some(s) = seek_s {
        i = i.set_start_time_us((s * 1e6) as i64);
    }
    let o = Output::from(out)
        .add_stream_map("0:v:0")
        .set_format("rawvideo")
        .set_video_codec("rawvideo")
        .set_pix_fmt("rgb24")
        .set_video_filter(filter.to_string())
        .set_max_video_frames(max_frames as i64);
    run(FfmpegContext::builder().input(i).output(o).build())?;
    Ok(std::fs::metadata(out).map(|m| m.len()).unwrap_or(0))
}

/// The clean original of a video: every video and audio stream copied into the same container type (the format
/// comes from the extension of `out`), with no container or stream metadata (GPS, device, dates), no chapters,
/// and no data, subtitle or attachment streams (an iPhone keeps a location track in a data stream). The display
/// matrix (rotation) is side data of the stream, so it stays.
pub fn clean_video(input: &str, out: &str, probe: &Value) -> Result<Value, String> {
    let mut o = Output::from(out).disable_auto_copy_metadata().set_format_opt("strict", KEEP_DOVI_STRICT);
    let mut kept = Vec::new();
    for s in probe["streams"].as_array().into_iter().flatten() {
        if matches!(s["type"].as_str(), Some("video" | "audio")) {
            let index = s["index"].as_u64().unwrap_or(0);
            o = o.add_stream_map_with_copy(format!("0:{index}"));
            kept.push(index);
        }
    }
    if kept.is_empty() {
        return Err("no video or audio stream".into());
    }
    if out.ends_with(".mp4") || out.ends_with(".mov") || out.ends_with(".m4v") || out.ends_with(".3gp") {
        o = o.set_format_opt("movflags", "+faststart");
    }
    run(FfmpegContext::builder().input(open(input)).output(o).build())?;
    Ok(json!({ "streams": kept }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_filter_matches_core() {
        assert_eq!(color_filter("bt709", "bt709", "bt709"), "colorspace=bt709");
        assert_eq!(color_filter("bt709", "unknown", "bt709"), "colorspace=all=bt709:iall=bt709");
        assert_eq!(color_filter("bt2020nc", "bt2020", "arib-std-b67"), HDR_TONEMAP);
        assert_eq!(color_filter("", "", "smpte2084"), HDR_TONEMAP);
    }

    #[test]
    fn story_canvas_matches_core() {
        assert_eq!(story_canvas(Some((1080, 1920)), 0, STORY_CANVAS), "1080:1920");
        assert_eq!(story_canvas(Some((720, 1280)), 0, STORY_CANVAS), "720:1280");
        assert_eq!(story_canvas(Some((1920, 1080)), 0, STORY_CANVAS), "1080:1920");
        assert_eq!(story_canvas(Some((720, 1280)), 540, STORY_CANVAS), "540:960");
        assert_eq!(story_canvas(None, 0, STORY_CANVAS), "1080:1920");
    }

    #[test]
    fn square_pixels_and_even_size() {
        let p = |sar: &str, rot: i64| json!({ "video": { "sar": sar, "rotation": rot } });
        assert_eq!(square_pixels(&p("1:1", 0), false), "setsar=1");
        assert_eq!(square_pixels(&p("1:1", 0), true), "scale=w=max(2\\,2*trunc(iw/2)):h=max(2\\,2*trunc(ih/2)),setsar=1");
        assert_eq!(square_pixels(&p("3:4", 0), true), "scale=w=max(2\\,2*trunc(iw*3/4/2)):h=max(2\\,2*trunc(ih/2)),setsar=1");
        // autorotate has turned the frame: the ratio is inverted
        assert_eq!(square_pixels(&p("3:4", 90), false), "scale=w=max(1\\,round(iw*4/3)):h=ih,setsar=1");
        assert_eq!(square_pixels(&json!({ "video": {} }), false), "setsar=1");
    }

    #[test]
    fn story_graph_scales_before_colour() {
        let g = story_graph("setsar=1", "colorspace=bt709", "1080:1920", None, false);
        assert!(g.find("scale=1080:1920").unwrap() < g.find("colorspace").unwrap(), "{g}");
    }

    #[test]
    fn short_edge_cap_matches_core() {
        assert_eq!(
            short_edge_cap(1080),
            "scale=w=if(lte(iw\\,ih)\\,2*trunc(min(1080\\,iw)/2)\\,-2):h=if(lte(iw\\,ih)\\,-2\\,2*trunc(min(1080\\,ih)/2))"
        );
    }
}
