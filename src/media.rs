//! The two calls of docs/media-api.md, run in a worker: `check` (at the upload) and `process` (in the caller's
//! background job). The decisions and their order are core's (MediaFileService for the checks,
//! MediaOptimizationService for the paths); each limit and option comes from the request.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::rules::{self, Crop, Trim, TrimRequest, VideoPath};
use crate::{clean, ff, magick, vips};

/// A field that must be in the request, and may be null.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

// ---------------------------------------------------------------- requests

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequest {
    pub input: String,
    #[serde(default)]
    pub declared_type: Option<String>,
    pub output_dir: String,
    #[serde(default)]
    pub overlay: Option<String>,
    #[serde(default)]
    pub crop: Option<Crop>,
    #[serde(default)]
    pub trim: Option<TrimRequest>,
    #[serde(default)]
    pub cover_time_ms: Option<i64>,
    pub time_limit_seconds: u64,
    pub limits: CheckLimits,
    pub clean: CleanOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckLimits {
    pub image_types: Vec<String>,
    pub video_types: Vec<String>,
    pub max_file_bytes: u64,
    #[serde(deserialize_with = "nullable")]
    pub max_video_seconds: Option<u64>,
    pub max_overlay_bytes: u64,
    pub max_megapixels: u64,
    pub max_megapixels_jpeg: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanOptions {
    pub heic_to: String,
    pub quality: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRequest {
    pub input: String,
    #[serde(rename = "type")]
    pub kind_type: String,
    pub output_dir: String,
    #[serde(default)]
    pub overlay: Option<String>,
    #[serde(default)]
    pub crop: Option<Crop>,
    #[serde(default)]
    pub story_crop: Option<Crop>,
    #[serde(default)]
    pub trim: Option<Trim>,
    #[serde(default)]
    pub cover_time_ms: Option<u64>,
    #[serde(default)]
    pub nsfw: Option<NsfwOptions>,
    pub time_limit_seconds: u64,
    pub time_limits: TimeLimits,
    /// The thumbnail of every file (core: 320).
    pub thumbnail_width: u32,
    /// The WebP quality of every lossy WebP: the photo variants, the animated WebP, the video thumbnail (core: 80).
    pub webp_quality: u32,
    #[serde(default)]
    pub video: Option<VideoOptions>,
    #[serde(default)]
    pub image: Option<ImageOptions>,
    #[serde(default)]
    pub magick: Option<MagickLimits>,
}

/// The limits of the FFmpeg steps, in seconds (core's FfmpegRunner: remux 5 min, transcode 20 min, thumbnail
/// 2 min; NsfwFrameExtractor: 2 min for all its runs).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeLimits {
    pub remux: u64,
    pub transcode: u64,
    pub thumbnail: u64,
    pub nsfw: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoOptions {
    pub crf: u32,
    pub preset: String,
    pub max_short_side: u32,
    pub remux_max_bitrate: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageOptions {
    pub optimal_width: u32,
    pub max_megapixels: u64,
    pub max_megapixels_jpeg: u64,
    pub magick_max_side: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MagickLimits {
    pub memory_mb: u64,
    pub map_mb: u64,
    pub area_mp: u64,
    pub max_side: u64,
    pub disk_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NsfwOptions {
    pub frames: u32,
    pub interval_seconds: u32,
    pub size: u32,
}

fn kind_of(t: &str) -> Option<&'static str> {
    if t.starts_with("image/") {
        Some("image")
    } else if t.starts_with("video/") {
        Some("video")
    } else {
        None
    }
}

impl CheckRequest {
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.clean.heic_to.as_str(), "image/jpeg" | "image/webp") {
            return Err("clean.heic_to: image/jpeg or image/webp".into());
        }
        if !(1..=100).contains(&self.clean.quality) {
            return Err("clean.quality: 1 to 100".into());
        }
        Ok(())
    }
}

impl ProcessRequest {
    pub fn validate(&self) -> Result<(), String> {
        let t = rules::normalize_type(&self.kind_type);
        match kind_of(&t) {
            Some("video") if self.video.is_none() => Err("video: required for a video".into()),
            Some("image") if self.image.is_none() || self.magick.is_none() => {
                Err("image and magick: required for an image".into())
            }
            None => Err(format!("type {t}: not an image or a video type")),
            _ => Ok(()),
        }?;
        if !(1..=100).contains(&self.webp_quality) || self.thumbnail_width == 0 {
            return Err("webp_quality: 1 to 100; thumbnail_width: above 0".into());
        }
        if self.image.as_ref().is_some_and(|i| i.optimal_width == 0) {
            return Err("image.optimal_width: above 0".into());
        }
        if let Some(n) = &self.nsfw {
            if n.frames == 0 || n.size == 0 || n.interval_seconds == 0 || n.size > 1024 || n.frames > 100 {
                return Err("nsfw: frames 1 to 100, size 1 to 1024, interval_seconds above 0".into());
            }
        }
        for (name, c) in [("crop", self.crop), ("story_crop", self.story_crop)] {
            if c.is_some_and(|c| !c.is_inside_the_video()) {
                return Err(format!("{name}: outside the video"));
            }
        }
        if self.trim.is_some_and(|t| t.end_ms <= t.start_ms) {
            return Err("trim: end_ms must be after start_ms".into());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- answers and outputs

struct Answer {
    body: serde_json::Map<String, Value>,
    steps: Vec<Value>,
    retire: bool,
}

impl Answer {
    fn new() -> Answer {
        Answer { body: serde_json::Map::new(), steps: Vec::new(), retire: false }
    }

    fn set(&mut self, key: &str, value: Value) {
        self.body.insert(key.into(), value);
    }

    fn step<T>(&mut self, name: &str, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let r = f();
        self.steps.push(json!({ "name": name, "ms": t.elapsed().as_millis() as u64 }));
        r
    }

    fn finish(mut self, status: &str, code: &str, reason: Option<&str>, message: Option<String>) -> Value {
        let retryable = status == "retry";
        self.body.insert("status".into(), json!(status));
        self.body.insert("code".into(), json!(code));
        self.body.insert("retryable".into(), json!(retryable));
        self.body.insert("reason".into(), json!(reason));
        self.body.insert("message".into(), json!(message));
        self.body.insert("steps".into(), json!(self.steps));
        if self.retire {
            self.body.insert("retire".into(), json!(true));
        }
        Value::Object(self.body)
    }
}

/// The files of one call: written under a temporary name, renamed when the call succeeds, deleted when it fails.
struct Outputs {
    dir: PathBuf,
    pid: u32,
    files: Vec<(PathBuf, PathBuf)>,
    scratch: Vec<PathBuf>,
}

impl Outputs {
    fn new(dir: &str) -> Outputs {
        Outputs { dir: PathBuf::from(dir), pid: std::process::id(), files: Vec::new(), scratch: Vec::new() }
    }

    /// The temporary path of the output `name`; its real path is `final_path(name)`.
    fn file(&mut self, name: &str) -> String {
        let temp = self.dir.join(format!(".mmp-{}-{name}", self.pid));
        self.files.push((temp.clone(), self.dir.join(name)));
        temp.to_string_lossy().into_owned()
    }

    fn final_path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    /// A scratch file, always deleted at the end.
    fn scratch(&mut self, name: &str) -> String {
        let p = self.dir.join(format!(".mmp-{}-scratch-{name}", self.pid));
        self.scratch.push(p.clone());
        p.to_string_lossy().into_owned()
    }

    fn forget(&mut self, temp: &str) {
        let _ = std::fs::remove_file(temp);
        self.files.retain(|(t, _)| t.to_string_lossy() != temp);
    }

    fn commit(&mut self) -> Result<(), String> {
        for (temp, real) in std::mem::take(&mut self.files) {
            std::fs::rename(&temp, &real).map_err(|e| format!("rename {}: {e}", temp.display()))?;
        }
        Ok(())
    }
}

impl Drop for Outputs {
    fn drop(&mut self) {
        for (temp, _) in &self.files {
            let _ = std::fs::remove_file(temp);
        }
        for p in &self.scratch {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn head(path: &str, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let got = std::fs::File::open(path).and_then(|mut f| std::io::Read::read(&mut f, &mut buf)).unwrap_or(0);
    buf.truncate(got);
    buf
}

fn bytes(path: &str) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

fn animated(t: &str, path: &str) -> bool {
    match t {
        "image/gif" => std::fs::read(path).is_ok_and(|d| rules::gif_frames(&d, 2) > 1),
        "image/webp" => std::fs::read(path).is_ok_and(|d| rules::webp_animated(&d)),
        _ => false,
    }
}

fn too_many_pixels(t: &str, w: i64, h: i64, max_mp: u64, max_mp_jpeg: u64) -> Option<String> {
    let max = if t == "image/jpeg" { max_mp_jpeg } else { max_mp };
    let mp = w * h;
    (mp > max as i64 * 1_000_000).then(|| format!("~{} MP > {max} MP ({w}x{h})", mp / 1_000_000))
}

// ---------------------------------------------------------------- check

pub fn check(r: &CheckRequest) -> Value {
    let mut a = Answer::new();
    let reject = |a: Answer, code: &str, message: String| a.finish("rejected", code, Some(code), Some(message));

    let size = bytes(&r.input).unwrap_or(0);
    if size == 0 {
        return reject(a, "EMPTY_FILE", "the file is empty".into());
    }
    let image_types = rules::parse_allowlist(&r.limits.image_types, "image/");
    let video_types = rules::parse_allowlist(&r.limits.video_types, "video/");
    let sniffed = rules::sniff_type(&head(&r.input, 64));
    let declared = r.declared_type.as_deref().map(rules::normalize_type);
    a.set("type", json!(sniffed));
    a.set("type_mismatch", json!(declared.is_some() && declared.as_deref() != sniffed));
    let kind = match sniffed {
        Some(t) if image_types.iter().any(|x| x == t) => "image",
        Some(t) if video_types.iter().any(|x| x == t) => "video",
        _ => {
            let what = sniffed.unwrap_or("an unknown type");
            return reject(a, "UNSUPPORTED_FILE_TYPE", format!("{what} is not on the allowlists"));
        }
    };
    let t = sniffed.unwrap();
    a.set("kind", json!(kind));
    let video = kind == "video";

    if let Some(overlay) = &r.overlay {
        if !video {
            return reject(a, "OVERLAY_NOT_ALLOWED", "an overlay is only for a video".into());
        }
        let n = bytes(overlay).unwrap_or(0);
        if n == 0 || n > r.limits.max_overlay_bytes || !rules::is_overlay_png(&head(overlay, 24)) {
            return reject(a, "INVALID_OVERLAY", "the overlay is not a 9:16 PNG within the limits".into());
        }
    }
    if let Some(crop) = r.crop {
        if !video {
            return reject(a, "CROP_NOT_ALLOWED", "a crop is only for a video".into());
        }
        if !crop.is_inside_the_video() {
            return reject(a, "INVALID_CROP", "the crop has no size or goes outside the video".into());
        }
    }

    // The probe of a video: the length, the size and the streams (for the clean original).
    let probe = if video { a.step("probe", || ff::probe(&r.input).ok()) } else { None };
    let duration = probe.as_ref().and_then(|p| p["duration_seconds"].as_f64());

    let mut trim = None;
    if let Some(req) = r.trim.filter(|t| t.start_ms.is_some() || t.end_ms.is_some()) {
        if !video {
            return reject(a, "TRIM_NOT_ALLOWED", "a trim is only for a video".into());
        }
        let Some(d) = duration else {
            return reject(a, "INVALID_TRIM", "the length of the video is not known".into());
        };
        let length_ms = rules::millis(d);
        match Trim::within(req.start_ms, req.end_ms, length_ms) {
            None => return reject(a, "INVALID_TRIM", format!("the trim is outside the video ({length_ms} ms)")),
            Some(t) if t.keeps_all_of(length_ms) => {}
            Some(t) => trim = Some(t),
        }
    }
    a.set("trim", json!(trim));

    if size > r.limits.max_file_bytes {
        return reject(a, "FILE_TOO_LARGE", format!("{size} bytes > {}", r.limits.max_file_bytes));
    }
    let mut warnings = Vec::new();
    let kept = trim.map(|t| t.span_seconds()).or(duration);
    if video {
        if let Some(max) = r.limits.max_video_seconds {
            match kept {
                Some(d) if d.floor() as u64 > max => {
                    return reject(a, "VIDEO_TOO_LONG", format!("{} s > {max} s", d.floor() as u64));
                }
                Some(_) => {}
                None => warnings.push("LENGTH_UNKNOWN"),
            }
        }
    }

    let is_animated = !video && animated(t, &r.input);
    a.set("animated", json!(is_animated));
    let mut header = None;
    if !video {
        header = a.step("image_header", || vips::info(&r.input).ok());
        if let (Some(h), false) = (&header, is_animated) {
            let (l, j) = (r.limits.max_megapixels, r.limits.max_megapixels_jpeg);
            if let Some(m) = too_many_pixels(t, h.width as i64, h.height as i64, l, j) {
                return reject(a, "TOO_MANY_PIXELS", m);
            }
        }
    }
    let (width, height) = match (&probe, &header) {
        (Some(p), _) => (p["video"]["display_width"].clone(), p["video"]["display_height"].clone()),
        (_, Some(h)) => {
            let (w, h) = h.display();
            (json!(w), json!(h))
        }
        _ => (Value::Null, Value::Null),
    };
    a.set("width", width);
    a.set("height", height);
    a.set("duration_seconds", json!(duration));
    let cover = r.cover_time_ms.filter(|c| video && *c > 0).map(|c| match kept {
        Some(d) => c.min((d * 1000.0).round() as i64),
        None => c,
    });
    a.set("cover_time_ms", json!(cover));

    // The clean original.
    let mut out = Outputs::new(&r.output_dir);
    let cleaned = a.step("clean_original", || clean_original(t, &r.input, &r.clean, probe.as_ref(), &mut out));
    match cleaned {
        Ok(Some(mut c)) => match out.commit() {
            Ok(()) => {
                let name = c["path"].as_str().unwrap_or_default().to_string();
                c["path"] = json!(out.final_path(&name));
                a.set("clean_original", c);
                a.set("clean_original_code", Value::Null);
            }
            Err(e) => {
                a.set("clean_original", Value::Null);
                a.set("clean_original_code", json!("CLEAN_FAILED"));
                a.set("clean_original_error", json!(e));
            }
        },
        Ok(None) => {
            a.set("clean_original", Value::Null);
            a.set("clean_original_code", json!("CLEAN_NOT_SUPPORTED"));
        }
        Err(e) => {
            a.set("clean_original", Value::Null);
            a.set("clean_original_code", json!("CLEAN_FAILED"));
            a.set("clean_original_error", json!(e));
        }
    }
    a.set("warnings", json!(warnings));
    a.finish("ok", "OK", None, None)
}

/// Writes the clean original into `out`. `path` in the answer is the file name; the caller makes it a path.
fn clean_original(
    t: &str,
    input: &str,
    opts: &CleanOptions,
    probe: Option<&Value>,
    out: &mut Outputs,
) -> Result<Option<Value>, String> {
    let rust_cleaner: Option<fn(&[u8]) -> Result<Vec<u8>, String>> = match t {
        "image/jpeg" => Some(|d| clean::jpeg(d).map(|(b, _)| b)),
        "image/png" => Some(clean::png),
        "image/webp" => Some(clean::webp),
        "image/gif" => Some(clean::gif),
        _ => None,
    };
    if let Some(f) = rust_cleaner {
        let data = std::fs::read(input).map_err(|e| e.to_string())?;
        if data.len() > clean::MAX_BYTES {
            return Err(format!("larger than {} bytes", clean::MAX_BYTES));
        }
        let cleaned = f(&data)?;
        let name = format!("clean.{}", rules::extension(t));
        let temp = out.file(&name);
        std::fs::write(&temp, &cleaned).map_err(|e| e.to_string())?;
        return Ok(Some(json!({
            "path": name, "type": t, "bytes": cleaned.len(), "changed": cleaned != data,
        })));
    }
    if matches!(t, "image/heic" | "image/heif") {
        let to = opts.heic_to.as_str();
        let name = format!("clean.{}", rules::extension(to));
        let temp = out.file(&name);
        let (w, h) = vips::clean_reencode(input, &temp, opts.quality)?;
        return Ok(Some(json!({
            "path": name, "type": to, "bytes": bytes(&temp), "width": w, "height": h, "changed": true,
        })));
    }
    if t.starts_with("video/") {
        let probe = probe.ok_or("the video cannot be probed")?;
        let name = format!("clean.{}", rules::extension(t));
        let temp = out.file(&name);
        if let Err(e) = ff::clean_video(input, &temp, probe) {
            out.forget(&temp);
            return Err(e);
        }
        return Ok(Some(json!({ "path": name, "type": t, "bytes": bytes(&temp), "changed": true })));
    }
    Ok(None)
}

// ---------------------------------------------------------------- process

/// How a step failed: the status, the code and the reason of the answer.
struct Failure {
    status: &'static str,
    code: &'static str,
    reason: &'static str,
    message: String,
}

fn failed(reason: &'static str, message: impl Into<String>) -> Failure {
    Failure { status: "failed", code: "OPTIMIZATION_FAILED", reason, message: message.into() }
}

fn transient(reason: &'static str, message: impl Into<String>) -> Failure {
    Failure { status: "retry", code: "OPTIMIZATION_TRANSIENT_FAILURE", reason, message: message.into() }
}

/// An FFmpeg error: a timeout is transient; anything else is permanent (core: FfmpegTimeoutException is
/// transient, other IOExceptions are not).
fn ffmpeg_failure(reason: &'static str, e: String) -> Failure {
    if e.starts_with(ff::TIMEOUT) { transient("TIMEOUT", e) } else { failed(reason, e) }
}

pub fn process(r: &ProcessRequest, config: &Config) -> Value {
    let mut a = Answer::new();
    let mut out = Outputs::new(&r.output_dir);
    let t = rules::normalize_type(&r.kind_type);
    let result = if t.starts_with("video/") {
        a.set("kind", json!("video"));
        process_video(r, config, &mut a, &mut out)
    } else {
        a.set("kind", json!("image"));
        process_image(r, &t, &mut a, &mut out)
    };
    ff::set_deadline(None);
    let result = result.and_then(|()| out.commit().map_err(|e| failed("OUTPUT_FAILED", e)));
    match result {
        Ok(()) => {
            for key in ["optimal", "thumbnail", "nsfw_frames"] {
                if let Some(name) = a.body.get(key).and_then(|v| v["path"].as_str()).map(str::to_string) {
                    let path = out.final_path(&name);
                    a.body.get_mut(key).unwrap()["path"] = json!(path);
                }
            }
            a.finish("ok", "OPTIMIZATION_SUCCESS", None, None)
        }
        Err(f) => {
            if f.reason == "TIMEOUT" {
                // A stopped FFmpeg run may still have threads: this worker ends after the answer.
                a.retire = true;
            }
            for key in ["optimal", "thumbnail", "nsfw_frames"] {
                a.body.remove(key);
            }
            a.finish(f.status, f.code, Some(f.reason), Some(f.message))
        }
    }
}

fn file_info(path: &str) -> Value {
    json!({ "bytes": bytes(path) })
}

fn process_video(r: &ProcessRequest, config: &Config, a: &mut Answer, out: &mut Outputs) -> Result<(), Failure> {
    let v = r.video.as_ref().unwrap();
    let probe = a.step("probe", || ff::probe(&r.input)).map_err(|e| transient("PROBE_FAILED", e))?;
    if probe["video"].is_null() {
        return Err(failed("NO_VIDEO_TRACK", "the file has no video stream"));
    }
    let audio = rules::first_decodable_audio(&probe).and_then(|s| s["index"].as_u64()).map(|i| i as u32);
    let optimal = out.file("optimal.mp4");

    let encode = |include_audio: bool| ff::Encode {
        crf: v.crf,
        preset: &v.preset,
        include_audio,
        audio_stream: audio,
        max_short_side: v.max_short_side,
        threads: config.worker_threads,
        trim: r.trim,
    };
    // core's transcodeWithAudioFallback: without sound only when the audio stream does not decode.
    let transcode = |a: &mut Answer, run: &dyn Fn(bool) -> Result<Value, String>| -> Result<&'static str, Failure> {
        ff::set_deadline(Some(r.time_limits.transcode));
        let first = a.step("transcode", || run(audio.is_some()));
        match first {
            Ok(_) => Ok(if audio.is_some() { "kept" } else { "none" }),
            Err(e) if e.starts_with(ff::TIMEOUT) || audio.is_none() => Err(ffmpeg_failure("FFMPEG_FAILED", e)),
            Err(e) => {
                let stream = format!("0:{}", audio.unwrap());
                ff::set_deadline(Some(r.time_limits.transcode));
                let decodes = a.step("decodes", || ff::decodes(&r.input, &stream));
                if decodes.is_ok_and(|d| d["decodes"] == json!(true)) {
                    return Err(ffmpeg_failure("FFMPEG_FAILED", e));
                }
                ff::set_deadline(Some(r.time_limits.transcode));
                a.step("transcode_no_audio", || run(false)).map_err(|e| ffmpeg_failure("FFMPEG_FAILED", e))?;
                Ok("dropped")
            }
        }
    };

    let (path, reason, sound);
    if r.overlay.is_some() || r.story_crop.is_some() {
        reason = if r.overlay.is_some() { "story_overlay" } else { "story_crop" }.to_string();
        let run = |with_audio: bool| ff::story_mp4(&r.input, r.overlay.as_deref(), r.story_crop, &optimal, &encode(with_audio));
        sound = transcode(a, &run)?;
        path = VideoPath::Transcode;
    } else if r.crop.is_some() || r.trim.is_some() {
        reason = if r.crop.is_some() { "post_crop" } else { "trim" }.to_string();
        let run = |with_audio: bool| ff::transcode_mp4(&r.input, &optimal, &encode(with_audio), r.crop);
        sound = transcode(a, &run)?;
        path = VideoPath::Transcode;
    } else {
        let (decision, why) = rules::remux_decision(&probe, v.max_short_side, v.remux_max_bitrate);
        let mut done = None;
        if decision != VideoPath::Transcode {
            ff::set_deadline(Some(r.time_limits.remux));
            let reencode = decision == VideoPath::RemuxReencodeAudio;
            let channels = rules::first_decodable_audio(&probe).and_then(|s| s["channels"].as_u64()).map(|c| c as u32);
            match a.step("remux", || ff::remux_mp4(&r.input, &optimal, audio, reencode, channels)) {
                Ok(_) => done = Some((decision, why.clone(), if audio.is_some() { "kept" } else { "none" })),
                Err(e) => a.set("remux_error", json!(e)),
            }
        }
        match done {
            Some((p, w, s)) => (path, reason, sound) = (p, w, s),
            None => {
                let w = if decision == VideoPath::Transcode { why } else { "remux_failed".into() };
                let run = |with_audio: bool| ff::transcode_mp4(&r.input, &optimal, &encode(with_audio), None);
                sound = transcode(a, &run)?;
                (path, reason) = (VideoPath::Transcode, w);
            }
        }
    }
    a.set("path", json!(path));
    a.set("path_reason", json!(reason));
    a.set("audio", json!(sound));

    // The size of the served video: a remux keeps the input's frames (core uses the input probe).
    let out_probe = ff::probe(&optimal).ok();
    let (w, h) = if path == VideoPath::Transcode {
        let ov = out_probe.as_ref().map(|p| p["video"].clone()).unwrap_or(Value::Null);
        (ov["display_width"].clone(), ov["display_height"].clone())
    } else {
        (probe["video"]["display_width"].clone(), probe["video"]["display_height"].clone())
    };
    let mut info = file_info(&optimal);
    info["path"] = json!("optimal.mp4");
    info["type"] = json!("video/mp4");
    info["width"] = w;
    info["height"] = h;
    info["duration_seconds"] = out_probe.as_ref().map(|p| p["duration_seconds"].clone()).unwrap_or(Value::Null);
    a.set("optimal", info);

    // core: the thumbnail is cut from the served MP4.
    let (thumb_width, quality) = (r.thumbnail_width, r.webp_quality);
    let png = out.scratch("thumbnail.png");
    let thumb = out.file("thumbnail.webp");
    ff::set_deadline(Some(r.time_limits.thumbnail));
    let frame = a
        .step("thumbnail", || {
            let f = ff::video_thumbnail(&optimal, &png, r.cover_time_ms, thumb_width)?;
            ff::image_webp(&png, &thumb, quality)?;
            Ok::<_, String>(f)
        })
        .map_err(|e| if e.starts_with(ff::TIMEOUT) { transient("TIMEOUT", e) } else { failed("THUMBNAIL_FAILED", e) })?;
    let mut t = file_info(&thumb);
    t["path"] = json!("thumbnail.webp");
    t["type"] = json!("image/webp");
    if let Ok(h) = vips::info(&thumb) {
        t["width"] = json!(h.width);
        t["height"] = json!(h.height);
    }
    t["frame"] = frame["frame"].clone();
    a.set("thumbnail", t);

    if let Some(n) = &r.nsfw {
        let duration = out_probe.as_ref().and_then(|p| p["duration_seconds"].as_f64());
        let rgb = out.file("nsfw.rgb");
        ff::set_deadline(Some(r.time_limits.nsfw));
        let got = a.step("nsfw", || nsfw_video(&optimal, duration, &thumb, n, &rgb, out));
        nsfw_answer(a, got, n, &rgb, out);
    }
    Ok(())
}

// ---------------------------------------------------------------- NSFW frames (core's NsfwFrameExtractor)

fn nsfw_resize(n: &NsfwOptions) -> String {
    format!("scale={0}:{0}:flags=bilinear", n.size)
}

fn frame_bytes(n: &NsfwOptions) -> u64 {
    n.size as u64 * n.size as u64 * 3
}

/// One decode into a scratch file, appended to `rgb`. The frames that it gave.
fn nsfw_decode(input: &str, seek: Option<f64>, filter: &str, max: u32, n: &NsfwOptions, rgb: &str, out: &mut Outputs) -> Result<u64, String> {
    let part = out.scratch("nsfw-part.rgb");
    let _ = std::fs::remove_file(&part);
    let written = ff::raw_frames(input, seek, filter, max, &part)?;
    if written < frame_bytes(n) {
        return Ok(0);
    }
    let data = std::fs::read(&part).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(rgb).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut f, &data).map_err(|e| e.to_string())?;
    Ok(written / frame_bytes(n))
}

/// core's sample: one frame from the middle of each of `frames` equal slots (an input seek each); one each
/// interval from the start when the length is not known, or when the first slot gives nothing.
fn nsfw_sample(video: &str, duration: Option<f64>, n: &NsfwOptions, rgb: &str, out: &mut Outputs) -> Result<u64, String> {
    let resize = nsfw_resize(n);
    let from_start = |out: &mut Outputs| {
        let _ = std::fs::remove_file(rgb);
        let f = format!(
            "select='isnan(prev_selected_t)+gte(t-prev_selected_t\\,{})',setpts=N/FRAME_RATE/TB,{resize}",
            n.interval_seconds
        );
        nsfw_decode(video, None, &f, n.frames, n, rgb, out)
    };
    let Some(d) = duration.filter(|d| d.is_finite() && *d > 0.0) else { return from_start(out) };
    let mut total = 0;
    for slot in 0..n.frames {
        let seek = (slot as f64 + 0.5) * d / n.frames as f64;
        let got = nsfw_decode(video, Some((seek * 1000.0).round() / 1000.0), &resize, 1, n, rgb, out)?;
        if slot == 0 && got == 0 {
            return from_start(out);
        }
        total += got;
    }
    Ok(total)
}

fn nsfw_video(video: &str, duration: Option<f64>, thumb: &str, n: &NsfwOptions, rgb: &str, out: &mut Outputs) -> Result<u64, String> {
    let sampled = nsfw_sample(video, duration, n, rgb, out)?;
    if sampled == 0 {
        // core: the cover never stands in for a video that cannot be decoded.
        return Ok(0);
    }
    Ok(sampled + nsfw_decode(thumb, None, &nsfw_resize(n), 1, n, rgb, out)?)
}

fn nsfw_answer(a: &mut Answer, got: Result<u64, String>, n: &NsfwOptions, rgb: &str, out: &mut Outputs) {
    match got {
        Ok(count) if count > 0 => {
            a.set(
                "nsfw_frames",
                json!({ "path": "nsfw.rgb", "count": count, "width": n.size, "height": n.size, "format": "rgb24" }),
            );
            a.set("nsfw_error", Value::Null);
        }
        other => {
            out.forget(rgb);
            a.set("nsfw_frames", Value::Null);
            a.set("nsfw_error", json!(other.err().unwrap_or_else(|| "no frame could be decoded".into())));
        }
    }
}

// ---------------------------------------------------------------- images

fn process_image(r: &ProcessRequest, t: &str, a: &mut Answer, out: &mut Outputs) -> Result<(), Failure> {
    let o = r.image.as_ref().unwrap();
    let alpha_capable = matches!(t, "image/png" | "image/webp");

    if animated(t, &r.input) {
        return process_animated(r, a, out);
    }

    // The megapixel guard (header only, no decode). When libvips cannot read the header, ImageMagick's limits are
    // the backstop.
    let source = a.step("image_header", || vips::info(&r.input).ok());
    if let Some(s) = &source {
        if let Some(m) = too_many_pixels(t, s.width as i64, s.height as i64, o.max_megapixels, o.max_megapixels_jpeg) {
            return Err(failed("TOO_MANY_PIXELS", m));
        }
    }
    let wide = source.as_ref().and_then(|s| s.icc.as_deref()).is_some_and(rules::icc_wider_than_srgb);
    let gamut = if wide { "p3" } else { "srgb" };
    let width = o.optimal_width as i32;

    // The master: libvips; if it cannot, ImageMagick (to PNG, sRGB, upright), then libvips.
    let mut decoder = "vips";
    let mut master = match &source {
        Some(s) => a.step("image_master", || vips::master(&r.input, width, s.is_eight_bit_srgb(), gamut)).ok(),
        None => None,
    };
    if master.is_none() {
        decoder = "magick";
        let m = r.magick.as_ref().unwrap();
        let png = out.scratch("normalized.png");
        let normalized = a.step("magick", || {
            magick::set_limits(m.memory_mb << 20, m.map_mb << 20, m.area_mp * 1_000_000, m.max_side, m.disk_mb << 20);
            magick::normalize(&r.input, &png, o.magick_max_side as usize, None)
        });
        if let Err(e) = normalized {
            return Err(failed("DECODE_FAILED", format!("libvips and ImageMagick cannot decode the image: {e}")));
        }
        master = Some(
            a.step("image_master", || vips::master(&png, width, false, "srgb"))
                .map_err(|e| failed("DECODE_FAILED", format!("the ImageMagick output: {e}")))?,
        );
    }
    let mut master = master.unwrap();
    let mh = master.info();

    // core: lossless only for a PNG or WebP whose alpha is really used; else lossy, and the alpha is put on white.
    let alpha_source = source.as_ref().unwrap_or(&mh);
    let mut real_alpha = false;
    if alpha_capable && alpha_source.has_alpha_band() && mh.has_alpha_band() {
        let min = a.step("alpha_min", || vips::band_min(&master, mh.bands - 1)).map_err(|e| failed("DECODE_FAILED", e))?;
        real_alpha = min < mh.opaque_value();
    }
    let lossless = alpha_capable && real_alpha;
    if !lossless && mh.has_alpha_band() {
        master = a.step("flatten", || vips::flatten_on_white(master)).map_err(|e| failed("DECODE_FAILED", e))?;
    }
    let p3_master = wide && decoder == "vips";
    let options = |keep: &str| {
        if lossless { format!("lossless,keep={keep}") } else { format!("Q={},keep={keep}", r.webp_quality) }
    };

    let master_width = master.info().width;
    let thumb = out.file("thumbnail.webp");
    let (tw, th) = a
        .step("thumbnail", || vips::encode(&master, &thumb, (r.thumbnail_width as i32).min(master_width), &options("none"), p3_master))
        .map_err(|e| failed("THUMBNAIL_FAILED", e))?;
    let optimal = out.file("optimal.webp");
    let keep = if p3_master { "icc" } else { "none" };
    let (ow, oh) = a
        .step("optimal", || vips::encode(&master, &optimal, (o.optimal_width as i32).min(master_width), &options(keep), false))
        .map_err(|e| failed("ENCODE_FAILED", e))?;

    let mut oi = file_info(&optimal);
    oi["path"] = json!("optimal.webp");
    oi["type"] = json!("image/webp");
    oi["width"] = json!(ow);
    oi["height"] = json!(oh);
    a.set("optimal", oi);
    let mut ti = file_info(&thumb);
    ti["path"] = json!("thumbnail.webp");
    ti["type"] = json!("image/webp");
    ti["width"] = json!(tw);
    ti["height"] = json!(th);
    a.set("thumbnail", ti);
    a.set("path", json!("still"));
    a.set("encoding", json!(if lossless { "lossless" } else { "lossy" }));
    a.set("gamut", json!(if p3_master { "display-p3" } else { "srgb" }));
    a.set("decoder", json!(decoder));

    if let Some(n) = &r.nsfw {
        // core: a photo is scored on its thumbnail.
        let rgb = out.file("nsfw.rgb");
        ff::set_deadline(Some(r.time_limits.nsfw));
        let got = a.step("nsfw", || nsfw_decode(&thumb, None, &nsfw_resize(n), 1, n, &rgb, out));
        nsfw_answer(a, got, n, &rgb, out);
    }
    Ok(())
}

/// core's optimizeAnimatedImage: an animated WebP with FFmpeg (core's `-vf scale=W:-1 -an -vsync 0 -c:v libwebp
/// -loop 0 -q:v Q -compression_level 6`), and a thumbnail from the first frame. Changed from core: the width is never
/// larger than the source (core makes small GIFs larger), and the thumbnail is `thumbnail_width` wide (core keeps
/// the first frame at full size).
fn process_animated(r: &ProcessRequest, a: &mut Answer, out: &mut Outputs) -> Result<(), Failure> {
    let o = r.image.as_ref().unwrap();
    if rules::normalize_type(&r.kind_type) == "image/webp" {
        return process_animated_webp(r, a, out);
    }
    let probe = ff::probe(&r.input).map_err(|e| failed("DECODE_FAILED", e))?;
    let source_width = probe["video"]["width"].as_u64().unwrap_or(0) as u32;
    let width = if source_width > 0 { o.optimal_width.min(source_width) } else { o.optimal_width };
    let optimal = out.file("optimal.webp");
    ff::set_deadline(Some(r.time_limits.remux));
    a.step("animated_webp", || ff::animated_webp(&r.input, &optimal, width, r.webp_quality))
        .map_err(|e| ffmpeg_failure("FFMPEG_FAILED", e))?;
    let first = out.scratch("first.png");
    ff::set_deadline(Some(r.time_limits.thumbnail));
    a.step("first_frame", || ff::first_frame(&r.input, &first)).map_err(|e| ffmpeg_failure("THUMBNAIL_FAILED", e))?;
    let thumb = out.file("thumbnail.webp");
    let master = vips::master(&first, r.thumbnail_width as i32, false, "srgb").map_err(|e| failed("THUMBNAIL_FAILED", e))?;
    let (tw, th) = vips::encode(&master, &thumb, r.thumbnail_width as i32, &format!("Q={},keep=none", r.webp_quality), false)
        .map_err(|e| failed("THUMBNAIL_FAILED", e))?;

    let mut oi = file_info(&optimal);
    oi["path"] = json!("optimal.webp");
    oi["type"] = json!("image/webp");
    // core stores no size for an animated optimal.
    oi["width"] = Value::Null;
    oi["height"] = Value::Null;
    a.set("optimal", oi);
    let mut ti = file_info(&thumb);
    ti["path"] = json!("thumbnail.webp");
    ti["type"] = json!("image/webp");
    ti["width"] = json!(tw);
    ti["height"] = json!(th);
    a.set("thumbnail", ti);
    a.set("path", json!("animated"));

    if let Some(n) = &r.nsfw {
        // core: an animated GIF is sampled from its original, `frames` frames over its length in one decode.
        let rgb = out.file("nsfw.rgb");
        ff::set_deadline(Some(r.time_limits.nsfw));
        let duration = probe["duration_seconds"].as_f64().filter(|d| d.is_finite() && *d > 0.0);
        let got = a.step("nsfw", || match duration {
            Some(d) => {
                let f = format!("fps={}/{d:.3},{}", n.frames, nsfw_resize(n));
                nsfw_decode(&r.input, None, &f, n.frames, n, &rgb, out)
            }
            None => nsfw_sample(&r.input, None, n, &rgb, out),
        });
        nsfw_answer(a, got, n, &rgb, out);
    }
    Ok(())
}

/// An animated WebP, with libvips (FFmpeg cannot decode one). ffprobe gives `nb_frames=N/A` for it, so core's
/// check does not see the animation; this keeps the animation.
fn process_animated_webp(r: &ProcessRequest, a: &mut Answer, out: &mut Outputs) -> Result<(), Failure> {
    let o = r.image.as_ref().unwrap();
    // libvips decodes every frame into one tall image: the caller's megapixel limit covers all the frames.
    let frames = std::fs::read(&r.input).map(|d| rules::webp_frames(&d, usize::MAX)).unwrap_or(0) as i64;
    let s = vips::info(&r.input).map_err(|e| failed("DECODE_FAILED", e))?;
    if let Some(m) = too_many_pixels("image/webp", s.width as i64, s.height as i64 * frames.max(1), o.max_megapixels, o.max_megapixels_jpeg) {
        return Err(failed("TOO_MANY_PIXELS", format!("{frames} frames: {m}")));
    }
    let optimal = out.file("optimal.webp");
    let save = format!("Q={},keep=none", r.webp_quality);
    let (ow, oh) = a
        .step("animated_webp", || vips::animated_webp(&r.input, &optimal, o.optimal_width as i32, &save))
        .map_err(|e| failed("DECODE_FAILED", e))?;
    let thumb = out.file("thumbnail.webp");
    let (tw, th) = a
        .step("thumbnail", || {
            let first = vips::master(&r.input, r.thumbnail_width as i32, false, "srgb")?;
            vips::encode(&first, &thumb, r.thumbnail_width as i32, &save, false)
        })
        .map_err(|e| failed("THUMBNAIL_FAILED", e))?;
    let mut oi = file_info(&optimal);
    oi["path"] = json!("optimal.webp");
    oi["type"] = json!("image/webp");
    oi["width"] = json!(ow);
    oi["height"] = json!(oh);
    a.set("optimal", oi);
    let mut ti = file_info(&thumb);
    ti["path"] = json!("thumbnail.webp");
    ti["type"] = json!("image/webp");
    ti["width"] = json!(tw);
    ti["height"] = json!(th);
    a.set("thumbnail", ti);
    a.set("path", json!("animated"));
    if let Some(n) = &r.nsfw {
        // FFmpeg cannot decode the animation: the thumbnail, as for a photo.
        let rgb = out.file("nsfw.rgb");
        ff::set_deadline(Some(r.time_limits.nsfw));
        let got = a.step("nsfw", || nsfw_decode(&thumb, None, &nsfw_resize(n), 1, n, &rgb, out));
        nsfw_answer(a, got, n, &rgb, out);
    }
    Ok(())
}

/// Deletes the temporary files of a worker that died during a media call (the server calls it).
pub fn remove_temp_files(dir: &Path, pid: u32) {
    let prefix = format!(".mmp-{pid}-");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}
