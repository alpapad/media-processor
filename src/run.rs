//! `POST /v1/media/run` (docs/media-api.md): one call for one uploaded file. Every rule comes from the request:
//! the plans (which types, which limits), the checks of the edits, and a recipe for each output, with conditions
//! where a choice depends on the file. This module knows how to do the work, never what the caller wants.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::rules::{self, Crop, Trim};
use crate::{clean, ff, magick, net, vips};

fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

fn input_name() -> String {
    "input".into()
}

// ---------------------------------------------------------------- request

/// A source or a destination: a URL (with the headers to send) or a path inside MMP_ROOT.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl Location {
    fn validate(&self, what: &str) -> Result<(), String> {
        match (&self.url, &self.path) {
            (Some(u), None) if u.starts_with("https://") || u.starts_with("http://") => Ok(()),
            (Some(_), None) => Err(format!("{what}.url: http or https")),
            (None, Some(_)) if self.headers.is_empty() => Ok(()),
            (None, Some(_)) => Err(format!("{what}.headers: only with a url")),
            _ => Err(format!("{what}: one of url or path")),
        }
    }

    fn headers(&self) -> Vec<(String, String)> {
        self.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    pub input: Location,
    pub max_input_bytes: u64,
    pub time_limit_seconds: u64,
    #[serde(default)]
    pub edits: Edits,
    pub plans: Vec<Plan>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edits {
    #[serde(default)]
    pub trim: Option<TrimEdit>,
    #[serde(default)]
    pub crop: Option<CropEdit>,
    #[serde(default)]
    pub overlay: Option<OverlayEdit>,
    #[serde(default)]
    pub cover_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrimEdit {
    #[serde(default)]
    pub start_ms: Option<i64>,
    #[serde(default)]
    pub end_ms: Option<i64>,
    pub end_tolerance_ms: i64,
    pub min_span_ms: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CropEdit {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
    pub min_side: f64,
    pub edge_tolerance: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayEdit {
    pub source: Location,
    pub max_bytes: u64,
    pub max_side: u32,
    pub aspect: [f64; 2],
    pub aspect_tolerance: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub name: String,
    pub when: When,
    pub limits: Limits,
    pub allow_edits: Vec<String>,
    /// Parsed by `parse_output` (an op or a `choose` list, with the common fields).
    pub outputs: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct When {
    pub types: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    pub animated: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_bytes: u64,
    #[serde(deserialize_with = "nullable")]
    pub max_duration_ms: Option<u64>,
    pub duration_unknown: String,
    #[serde(deserialize_with = "nullable")]
    pub max_pixels: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    pub max_animation_pixels: Option<u64>,
    /// The short side of the displayed picture (after rotation), for any media whose size is known.
    #[serde(deserialize_with = "nullable")]
    pub max_short_side: Option<u64>,
}

struct OutputSpec {
    name: String,
    to: Option<Location>,
    required: bool,
    time_limit: u64,
    items: Vec<Item>,
}

struct Item {
    cond: Option<Cond>,
    time_limit: Option<u64>,
    op: Op,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MasterSpec {
    pub width: u32,
    pub colour: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MagickFallback {
    pub memory_mb: u64,
    pub map_mb: u64,
    pub area_mp: u64,
    pub max_side: u64,
    pub disk_mb: u64,
    pub max_output_side: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fallback {
    pub magick: MagickFallback,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Op {
    StripMetadata {
        #[serde(default = "input_name")]
        from: String,
    },
    Image {
        #[serde(default = "input_name")]
        from: String,
        #[serde(deserialize_with = "nullable")]
        width: Option<u32>,
        #[serde(deserialize_with = "nullable")]
        master: Option<MasterSpec>,
        colour: String,
        format: String,
        quality: u32,
        lossless: bool,
        alpha: String,
        background: [u8; 3],
        keep_icc: bool,
        #[serde(deserialize_with = "nullable")]
        fallback_decoder: Option<Fallback>,
    },
    AnimatedWebp {
        #[serde(default = "input_name")]
        from: String,
        width: u32,
        quality: u32,
        upscale: bool,
    },
    Remux {
        #[serde(default = "input_name")]
        from: String,
        audio: String,
        audio_max_channels: u32,
    },
    Transcode {
        #[serde(default = "input_name")]
        from: String,
        codec: String,
        crf: u32,
        preset: String,
        max_short_side: u32,
        #[serde(deserialize_with = "nullable")]
        canvas: Option<Canvas>,
        use_trim: bool,
        use_crop: bool,
        use_overlay: bool,
        audio: String,
        audio_undecodable: String,
    },
    Frame {
        #[serde(default = "input_name")]
        from: String,
        at: String,
        width: u32,
        /// A video frame narrower than `width` is scaled up to it (core's thumbnail). Pictures never are.
        upscale: bool,
        format: String,
        #[serde(deserialize_with = "nullable")]
        quality: Option<u32>,
    },
    SampleFrames {
        #[serde(default = "input_name")]
        from: String,
        size: u32,
        method: String,
        count: u32,
        interval_seconds: f64,
        append: Vec<String>,
        append_only_if_sampled: bool,
    },
}

impl Op {
    fn name(&self) -> &'static str {
        match self {
            Op::StripMetadata { .. } => "strip_metadata",
            Op::Image { .. } => "image",
            Op::AnimatedWebp { .. } => "animated_webp",
            Op::Remux { .. } => "remux",
            Op::Transcode { .. } => "transcode",
            Op::Frame { .. } => "frame",
            Op::SampleFrames { .. } => "sample_frames",
        }
    }

    fn from(&self) -> &str {
        match self {
            Op::StripMetadata { from }
            | Op::Image { from, .. }
            | Op::AnimatedWebp { from, .. }
            | Op::Remux { from, .. }
            | Op::Transcode { from, .. }
            | Op::Frame { from, .. }
            | Op::SampleFrames { from, .. } => from,
        }
    }

    fn validate(&self) -> Result<(), String> {
        let q = |q: u32| (1..=100).contains(&q);
        let one_of = |v: &str, all: &[&str], what: &str| {
            if all.contains(&v) { Ok(()) } else { Err(format!("{what}: one of {}", all.join(", "))) }
        };
        match self {
            Op::StripMetadata { .. } => Ok(()),
            Op::Image { width, master, colour, format, quality, alpha, .. } => {
                one_of(colour, &["srgb", "master", "keep"], "colour")?;
                one_of(format, &["webp", "jpeg"], "format")?;
                one_of(alpha, &["keep", "flatten"], "alpha")?;
                if !q(*quality) || width == &Some(0) {
                    return Err("quality: 1 to 100; width: above 0 or null".into());
                }
                if let Some(m) = master {
                    one_of(&m.colour, &["srgb", "wide"], "master.colour")?;
                    if m.width == 0 {
                        return Err("master.width: above 0".into());
                    }
                }
                if colour == "keep" && (width.is_some() || master.is_some()) {
                    return Err("colour keep: only with width null and master null".into());
                }
                if colour == "master" && master.is_none() {
                    return Err("colour master: needs a master".into());
                }
                Ok(())
            }
            Op::AnimatedWebp { width, quality, .. } => {
                if *width == 0 || !q(*quality) { Err("width: above 0; quality: 1 to 100".into()) } else { Ok(()) }
            }
            Op::Remux { audio, audio_max_channels, .. } => {
                one_of(audio, &["copy", "aac"], "audio")?;
                if *audio_max_channels == 0 { Err("audio_max_channels: above 0".into()) } else { Ok(()) }
            }
            Op::Transcode { codec, crf, canvas, use_overlay, audio, audio_undecodable, preset, .. } => {
                one_of(codec, &["h264"], "codec")?;
                one_of(audio, &["aac", "none"], "audio")?;
                one_of(audio_undecodable, &["drop", "fail"], "audio_undecodable")?;
                if *crf > 51 || preset.is_empty() {
                    return Err("crf: 0 to 51; preset: an x264 preset".into());
                }
                if canvas.is_some_and(|c| c.width < 2 || c.height < 2) {
                    return Err("canvas: at least 2 x 2".into());
                }
                if *use_overlay && canvas.is_none() {
                    return Err("use_overlay: needs a canvas".into());
                }
                Ok(())
            }
            Op::Frame { at, width, format, quality, .. } => {
                one_of(at, &["cover", "first"], "at")?;
                one_of(format, &["webp", "jpeg", "png"], "format")?;
                if *width == 0 || (format != "png" && !quality.is_some_and(q)) {
                    return Err("width: above 0; quality: 1 to 100 (webp, jpeg)".into());
                }
                Ok(())
            }
            Op::SampleFrames { size, method, count, interval_seconds, .. } => {
                one_of(method, &["slots", "spread", "single"], "method")?;
                if *size == 0 || *size > 4096 || *count == 0 || *count > 1000 || !(*interval_seconds > 0.0) {
                    return Err("size: 1 to 4096; count: 1 to 1000; interval_seconds: above 0".into());
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioCond {
    #[serde(default)]
    codec_in: Option<Vec<String>>,
    #[serde(default)]
    profile_in: Option<Vec<String>>,
    #[serde(default)]
    max_channels: Option<i64>,
    #[serde(default)]
    or_none: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cond {
    #[serde(default)]
    edited: Option<bool>,
    #[serde(default)]
    trimmed: Option<bool>,
    #[serde(default)]
    cropped: Option<bool>,
    #[serde(default)]
    overlay: Option<bool>,
    #[serde(default)]
    container_in: Option<Vec<String>>,
    #[serde(default)]
    video_codec_in: Option<Vec<String>>,
    #[serde(default)]
    video_profile_in: Option<Vec<String>>,
    #[serde(default)]
    pix_fmt_in: Option<Vec<String>>,
    #[serde(default)]
    max_video_level: Option<i64>,
    #[serde(default)]
    transfer_in: Option<Vec<String>>,
    #[serde(default)]
    primaries_in: Option<Vec<String>>,
    #[serde(default)]
    matrix_in: Option<Vec<String>>,
    #[serde(default)]
    max_short_side: Option<i64>,
    #[serde(default)]
    max_fps: Option<f64>,
    #[serde(default)]
    max_bitrate: Option<u64>,
    #[serde(default)]
    audio: Option<AudioCond>,
    #[serde(default)]
    alpha_used: Option<bool>,
    #[serde(default)]
    wide_gamut: Option<bool>,
}

const COMMON: [&str; 4] = ["name", "to", "required", "time_limit_seconds"];

fn parse_item(mut v: Value, what: &str) -> Result<Item, String> {
    let obj = v.as_object_mut().ok_or(format!("{what}: an object"))?;
    let cond = match obj.remove("if") {
        Some(c) => Some(serde_json::from_value::<Cond>(c).map_err(|e| format!("{what}.if: {e}"))?),
        None => None,
    };
    let time_limit = match obj.remove("time_limit_seconds") {
        Some(t) => Some(t.as_u64().filter(|t| *t > 0).ok_or(format!("{what}.time_limit_seconds: above 0"))?),
        None => None,
    };
    let op = serde_json::from_value::<Op>(v).map_err(|e| format!("{what}: {e}"))?;
    op.validate().map_err(|e| format!("{what}: {e}"))?;
    Ok(Item { cond, time_limit, op })
}

fn parse_output(v: &Value, i: usize) -> Result<OutputSpec, String> {
    let obj = v.as_object().ok_or(format!("outputs[{i}]: an object"))?;
    let name = obj.get("name").and_then(Value::as_str).ok_or(format!("outputs[{i}].name: required"))?.to_string();
    let what = format!("output {name}");
    if name.is_empty() || name == "input" || name.starts_with('.') || name.contains('/') {
        return Err(format!("{what}: a name, not input"));
    }
    let to = match obj.get("to") {
        None => return Err(format!("{what}.to: required (may be null)")),
        Some(Value::Null) => None,
        Some(t) => Some(serde_json::from_value::<Location>(t.clone()).map_err(|e| format!("{what}.to: {e}"))?),
    };
    if let Some(t) = &to {
        t.validate(&format!("{what}.to"))?;
    }
    let required = obj.get("required").and_then(Value::as_bool).ok_or(format!("{what}.required: true or false"))?;
    let time_limit = obj
        .get("time_limit_seconds")
        .and_then(Value::as_u64)
        .filter(|t| *t > 0)
        .ok_or(format!("{what}.time_limit_seconds: above 0"))?;
    let items = if let Some(choose) = obj.get("choose") {
        if obj.keys().any(|k| !COMMON.contains(&k.as_str()) && k != "choose") {
            return Err(format!("{what}: choose, or one op, not both"));
        }
        let list = choose.as_array().filter(|l| !l.is_empty()).ok_or(format!("{what}.choose: a list"))?;
        list.iter().enumerate().map(|(j, it)| parse_item(it.clone(), &format!("{what}.choose[{j}]"))).collect::<Result<Vec<_>, _>>()?
    } else {
        let mut rest = obj.clone();
        for k in COMMON {
            rest.remove(k);
        }
        if rest.contains_key("if") {
            return Err(format!("{what}: if only inside choose"));
        }
        vec![parse_item(Value::Object(rest), &what)?]
    };
    Ok(OutputSpec { name, to, required, time_limit, items })
}

fn parse_outputs(plan: &Plan) -> Result<Vec<OutputSpec>, String> {
    let outputs = plan.outputs.iter().enumerate().map(|(i, v)| parse_output(v, i)).collect::<Result<Vec<_>, _>>()?;
    let mut seen: Vec<&str> = Vec::new();
    for o in &outputs {
        if seen.contains(&o.name.as_str()) {
            return Err(format!("output {}: the name is used twice", o.name));
        }
        for it in &o.items {
            let from = it.op.from();
            if from != "input" && !seen.contains(&from) {
                return Err(format!("output {}: from {from}: not an earlier output", o.name));
            }
            if let Op::SampleFrames { append, .. } = &it.op {
                if let Some(a) = append.iter().find(|a| !seen.contains(&a.as_str())) {
                    return Err(format!("output {}: append {a}: not an earlier output", o.name));
                }
            }
        }
        seen.push(&o.name);
    }
    Ok(outputs)
}

impl RunRequest {
    pub fn validate(&self) -> Result<(), String> {
        self.input.validate("input")?;
        if self.max_input_bytes == 0 {
            return Err("max_input_bytes: above 0".into());
        }
        if self.plans.is_empty() {
            return Err("plans: at least one".into());
        }
        if let Some(t) = &self.edits.trim {
            if t.end_tolerance_ms < 0 || t.min_span_ms < 0 {
                return Err("edits.trim: end_tolerance_ms and min_span_ms at least 0".into());
            }
        }
        if let Some(c) = &self.edits.crop {
            if !(c.min_side >= 0.0 && c.edge_tolerance >= 0.0) {
                return Err("edits.crop: min_side and edge_tolerance at least 0".into());
            }
        }
        if let Some(o) = &self.edits.overlay {
            o.source.validate("edits.overlay.source")?;
            if !(o.aspect[0] > 0.0 && o.aspect[1] > 0.0 && o.aspect_tolerance >= 0.0) || o.max_side == 0 {
                return Err("edits.overlay: aspect above 0, aspect_tolerance at least 0, max_side above 0".into());
            }
        }
        for p in &self.plans {
            let what = format!("plan {}", p.name);
            if p.when.types.is_empty() {
                return Err(format!("{what}.when.types: at least one"));
            }
            if !matches!(p.limits.duration_unknown.as_str(), "pass" | "reject") {
                return Err(format!("{what}.limits.duration_unknown: pass or reject"));
            }
            if let Some(e) = p.allow_edits.iter().find(|e| !matches!(e.as_str(), "trim" | "crop" | "overlay" | "cover")) {
                return Err(format!("{what}.allow_edits: {e}: trim, crop, overlay or cover"));
            }
            if p.outputs.is_empty() {
                return Err(format!("{what}.outputs: at least one"));
            }
            parse_outputs(p).map_err(|e| format!("{what}: {e}"))?;
        }
        Ok(())
    }

    /// The paths of the request made canonical and checked against MMP_ROOT (the server calls it).
    pub fn check_paths(&mut self, config: &Config) -> Result<(), String> {
        if let Some(p) = self.input.path.as_mut() {
            *p = crate::job::check_input(p, config)?;
        }
        if let Some(p) = self.edits.overlay.as_mut().and_then(|o| o.source.path.as_mut()) {
            *p = crate::job::check_input(p, config)?;
        }
        for plan in &mut self.plans {
            for o in &mut plan.outputs {
                if let Some(p) = o.get_mut("to").and_then(|t| t.get_mut("path")) {
                    let s = p.as_str().ok_or("to.path: a string")?;
                    *p = json!(crate::job::check_output(s, config)?);
                }
            }
        }
        Ok(())
    }

    /// The files that a worker which died during this call may have left (the server calls it).
    pub fn remove_leftovers(&self, config: &Config, pid: u32) {
        remove_with_prefix(&config.work_dir, &format!("mmp-{pid}-"));
        for plan in &self.plans {
            for o in &plan.outputs {
                if let Some(dir) = o["to"]["path"].as_str().and_then(|p| Path::new(p).parent()) {
                    remove_with_prefix(dir, &format!(".mmp-{pid}-"));
                }
            }
        }
    }
}

fn remove_with_prefix(dir: &Path, prefix: &str) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(prefix) {
                let p = e.path();
                let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            }
        }
    }
}

// ---------------------------------------------------------------- errors

#[derive(Debug, Clone)]
struct Fail {
    kind: &'static str,
    message: String,
    http_status: Option<u16>,
}

impl Fail {
    fn media(m: impl Into<String>) -> Fail {
        Fail { kind: "media", message: m.into(), http_status: None }
    }
    fn internal(m: impl Into<String>) -> Fail {
        Fail { kind: "internal", message: m.into(), http_status: None }
    }
    /// An FFmpeg error: `timeout` when it ran past its limit, else `media`.
    fn ffmpeg(e: String) -> Fail {
        if e.starts_with(ff::TIMEOUT) { Fail { kind: "timeout", message: e, http_status: None } } else { Fail::media(e) }
    }
    fn json(&self, output: Option<&str>) -> Value {
        json!({ "output": output, "kind": self.kind, "message": self.message, "http_status": self.http_status })
    }
}

// ---------------------------------------------------------------- the call

/// A made output: its file in the work folder, its type and what the answer says about it.
struct Made {
    path: String,
    ctype: String,
}

/// The work folder of one call, deleted at the end.
struct WorkDir(PathBuf);

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Run<'a> {
    config: &'a Config,
    work: PathBuf,
    input: String,
    itype: String,
    probe: Option<Value>,
    header: Option<vips::Info>,
    trim: Option<Trim>,
    crop: Option<Crop>,
    overlay: Option<String>,
    cover_ms: Option<u64>,
    made: HashMap<String, Made>,
    probes: HashMap<String, Option<Value>>,
    masters: HashMap<String, (vips::Master, &'static str, bool)>,
    flat: HashMap<String, vips::Master>,
    steps: Vec<Value>,
    retire: bool,
    seq: u32,
}

impl Run<'_> {
    fn step<T>(&mut self, name: &str, f: impl FnOnce(&mut Self) -> T) -> T {
        let t = Instant::now();
        let r = f(self);
        self.steps.push(json!({ "name": name, "ms": t.elapsed().as_millis() as u64 }));
        r
    }

    fn file(&mut self, name: &str) -> String {
        self.seq += 1;
        self.work.join(format!("{}-{name}", self.seq)).to_string_lossy().into_owned()
    }

    /// The probe of a file (the input or an output), once.
    fn probe_of(&mut self, path: &str) -> Option<Value> {
        if path == self.input && self.probe.is_some() {
            return self.probe.clone();
        }
        self.probes.entry(path.to_string()).or_insert_with(|| ff::probe(path).ok()).clone()
    }

    /// The file and the type of `from`.
    fn source(&self, from: &str) -> Result<(String, String), Fail> {
        if from == "input" {
            return Ok((self.input.clone(), self.itype.clone()));
        }
        self.made.get(from).map(|m| (m.path.clone(), m.ctype.clone())).ok_or(Fail::media(format!("from {from}: not made")))
    }
}

fn head(path: &str, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let got = std::fs::File::open(path).and_then(|mut f| std::io::Read::read(&mut f, &mut buf)).unwrap_or(0);
    buf.truncate(got);
    buf
}

fn size_of(path: &str) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn is_animated(t: &str, path: &str) -> (bool, Option<u64>) {
    let data = || std::fs::read(path).unwrap_or_default();
    match t {
        "image/gif" => {
            let n = rules::gif_frames(&data(), usize::MAX) as u64;
            (n > 1, Some(n))
        }
        "image/webp" => {
            let d = data();
            let n = rules::webp_frames(&d, usize::MAX) as u64;
            (rules::webp_animated(&d), Some(n.max(1)))
        }
        _ => (false, None),
    }
}

fn lower(v: &Value) -> String {
    v.as_str().unwrap_or("").trim().to_lowercase()
}

fn first_audio(probe: &Value) -> Option<&Value> {
    rules::first_decodable_audio(probe)
}

fn video_facts(probe: &Value) -> Value {
    let v = &probe["video"];
    if v.is_null() {
        return Value::Null;
    }
    json!({
        "container": probe["format_name"], "codec": lower(&v["codec"]), "profile": lower(&v["profile"]),
        "level": v["level"], "pix_fmt": v["pix_fmt"], "fps": v["fps"],
        "bit_rate": v["bit_rate"].as_u64().or(probe["bit_rate"].as_u64()),
        "transfer": v["color_transfer"], "primaries": v["color_primaries"], "matrix": v["color_space"],
        "width": v["width"], "height": v["height"], "rotation": v["rotation"],
        "dolby_vision": v["dolby_vision"],
    })
}

fn audio_facts(probe: &Value) -> Value {
    match first_audio(probe) {
        Some(a) => json!({ "codec": lower(&a["codec"]), "profile": lower(&a["profile"]), "channels": a["channels"] }),
        None => Value::Null,
    }
}

/// Java's text of a value in a reason: the value, or null.
fn shown(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn run(r: &RunRequest, config: &Config) -> Value {
    let started = Instant::now();
    let deadline = started + std::time::Duration::from_secs(r.time_limit_seconds);
    let mut body = Map::new();
    let answer = |mut body: Map<String, Value>, status: &str, steps: Vec<Value>| {
        body.insert("status".into(), json!(status));
        body.insert("steps".into(), json!(steps));
        for k in ["plan", "facts", "outputs", "error"] {
            body.entry(k).or_insert(Value::Null);
        }
        for k in ["violations", "warnings", "uploaded"] {
            body.entry(k).or_insert(json!([]));
        }
        Value::Object(body)
    };
    let failed = |mut body: Map<String, Value>, f: Fail, steps: Vec<Value>| {
        body.insert("error".into(), f.json(None));
        answer(body, "failed", steps)
    };

    let pid = std::process::id();
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let work = config.work_dir.join(format!("mmp-{pid}-{stamp}"));
    if let Err(e) = std::fs::create_dir_all(&work) {
        return failed(body, Fail::internal(format!("work folder {}: {e}", work.display())), vec![]);
    }
    let _guard = WorkDir(work.clone());
    let agent = match net::agent(config.ca_file.as_deref()) {
        Ok(a) => a,
        Err(e) => return failed(body, Fail::internal(e), vec![]),
    };
    let mut steps = Vec::new();

    // ---- the input
    let input = match (&r.input.url, &r.input.path) {
        (Some(url), _) => {
            let dest = work.join("input");
            let t = Instant::now();
            let got = net::download(&agent, url, &r.input.headers(), Some(r.max_input_bytes), &dest, deadline);
            steps.push(json!({ "name": "download", "ms": t.elapsed().as_millis() as u64 }));
            match got {
                Ok(_) => dest.to_string_lossy().into_owned(),
                Err(e) => {
                    let kind = if e.message.starts_with("too large") { "too_large" } else { "download" };
                    let f = Fail { kind, message: format!("input: {}", e.message), http_status: e.status };
                    return failed(body, f, steps);
                }
            }
        }
        (None, Some(path)) => path.clone(),
        (None, None) => return failed(body, Fail::internal("no input"), steps),
    };
    let bytes = size_of(&input);
    if r.input.path.is_some() && bytes > r.max_input_bytes {
        let f = Fail { kind: "too_large", message: format!("input: {bytes} bytes > {}", r.max_input_bytes), http_status: None };
        return failed(body, f, steps);
    }

    // ---- facts
    let itype = rules::sniff_type(&head(&input, 64)).map(str::to_string);
    let mut facts = Map::new();
    facts.insert("type".into(), json!(itype));
    facts.insert("bytes".into(), json!(bytes));
    if bytes == 0 {
        body.insert("facts".into(), Value::Object(facts));
        body.insert("violations".into(), json!([{ "check": "empty" }]));
        return answer(body, "rejected", steps);
    }
    let kind = itype.as_deref().map(|t| if t.starts_with("video/") { "video" } else { "image" });
    facts.insert("kind".into(), json!(kind));
    let t = itype.clone().unwrap_or_default();
    let mut probe = None;
    let mut header = None;
    let (animated, frames) = if kind == Some("image") { is_animated(&t, &input) } else { (false, None) };
    facts.insert("animated".into(), json!(animated));
    if animated {
        facts.insert("frames".into(), json!(frames));
    }
    if kind == Some("video") {
        let t0 = Instant::now();
        probe = ff::probe(&input).ok();
        steps.push(json!({ "name": "probe", "ms": t0.elapsed().as_millis() as u64 }));
        if probe.is_none() {
            facts.insert("probe_error".into(), json!(ff::probe(&input).err()));
        }
    } else if kind == Some("image") {
        let t0 = Instant::now();
        header = vips::info(&input).ok();
        steps.push(json!({ "name": "image_header", "ms": t0.elapsed().as_millis() as u64 }));
    }
    let duration = probe.as_ref().and_then(|p| p["duration_seconds"].as_f64()).filter(|d| d.is_finite() && *d > 0.0);
    let (width, height) = match (&probe, &header) {
        (Some(p), _) => (p["video"]["display_width"].clone(), p["video"]["display_height"].clone()),
        (_, Some(h)) => {
            let (w, h) = h.display();
            (json!(w), json!(h))
        }
        _ => (Value::Null, Value::Null),
    };
    facts.insert("width".into(), width);
    facts.insert("height".into(), height);
    facts.insert("duration_ms".into(), json!(duration.map(rules::millis)));
    facts.insert("video".into(), probe.as_ref().map(video_facts).unwrap_or(Value::Null));
    facts.insert("audio".into(), probe.as_ref().map(audio_facts).unwrap_or(Value::Null));

    // ---- the plan
    let plan = r.plans.iter().find(|p| {
        itype.is_some()
            && p.when.types.iter().any(|x| rules::normalize_type(x) == t)
            && p.when.animated.is_none_or(|a| a == animated)
    });
    let Some(plan) = plan else {
        body.insert("facts".into(), Value::Object(facts));
        body.insert("violations".into(), json!([{ "check": "type", "type": itype }]));
        return answer(body, "rejected", steps);
    };
    body.insert("plan".into(), json!(plan.name));
    let outputs = match parse_outputs(plan) {
        Ok(o) => o,
        Err(e) => return failed(body, Fail::internal(e), steps),
    };

    // ---- the checks
    let allowed = |e: &str| plan.allow_edits.iter().any(|a| a == e);
    let mut violations = Vec::new();
    let mut warnings = Vec::new();
    let e = &r.edits;
    let trim_asked = e.trim.filter(|t| t.start_ms.is_some() || t.end_ms.is_some());
    for (name, present) in [("trim", trim_asked.is_some()), ("crop", e.crop.is_some()), ("overlay", e.overlay.is_some())] {
        if present && !allowed(name) {
            violations.push(json!({ "check": "edit_not_allowed", "edit": name }));
        }
    }
    let mut overlay = None;
    if let (Some(o), true) = (&e.overlay, allowed("overlay")) {
        let path = match (&o.source.url, &o.source.path) {
            (Some(url), _) => {
                let dest = work.join("overlay.png");
                let t0 = Instant::now();
                // One byte more than the limit is enough to know that it is too large.
                let got = net::download(&agent, url, &o.source.headers(), Some(o.max_bytes + 1), &dest, deadline);
                steps.push(json!({ "name": "download_overlay", "ms": t0.elapsed().as_millis() as u64 }));
                match got {
                    Ok(_) => Some(dest.to_string_lossy().into_owned()),
                    Err(e) if e.message.starts_with("too large") => Some(dest.to_string_lossy().into_owned()),
                    Err(e) => {
                        let f = Fail { kind: "download", message: format!("overlay: {}", e.message), http_status: e.status };
                        body.insert("facts".into(), Value::Object(facts));
                        return failed(body, f, steps);
                    }
                }
            }
            (None, Some(p)) => Some(p.clone()),
            _ => None,
        };
        let path = path.unwrap_or_default();
        let n = size_of(&path);
        let ok = n > 0
            && n <= o.max_bytes
            && rules::png_header_within(&head(&path, 24), o.max_side)
                .is_some_and(|(w, h)| rules::ratio_within(w, h, o.aspect, o.aspect_tolerance));
        if ok {
            overlay = Some(path);
        } else {
            violations.push(json!({ "check": "overlay", "message": format!("not a PNG within {} bytes, {} px a side and {}:{} ± {}", o.max_bytes, o.max_side, o.aspect[0], o.aspect[1], o.aspect_tolerance) }));
        }
    }
    let mut crop = None;
    if let (Some(c), true) = (&e.crop, allowed("crop")) {
        let k = Crop { left: c.left, top: c.top, width: c.width, height: c.height };
        if k.is_inside(c.min_side, c.edge_tolerance) {
            crop = Some(k);
        } else {
            violations.push(json!({ "check": "crop", "message": "the crop has no size or goes outside the video" }));
        }
    }
    let mut trim = None;
    if let (Some(tr), true) = (trim_asked, allowed("trim")) {
        match duration {
            None => violations.push(json!({ "check": "trim", "message": "the length of the video is not known" })),
            Some(d) => {
                let length_ms = rules::millis(d);
                match Trim::within_limits(tr.start_ms, tr.end_ms, length_ms, tr.end_tolerance_ms, tr.min_span_ms) {
                    None => violations.push(json!({ "check": "trim", "message": format!("the trim is outside the video ({length_ms} ms) or too short") })),
                    Some(k) if k.keeps_all_of(length_ms) => {}
                    Some(k) => trim = Some(k),
                }
            }
        }
    }
    facts.insert("trim".into(), json!(trim));
    if bytes > plan.limits.max_bytes {
        violations.push(json!({ "check": "max_bytes", "bytes": bytes, "max": plan.limits.max_bytes }));
    }
    let kept = trim.map(|k| k.span_seconds()).or(duration);
    if let Some(max) = plan.limits.max_duration_ms {
        match kept {
            Some(d) if d.floor() as u64 > max / 1000 => {
                violations.push(json!({ "check": "max_duration_ms", "duration_ms": rules::millis(d), "max": max }));
            }
            Some(_) => {}
            None if plan.limits.duration_unknown == "reject" => violations.push(json!({ "check": "duration_unknown" })),
            None => warnings.push("duration_unknown"),
        }
    }
    let size = |k: &str| facts.get(k).and_then(Value::as_u64);
    if let (Some(max), Some(w), Some(h)) = (plan.limits.max_short_side, size("width"), size("height")) {
        if w.min(h) > max {
            violations.push(json!({ "check": "max_short_side", "short_side": w.min(h), "max": max }));
        }
    }
    if let Some(h) = &header {
        let pixels = h.width as u64 * h.height as u64;
        if let (Some(max), false) = (plan.limits.max_pixels, animated) {
            if pixels > max {
                violations.push(json!({ "check": "max_pixels", "pixels": pixels, "max": max }));
            }
        }
        if let (Some(max), true, "image/webp") = (plan.limits.max_animation_pixels, animated, t.as_str()) {
            let n = frames.unwrap_or(1);
            if pixels * n > max {
                violations.push(json!({ "check": "max_animation_pixels", "pixels": pixels * n, "frames": n, "max": max }));
            }
        }
    }
    let cover_ms = e.cover_ms.filter(|c| *c > 0 && allowed("cover")).map(|c| match kept {
        Some(d) => (c as u64).min((d * 1000.0).round() as u64),
        None => c as u64,
    });
    facts.insert("cover_ms".into(), json!(cover_ms));
    body.insert("facts".into(), Value::Object(facts));
    body.insert("warnings".into(), json!(warnings));
    if !violations.is_empty() {
        body.insert("violations".into(), json!(violations));
        return answer(body, "rejected", steps);
    }

    // ---- the outputs
    let mut run = Run {
        config,
        work: work.clone(),
        input: input.clone(),
        itype: t.clone(),
        probe,
        header,
        trim,
        crop,
        overlay,
        cover_ms,
        made: HashMap::new(),
        probes: HashMap::new(),
        masters: HashMap::new(),
        flat: HashMap::new(),
        steps,
        retire: false,
        seq: 0,
    };
    let mut results = Map::new();
    let mut first_failure: Option<(String, Fail)> = None;
    for o in &outputs {
        if first_failure.is_some() {
            results.insert(o.name.clone(), json!({ "status": "skipped" }));
            continue;
        }
        let (status, info) = run.step(&o.name, |run| make_output(run, o));
        if let Err(f) = &status {
            if o.required {
                first_failure = Some((o.name.clone(), f.clone()));
            }
        }
        let mut entry = info;
        match status {
            Ok(()) => {
                entry.insert("status".into(), json!("ok"));
            }
            Err(f) => {
                entry.insert("status".into(), json!("failed"));
                entry.insert("error".into(), f.json(Some(&o.name)));
                run.made.remove(&o.name);
            }
        }
        entry.insert("stored".into(), json!(false));
        results.insert(o.name.clone(), Value::Object(entry));
    }
    ff::set_deadline(None);
    run.masters.clear();
    run.flat.clear();
    if run.retire {
        body.insert("retire".into(), json!(true));
    }
    if let Some((name, f)) = first_failure {
        body.insert("outputs".into(), Value::Object(results));
        body.insert("error".into(), f.json(Some(&name)));
        return answer(body, "failed", run.steps);
    }

    // ---- the uploads
    let mut uploaded = Vec::new();
    for o in &outputs {
        let (Some(to), Some(m)) = (&o.to, run.made.get(&o.name)) else { continue };
        let t0 = Instant::now();
        let stored = store(&agent, to, &m.path, &m.ctype, deadline, pid);
        run.steps.push(json!({ "name": format!("upload {}", o.name), "ms": t0.elapsed().as_millis() as u64 }));
        match stored {
            Ok(()) => {
                uploaded.push(o.name.clone());
                results[&o.name]["stored"] = json!(true);
            }
            Err(f) => {
                body.insert("outputs".into(), Value::Object(results));
                body.insert("uploaded".into(), json!(uploaded));
                body.insert("error".into(), f.json(Some(&o.name)));
                return answer(body, "failed", run.steps);
            }
        }
    }
    body.insert("outputs".into(), Value::Object(results));
    body.insert("uploaded".into(), json!(uploaded));
    answer(body, "done", run.steps)
}

fn store(agent: &ureq::Agent, to: &Location, file: &str, ctype: &str, deadline: Instant, pid: u32) -> Result<(), Fail> {
    if let Some(url) = &to.url {
        return net::upload(agent, url, &to.headers(), ctype, Path::new(file), deadline)
            .map_err(|e| Fail { kind: "upload", message: e.message, http_status: e.status });
    }
    let dest = Path::new(to.path.as_deref().unwrap_or_default());
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = dest.with_file_name(format!(".mmp-{pid}-{name}"));
    std::fs::copy(file, &temp)
        .and_then(|_| std::fs::rename(&temp, dest))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            Fail { kind: "upload", message: format!("{}: {e}", dest.display()), http_status: None }
        })
}

// ---------------------------------------------------------------- one output

fn make_output(run: &mut Run, o: &OutputSpec) -> (Result<(), Fail>, Map<String, Value>) {
    let mut info = Map::new();
    let mut tried = Vec::new();
    let mut last: Option<Fail> = None;
    for (i, item) in o.items.iter().enumerate() {
        if let Some(c) = &item.cond {
            if let Err(why) = holds(run, c, item) {
                tried.push(json!({ "op": item.op.name(), "skipped": why }));
                continue;
            }
        }
        let limit = item.time_limit.unwrap_or(o.time_limit);
        let out = run.file(&format!("{}.{}", o.name, extension(&item.op, run, item.op.from())));
        ff::set_deadline(Some(limit));
        let got = run_op(run, &item.op, &out, limit);
        ff::set_deadline(None);
        match got {
            Ok((ctype, mut fields)) => {
                tried.push(json!({ "op": item.op.name(), "ok": true }));
                fields.insert("op".into(), json!(item.op.name()));
                fields.insert("type".into(), json!(ctype));
                fields.insert("bytes".into(), json!(size_of(&out)));
                if o.items.len() > 1 {
                    fields.insert("chosen".into(), json!(i));
                    fields.insert("tried".into(), json!(tried));
                }
                run.made.insert(o.name.clone(), Made { path: out, ctype });
                return (Ok(()), fields);
            }
            Err(f) => {
                let _ = std::fs::remove_file(&out);
                if f.kind == "timeout" {
                    // A stopped FFmpeg run may still have threads: this worker ends after the answer.
                    run.retire = true;
                }
                tried.push(json!({ "op": item.op.name(), "error": f.message }));
                last = Some(f);
            }
        }
    }
    if o.items.len() > 1 || last.is_none() {
        info.insert("tried".into(), json!(tried));
    }
    (Err(last.unwrap_or(Fail::media("no item of choose holds"))), info)
}

fn extension(op: &Op, run: &Run, from: &str) -> String {
    match op {
        Op::StripMetadata { .. } => {
            let t = run.source(from).map(|(_, t)| t).unwrap_or_default();
            rules::extension(&t).to_string()
        }
        Op::Image { format, .. } => if format == "jpeg" { "jpg" } else { "webp" }.into(),
        Op::AnimatedWebp { .. } => "webp".into(),
        Op::Remux { .. } | Op::Transcode { .. } => "mp4".into(),
        Op::Frame { format, .. } => if format == "jpeg" { "jpg".into() } else { format.clone() },
        Op::SampleFrames { .. } => "rgb".into(),
    }
}

// ---------------------------------------------------------------- conditions

fn holds(run: &mut Run, c: &Cond, item: &Item) -> Result<(), String> {
    let edited = run.trim.is_some() || run.crop.is_some() || run.overlay.is_some();
    let flag = |name: &str, want: Option<bool>, got: bool| match want {
        Some(w) if w != got => Err(format!("{name}={got}")),
        _ => Ok(()),
    };
    flag("edited", c.edited, edited)?;
    flag("trimmed", c.trimmed, run.trim.is_some())?;
    flag("cropped", c.cropped, run.crop.is_some())?;
    flag("overlay", c.overlay, run.overlay.is_some())?;

    let video_conds = c.container_in.is_some()
        || c.video_codec_in.is_some()
        || c.video_profile_in.is_some()
        || c.pix_fmt_in.is_some()
        || c.max_video_level.is_some()
        || c.transfer_in.is_some()
        || c.primaries_in.is_some()
        || c.matrix_in.is_some()
        || c.max_short_side.is_some()
        || c.max_fps.is_some()
        || c.max_bitrate.is_some()
        || c.audio.is_some();
    if video_conds {
        let Some(p) = run.probe.clone() else { return Err("probe=null".into()) };
        video_holds(&p, c)?;
    }
    if let Some(want) = c.wide_gamut {
        let got = run.header.as_ref().and_then(|h| h.icc.as_deref()).is_some_and(rules::icc_wider_than_srgb);
        flag("wide_gamut", Some(want), got)?;
    }
    if let Some(want) = c.alpha_used {
        let got = alpha_used(run, &item.op).map_err(|e| format!("alpha_used=unknown ({})", e.message))?;
        flag("alpha_used", Some(want), got)?;
    }
    Ok(())
}

/// The probe conditions of `c` (Err: the first that fails, as `name=value`).
fn video_holds(p: &Value, c: &Cond) -> Result<(), String> {
    {
        let v = &p["video"];
        if v.is_null() {
            return Err("video=null".into());
        }
        let within = |name: &str, list: &Option<Vec<String>>, got: String| match list {
            Some(l) if !l.iter().any(|x| x.to_lowercase() == got) => Err(format!("{name}={got}")),
            _ => Ok(()),
        };
        if let Some(l) = &c.container_in {
            let names = lower(&p["format_name"]);
            if !names.split(',').any(|f| l.iter().any(|x| x.to_lowercase() == f)) {
                return Err(format!("container={}", shown(&p["format_name"])));
            }
        }
        within("video_codec", &c.video_codec_in, lower(&v["codec"]))?;
        within("video_profile", &c.video_profile_in, lower(&v["profile"]))?;
        if let Some(max) = c.max_video_level {
            if v["level"].as_i64().is_none_or(|l| l > max) {
                return Err(format!("video_level={}", shown(&v["level"])));
            }
        }
        within("pix_fmt", &c.pix_fmt_in, lower(&v["pix_fmt"]))?;
        within("transfer", &c.transfer_in, lower(&v["color_transfer"]))?;
        within("primaries", &c.primaries_in, lower(&v["color_primaries"]))?;
        within("matrix", &c.matrix_in, lower(&v["color_space"]))?;
        if let Some(max) = c.max_short_side {
            match (v["width"].as_i64(), v["height"].as_i64()) {
                (Some(w), Some(h)) if w.min(h) <= max => {}
                (Some(w), Some(h)) => return Err(format!("short_side={}", w.min(h))),
                _ => return Err("size=unknown".into()),
            }
        }
        if let Some(max) = c.max_fps {
            if v["fps"].as_f64().is_none_or(|f| f > max) {
                return Err(format!("fps={}", shown(&v["fps"])));
            }
        }
        if let Some(max) = c.max_bitrate {
            let b = v["bit_rate"].as_u64().or(p["bit_rate"].as_u64());
            if b.is_none_or(|b| b > max) {
                return Err(format!("bitrate={}", b.map_or("null".into(), |b| b.to_string())));
            }
        }
        if let Some(ac) = &c.audio {
            match first_audio(&p) {
                None if ac.or_none => {}
                None => return Err("audio=none".into()),
                Some(a) => {
                    let ok = ac.codec_in.as_ref().is_none_or(|l| l.iter().any(|x| x.to_lowercase() == lower(&a["codec"])))
                        && ac.profile_in.as_ref().is_none_or(|l| l.iter().any(|x| x.to_lowercase() == lower(&a["profile"])))
                        && ac.max_channels.is_none_or(|m| a["channels"].as_i64().is_some_and(|c| c <= m));
                    if !ok {
                        return Err(format!("audio={}/{}/{}", shown(&a["codec"]), shown(&a["profile"]), shown(&a["channels"])));
                    }
                }
            }
        }
    }
    Ok(())
}

/// core: the source has an alpha band, the master too, and a pixel of it is not fully opaque.
fn alpha_used(run: &mut Run, op: &Op) -> Result<bool, Fail> {
    let Op::Image { from, width, master, fallback_decoder, .. } = op else {
        return Err(Fail::media("alpha_used is for an image op"));
    };
    let (src, _) = run.source(from)?;
    let key = master_key(&src, master.as_ref(), *width);
    ensure_master(run, &key, &src, master.as_ref(), *width, fallback_decoder.as_ref())?;
    let (m, _, _) = &run.masters[&key];
    let mh = m.info();
    let source_has_alpha = if src == run.input { run.header.as_ref().unwrap_or(&mh).has_alpha_band() } else { mh.has_alpha_band() };
    if !(source_has_alpha && mh.has_alpha_band()) {
        return Ok(false);
    }
    let min = vips::band_min(m, mh.bands - 1).map_err(Fail::media)?;
    Ok(min < mh.opaque_value())
}

// ---------------------------------------------------------------- the ops

fn master_key(src: &str, master: Option<&MasterSpec>, width: Option<u32>) -> String {
    match master {
        Some(m) => format!("{src}|{}|{}", m.width, m.colour),
        None => format!("{src}|own|{}", width.map_or("full".into(), |w| w.to_string())),
    }
}

/// The master of `key`, decoded once: libvips, or ImageMagick then libvips. (master, decoder, Display P3)
fn ensure_master(
    run: &mut Run,
    key: &str,
    src: &str,
    master: Option<&MasterSpec>,
    width: Option<u32>,
    fallback: Option<&Fallback>,
) -> Result<(), Fail> {
    if run.masters.contains_key(key) {
        return Ok(());
    }
    let header = if src == run.input { run.header.as_ref().map(|h| (h.width, h.icc.clone(), h.is_eight_bit_srgb())) } else { None };
    let header = header.or_else(|| vips::info(src).ok().map(|h| (h.width, h.icc.clone(), h.is_eight_bit_srgb())));
    let w = master.map(|m| m.width as i32).or(width.map(|w| w as i32)).unwrap_or(10_000_000);
    let wide = master.is_some_and(|m| m.colour == "wide")
        && header.as_ref().and_then(|h| h.1.as_deref()).is_some_and(rules::icc_wider_than_srgb);
    let profile = if wide { "p3" } else { "srgb" };
    let first = match &header {
        Some((_, _, eight_bit_srgb)) => vips::master(src, w, *eight_bit_srgb, profile).ok(),
        None => None,
    };
    let got = match (first, fallback) {
        (Some(m), _) => (m, "vips", wide),
        (None, Some(f)) => {
            let m = &f.magick;
            let png = run.file("normalized.png");
            magick::set_limits(m.memory_mb << 20, m.map_mb << 20, m.area_mp * 1_000_000, m.max_side, m.disk_mb << 20);
            magick::normalize(src, &png, m.max_output_side as usize, None)
                .map_err(|e| Fail::media(format!("libvips and ImageMagick cannot decode the image: {e}")))?;
            let master = vips::master(&png, w, false, "srgb").map_err(|e| Fail::media(format!("the ImageMagick output: {e}")))?;
            (master, "magick", false)
        }
        (None, None) => return Err(Fail::media("libvips cannot decode the image")),
    };
    run.masters.insert(key.to_string(), got);
    Ok(())
}

type OpResult = Result<(String, Map<String, Value>), Fail>;

fn fields(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

fn run_op(run: &mut Run, op: &Op, out: &str, limit: u64) -> OpResult {
    let (src, stype) = run.source(op.from())?;
    match op {
        Op::StripMetadata { .. } => strip_metadata(run, &src, &stype, out),
        Op::Image { from, width, master, colour, format, quality, lossless, alpha, background, keep_icc, fallback_decoder } => {
            if colour == "keep" {
                let keep = if *keep_icc { "icc" } else { "none" };
                let save = if *lossless && format == "webp" { format!("lossless,keep={keep}") } else { format!("Q={quality},keep={keep}") };
                let (w, h) = vips::reencode(&src, out, &save).map_err(Fail::media)?;
                let ct = if format == "jpeg" { "image/jpeg" } else { "image/webp" };
                return Ok((ct.into(), fields(&[("width", json!(w)), ("height", json!(h)), ("decoder", json!("vips"))])));
            }
            let _ = from;
            let key = master_key(&src, master.as_ref(), *width);
            ensure_master(run, &key, &src, master.as_ref(), *width, fallback_decoder.as_ref())?;
            let (m, decoder, p3) = &run.masters[&key];
            let (decoder, p3) = (*decoder, *p3);
            let mh = m.info();
            let flatten = mh.has_alpha_band() && (alpha == "flatten" || format == "jpeg");
            let flat_key = format!("{key}|flat|{background:?}");
            if flatten && !run.flat.contains_key(&flat_key) {
                let bg = [background[0] as f64, background[1] as f64, background[2] as f64];
                let f = vips::flatten(&run.masters[&key].0, bg).map_err(Fail::media)?;
                run.flat.insert(flat_key.clone(), f);
            }
            let m = if flatten { &run.flat[&flat_key] } else { &run.masters[&key].0 };
            let master_width = m.info().width;
            let w = width.map_or(master_width, |w| (w as i32).min(master_width));
            let to_srgb = colour == "srgb" && p3;
            let keep = if *keep_icc && colour == "master" && p3 { "icc" } else { "none" };
            let lossless = *lossless && format == "webp";
            let save = if lossless { format!("lossless,keep={keep}") } else { format!("Q={quality},keep={keep}") };
            let (ow, oh) = vips::encode(m, out, w, &save, to_srgb).map_err(Fail::media)?;
            let ct = if format == "jpeg" { "image/jpeg" } else { "image/webp" };
            let gamut = if p3 && colour == "master" { "display-p3" } else { "srgb" };
            Ok((ct.into(), fields(&[
                ("width", json!(ow)), ("height", json!(oh)), ("decoder", json!(decoder)), ("gamut", json!(gamut)),
                ("encoding", json!(if lossless { "lossless" } else { "lossy" })),
            ])))
        }
        Op::AnimatedWebp { width, quality, upscale, .. } => {
            let (w, h) = if stype == "image/webp" {
                vips::animated_webp_sized(&src, out, *width as i32, &format!("Q={quality},keep=none"), *upscale).map_err(Fail::media)?
            } else {
                let probe = run.probe_of(&src).ok_or(Fail::media("the animation cannot be probed"))?;
                let source_width = probe["video"]["width"].as_u64().unwrap_or(0) as u32;
                let w = if *upscale || source_width == 0 { *width } else { (*width).min(source_width) };
                ff::animated_webp(&src, out, w, *quality).map_err(Fail::ffmpeg)?;
                vips::info(out).map(|i| (i.width, i.height)).unwrap_or((0, 0))
            };
            Ok(("image/webp".into(), fields(&[("width", json!(w)), ("height", json!(h))])))
        }
        Op::Remux { audio, audio_max_channels, .. } => {
            let probe = run.probe_of(&src).ok_or(Fail::media("the video cannot be probed"))?;
            if probe["video"].is_null() {
                return Err(Fail::media("the file has no video stream"));
            }
            let a = first_audio(&probe);
            let stream = a.and_then(|s| s["index"].as_u64()).map(|i| i as u32);
            let channels = a.and_then(|s| s["channels"].as_u64()).map(|c| c as u32);
            ff::remux_mp4(&src, out, stream, audio == "aac", channels, *audio_max_channels).map_err(Fail::ffmpeg)?;
            let mut f = fields(&[
                ("audio", json!(if stream.is_some() { "kept" } else { "none" })),
                ("width", probe["video"]["display_width"].clone()),
                ("height", probe["video"]["display_height"].clone()),
            ]);
            f.insert("duration_ms".into(), json!(ff::probe(out).ok().and_then(|p| p["duration_seconds"].as_f64()).map(rules::millis)));
            Ok(("video/mp4".into(), f))
        }
        Op::Transcode { crf, preset, max_short_side, canvas, use_trim, use_crop, use_overlay, audio, audio_undecodable, .. } => {
            let probe = run.probe_of(&src).ok_or(Fail::media("the video cannot be probed"))?;
            if probe["video"].is_null() {
                return Err(Fail::media("the file has no video stream"));
            }
            let stream = if audio == "aac" { first_audio(&probe).and_then(|s| s["index"].as_u64()).map(|i| i as u32) } else { None };
            let trim = if *use_trim { run.trim } else { None };
            let crop = if *use_crop { run.crop } else { None };
            let overlay = if *use_overlay { run.overlay.clone() } else { None };
            let threads = run.config.worker_threads;
            let encode = |with_audio: bool| ff::Encode {
                crf: *crf,
                preset,
                include_audio: with_audio,
                audio_stream: stream,
                max_short_side: *max_short_side,
                threads,
                trim,
                canvas: canvas.map_or((0, 0), |c| (c.width as i64, c.height as i64)),
            };
            let once = |with_audio: bool| match canvas {
                Some(_) => ff::story_mp4(&src, overlay.as_deref(), crop, out, &encode(with_audio)),
                None => ff::transcode_mp4(&src, out, &encode(with_audio), crop),
            };
            let sound = match once(stream.is_some()) {
                Ok(_) => if stream.is_some() { "kept" } else { "none" },
                Err(e) if e.starts_with(ff::TIMEOUT) || stream.is_none() || audio_undecodable == "fail" => return Err(Fail::ffmpeg(e)),
                Err(e) => {
                    ff::set_deadline(Some(limit));
                    let spec = format!("0:{}", stream.unwrap());
                    if ff::decodes(&src, &spec).is_ok_and(|d| d["decodes"] == json!(true)) {
                        return Err(Fail::ffmpeg(e));
                    }
                    ff::set_deadline(Some(limit));
                    once(false).map_err(Fail::ffmpeg)?;
                    "dropped"
                }
            };
            let p = ff::probe(out).ok();
            let ov = p.as_ref().map(|p| p["video"].clone()).unwrap_or(Value::Null);
            Ok(("video/mp4".into(), fields(&[
                ("audio", json!(sound)), ("width", ov["display_width"].clone()), ("height", ov["display_height"].clone()),
                ("duration_ms", json!(p.as_ref().and_then(|p| p["duration_seconds"].as_f64()).map(rules::millis))),
            ])))
        }
        Op::Frame { at, width, upscale, format, quality, .. } => {
            frame(run, &src, &stype, out, at, *width, *upscale, format, *quality)
        }
        Op::SampleFrames { size, method, count, interval_seconds, append, append_only_if_sampled, .. } => {
            let s = Sampling { size: *size, count: *count, interval: *interval_seconds, out: out.to_string() };
            let sampled = match method.as_str() {
                "slots" => {
                    let d = run.probe_of(&src).and_then(|p| p["duration_seconds"].as_f64());
                    sample_slots(run, &src, d, &s)
                }
                "spread" => sample_spread(run, &src, &stype, &s),
                _ => decode_frames(run, &src, None, &s.resize(), 1, &s),
            }
            .map_err(Fail::ffmpeg)?;
            let mut total = sampled;
            if sampled > 0 || !append_only_if_sampled {
                for name in append {
                    let (pic, _) = run.source(name)?;
                    total += decode_frames(run, &pic, None, &s.resize(), 1, &s).map_err(Fail::ffmpeg)?;
                }
            }
            if total == 0 {
                return Err(Fail::media("no frame could be decoded"));
            }
            Ok(("application/octet-stream".into(), fields(&[
                ("count", json!(total)), ("width", json!(size)), ("height", json!(size)), ("format", json!("rgb24")),
            ])))
        }
    }
}

fn strip_metadata(run: &mut Run, src: &str, stype: &str, out: &str) -> OpResult {
    let rust_cleaner: Option<fn(&[u8]) -> Result<Vec<u8>, String>> = match stype {
        "image/jpeg" => Some(|d| clean::jpeg(d).map(|(b, _)| b)),
        "image/png" => Some(clean::png),
        "image/webp" => Some(clean::webp),
        "image/gif" => Some(clean::gif),
        _ => None,
    };
    if let Some(f) = rust_cleaner {
        let data = std::fs::read(src).map_err(|e| Fail::internal(e.to_string()))?;
        if data.len() > clean::MAX_BYTES {
            return Err(Fail::media(format!("larger than {} bytes", clean::MAX_BYTES)));
        }
        let cleaned = f(&data).map_err(Fail::media)?;
        std::fs::write(out, &cleaned).map_err(|e| Fail::internal(e.to_string()))?;
        return Ok((stype.into(), fields(&[("changed", json!(cleaned != data))])));
    }
    if stype.starts_with("video/") {
        let probe = run.probe_of(src).ok_or(Fail::media("the video cannot be probed"))?;
        ff::clean_video(src, out, &probe).map_err(Fail::ffmpeg)?;
        return Ok((stype.into(), fields(&[("changed", json!(true))])));
    }
    Err(Fail::media(format!("strip_metadata has no rule for {stype}")))
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn frame(
    run: &mut Run, src: &str, stype: &str, out: &str, at: &str, width: u32, upscale: bool, format: &str,
    quality: Option<u32>,
) -> OpResult {
    let q = quality.unwrap_or(100);
    let save = if format == "png" { "keep=none".to_string() } else { format!("Q={q},keep=none") };
    let ct = match format {
        "png" => "image/png",
        "jpeg" => "image/jpeg",
        _ => "image/webp",
    };
    // A picture of a still or animated image: libvips (the first frame), or FFmpeg's first frame of a GIF.
    let picture = |run: &mut Run, input: &str| -> Result<(i32, i32), Fail> {
        let first = vips::master(input, width as i32, false, "srgb").map_err(Fail::media)?;
        let _ = run;
        vips::encode(&first, out, width as i32, &save, false).map_err(Fail::media)
    };
    if stype.starts_with("video/") {
        let probe = run.probe_of(src).ok_or(Fail::media("the video cannot be probed"))?;
        let w = match probe["video"]["display_width"].as_u64() {
            Some(dw) if !upscale => width.min(dw as u32).max(1),
            _ => width,
        };
        let png = run.file("frame.png");
        let cover = if at == "cover" { run.cover_ms } else { None };
        let which = ff::video_thumbnail(src, &png, cover, w).map_err(Fail::ffmpeg)?;
        let (fw, fh) = match format {
            // core's thumbnail: FFmpeg's WebP encoder on the PNG.
            "webp" => {
                ff::image_webp(&png, out, q).map_err(Fail::ffmpeg)?;
                vips::info(out).map(|i| (i.width, i.height)).unwrap_or((0, 0))
            }
            "png" => {
                std::fs::rename(&png, out).map_err(|e| Fail::internal(e.to_string()))?;
                vips::info(out).map(|i| (i.width, i.height)).unwrap_or((0, 0))
            }
            _ => picture(run, &png)?,
        };
        return Ok((ct.into(), fields(&[("frame", which["frame"].clone()), ("width", json!(fw)), ("height", json!(fh))])));
    }
    let (fw, fh) = if stype == "image/gif" {
        // core's animated thumbnail: FFmpeg's first frame, then libvips.
        let png = run.file("first.png");
        ff::first_frame(src, &png).map_err(Fail::ffmpeg)?;
        picture(run, &png)?
    } else {
        picture(run, src)?
    };
    Ok((ct.into(), fields(&[("frame", json!("first")), ("width", json!(fw)), ("height", json!(fh))])))
}

struct Sampling {
    size: u32,
    count: u32,
    interval: f64,
    out: String,
}

impl Sampling {
    fn resize(&self) -> String {
        format!("scale={0}:{0}:flags=bilinear", self.size)
    }
    fn frame_bytes(&self) -> u64 {
        self.size as u64 * self.size as u64 * 3
    }
}

/// One decode into a scratch file, appended to the output. The frames that it gave.
fn decode_frames(run: &mut Run, input: &str, seek: Option<f64>, filter: &str, max: u32, s: &Sampling) -> Result<u64, String> {
    let part = run.file("part.rgb");
    let written = ff::raw_frames(input, seek, filter, max, &part)?;
    if written < s.frame_bytes() {
        let _ = std::fs::remove_file(&part);
        return Ok(0);
    }
    let data = std::fs::read(&part).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&part);
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&s.out).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut f, &data).map_err(|e| e.to_string())?;
    Ok(written / s.frame_bytes())
}

/// One frame each `interval` seconds from the start, at most `count`.
fn sample_from_start(run: &mut Run, src: &str, s: &Sampling) -> Result<u64, String> {
    let _ = std::fs::remove_file(&s.out);
    let f = format!("select='isnan(prev_selected_t)+gte(t-prev_selected_t\\,{})',setpts=N/FRAME_RATE/TB,{}", s.interval, s.resize());
    decode_frames(run, src, None, &f, s.count, s)
}

fn sample_slots(run: &mut Run, src: &str, duration: Option<f64>, s: &Sampling) -> Result<u64, String> {
    let Some(d) = duration.filter(|d| d.is_finite() && *d > 0.0) else { return sample_from_start(run, src, s) };
    let mut total = 0;
    for slot in 0..s.count {
        let seek = (slot as f64 + 0.5) * d / s.count as f64;
        let got = decode_frames(run, src, Some((seek * 1000.0).round() / 1000.0), &s.resize(), 1, s)?;
        if slot == 0 && got == 0 {
            return sample_from_start(run, src, s);
        }
        total += got;
    }
    Ok(total)
}

/// Every frame of an animation of at most `samples` frames; of a longer one, the frames on screen at even steps
/// over its length, each once. A delay of 0 counts as 1 ms.
fn frames_over_length(delays: &[i32], samples: usize) -> Vec<usize> {
    if delays.len() <= samples {
        return (0..delays.len()).collect();
    }
    let mut ends = Vec::with_capacity(delays.len());
    let mut sum = 0i64;
    for d in delays {
        sum += (*d as i64).max(1);
        ends.push(sum);
    }
    let mut picked: Vec<usize> = Vec::new();
    for sample in 0..samples as i64 {
        let at = sample * sum / samples as i64;
        let frame = ends.iter().take_while(|e| **e <= at).count();
        if !picked.contains(&frame) {
            picked.push(frame);
        }
    }
    picked
}

fn sample_spread(run: &mut Run, src: &str, stype: &str, s: &Sampling) -> Result<u64, String> {
    if stype == "image/webp" {
        let delays = vips::frame_delays(src)?;
        if delays.len() <= 1 {
            return decode_frames(run, src, None, &s.resize(), 1, s);
        }
        let mut total = 0;
        for page in frames_over_length(&delays, s.count as usize) {
            let png = run.file("page.png");
            if vips::page_png(src, page as i32, 10_000_000, &png).is_ok() {
                total += decode_frames(run, &png, None, &s.resize(), 1, s)?;
            }
            let _ = std::fs::remove_file(&png);
        }
        return Ok(total);
    }
    let d = run.probe_of(src).and_then(|p| p["duration_seconds"].as_f64()).filter(|d| d.is_finite() && *d > 0.0);
    match d {
        Some(d) => {
            let f = format!("fps={}/{d:.3},{}", s.count, s.resize());
            decode_frames(run, src, None, &f, s.count, s)
        }
        None => sample_from_start(run, src, s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_over_length_matches_core() {
        assert_eq!(frames_over_length(&[100, 100, 100], 10), vec![0, 1, 2]);
        // 20 frames of 100 ms, 4 samples: at 0, 500, 1000, 1500 ms
        assert_eq!(frames_over_length(&[100; 20], 4), vec![0, 5, 10, 15]);
        // zero delays count as 1 ms
        assert_eq!(frames_over_length(&[0; 8], 2), vec![0, 4]);
    }

    fn base(outputs: Value) -> Value {
        json!({
            "input": {"path": "/data/x"}, "max_input_bytes": 100, "time_limit_seconds": 60,
            "plans": [{"name": "p", "when": {"types": ["image/png"], "animated": null},
                       "limits": {"max_bytes": 100, "max_duration_ms": null, "duration_unknown": "pass",
                                  "max_pixels": null, "max_animation_pixels": null,
                                  "max_short_side": null},
                       "allow_edits": [], "outputs": outputs}]
        })
    }

    #[test]
    fn validation() {
        let ok = base(json!([{"name": "t", "to": null, "required": true, "time_limit_seconds": 5,
            "op": "frame", "at": "first", "width": 320, "upscale": true, "format": "webp", "quality": 80}]));
        serde_json::from_value::<RunRequest>(ok).unwrap().validate().unwrap();
        let bad_from = base(json!([{"name": "t", "to": null, "required": true, "time_limit_seconds": 5,
            "op": "frame", "from": "later", "at": "first", "width": 320, "upscale": true, "format": "webp", "quality": 80}]));
        assert!(serde_json::from_value::<RunRequest>(bad_from).unwrap().validate().unwrap_err().contains("not an earlier output"));
        let unknown = base(json!([{"name": "t", "to": null, "required": true, "time_limit_seconds": 5,
            "op": "frame", "at": "first", "width": 320, "upscale": true, "format": "webp", "quality": 80, "extra": 1}]));
        assert!(serde_json::from_value::<RunRequest>(unknown).unwrap().validate().is_err());
        let missing = base(json!([{"name": "t", "to": null, "required": true, "time_limit_seconds": 5,
            "op": "frame", "at": "first", "format": "webp", "quality": 80}]));
        assert!(serde_json::from_value::<RunRequest>(missing).unwrap().validate().is_err());
        let overlay_no_canvas = base(json!([{"name": "v", "to": null, "required": true, "time_limit_seconds": 5,
            "op": "transcode", "codec": "h264", "crf": 28, "preset": "veryfast", "max_short_side": 1080, "canvas": null,
            "use_trim": true, "use_crop": true, "use_overlay": true, "audio": "aac", "audio_undecodable": "drop"}]));
        assert!(serde_json::from_value::<RunRequest>(overlay_no_canvas).unwrap().validate().unwrap_err().contains("canvas"));
        let both = base(json!([{"name": "v", "to": null, "required": true, "time_limit_seconds": 5, "op": "remux",
            "audio": "copy", "audio_max_channels": 2, "choose": []}]));
        assert!(serde_json::from_value::<RunRequest>(both).unwrap().validate().is_err());
    }

    /// core's VideoRemuxPolicyTest table, on the conditions of core's request (`REMUX_VIDEO` in
    /// tests/media_run.py): the first `remux` item (audio copied), the second (audio encoded), else the transcode.
    fn decide(p: &Value) -> (&'static str, String) {
        let sdr = json!(["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""]);
        let video = json!({
            "container_in": ["mp4", "mov"], "video_codec_in": ["h264"],
            "video_profile_in": ["baseline", "constrained baseline", "main", "high"], "max_video_level": 42,
            "pix_fmt_in": ["yuv420p"], "transfer_in": sdr, "primaries_in": sdr, "matrix_in": sdr,
            "max_short_side": 1080, "max_fps": 60.5, "max_bitrate": 8000000,
        });
        let mut copy = video.clone();
        copy["audio"] = json!({"codec_in": ["aac"], "profile_in": ["lc"], "max_channels": 2, "or_none": true});
        let copy: Cond = serde_json::from_value(copy).unwrap();
        let encode: Cond = serde_json::from_value(video).unwrap();
        match (video_holds(p, &copy), video_holds(p, &encode)) {
            (Ok(()), _) => ("remux", "compliant".into()),
            (Err(why), Ok(())) => ("remux_aac", why),
            (Err(_), Err(why)) => ("transcode", why),
        }
    }

    fn remux_probe() -> Value {
        json!({
            "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "bit_rate": 4_200_000,
            "video": { "codec": "h264", "profile": "High", "level": 40, "pix_fmt": "yuv420p",
                       "color_transfer": "bt709", "color_primaries": "bt709", "color_space": "bt709",
                       "width": 1920, "height": 1080, "fps": 30.0, "bit_rate": 4_000_000 },
            "audio_streams": [{ "codec": "aac", "profile": "LC", "channels": 2, "decodable": true }],
        })
    }

    #[test]
    fn remux_conditions_match_core() {
        let case = |change: &dyn Fn(&mut Value)| {
            let mut p = remux_probe();
            change(&mut p);
            let (path, why) = decide(&p);
            (path, why)
        };
        let remux = ("remux", "compliant".to_string());
        assert_eq!(case(&|_| {}), remux);
        assert_eq!(case(&|p| p["audio_streams"] = json!([])), remux);
        assert_eq!(case(&|p| { p["video"]["color_transfer"] = Value::Null; p["video"]["color_space"] = Value::Null; }), remux);
        assert_eq!(case(&|p| p["video"]["color_primaries"] = json!("unknown")), remux);
        assert_eq!(case(&|p| { p["video"]["color_transfer"] = json!("smpte170m"); p["video"]["color_primaries"] = json!("bt470bg"); }), remux);
        assert_eq!(case(&|p| { p["video"]["profile"] = json!("Constrained Baseline"); p["video"]["level"] = json!(31); }), remux);
        assert_eq!(case(&|p| { p["video"]["profile"] = json!("Main"); p["video"]["level"] = json!(42); p["video"]["fps"] = json!(60.0); }), remux);
        assert_eq!(case(&|p| p["video"]["fps"] = json!(60.02)), remux);
        assert_eq!(case(&|p| p["video"]["bit_rate"] = json!(8_000_000)), remux);
        // no stream bit rate: the bit rate of the file
        assert_eq!(case(&|p| p["video"]["bit_rate"] = Value::Null), remux);
        assert_eq!(case(&|p| { p["video"]["bit_rate"] = Value::Null; p["bit_rate"] = json!(9_000_000); }), ("transcode", "bitrate=9000000".to_string()));
        assert_eq!(case(&|p| { p["video"]["width"] = json!(1080); p["video"]["height"] = json!(1920); }), remux);
        assert_eq!(case(&|p| p["audio_streams"][0]["channels"] = json!(1)), remux);

        let t = |r: &str| ("transcode", r.to_string());
        assert_eq!(case(&|p| p["video"]["codec"] = json!("hevc")), t("video_codec=hevc"));
        assert_eq!(case(&|p| p["video"]["color_transfer"] = json!("arib-std-b67")), t("transfer=arib-std-b67"));
        assert_eq!(case(&|p| p["video"]["color_primaries"] = json!("bt2020")), t("primaries=bt2020"));
        assert_eq!(case(&|p| p["video"]["color_space"] = json!("bt2020nc")), t("matrix=bt2020nc"));
        assert_eq!(case(&|p| p["video"]["bit_rate"] = json!(18_000_000)), t("bitrate=18000000"));
        assert_eq!(case(&|p| { p["video"]["bit_rate"] = Value::Null; p["bit_rate"] = Value::Null; }), t("bitrate=null"));
        assert_eq!(case(&|p| { p["video"]["profile"] = json!("High 10"); p["video"]["pix_fmt"] = json!("yuv420p10le"); }), t("video_profile=high 10"));
        assert_eq!(case(&|p| p["video"]["pix_fmt"] = json!("yuvj420p")), t("pix_fmt=yuvj420p"));
        assert_eq!(case(&|p| p["video"]["level"] = json!(51)), t("video_level=51"));
        assert_eq!(case(&|p| p["video"]["level"] = Value::Null), t("video_level=null"));
        assert_eq!(case(&|p| { p["video"]["width"] = json!(3840); p["video"]["height"] = json!(2160); }), t("short_side=2160"));
        assert_eq!(case(&|p| p["video"]["fps"] = json!(120.0)), t("fps=120.0"));
        assert_eq!(case(&|p| p["video"]["fps"] = Value::Null), t("fps=null"));
        assert_eq!(case(&|p| p["format_name"] = json!("matroska,webm")), t("container=matroska,webm"));
        assert_eq!(case(&|p| p["video"]["width"] = Value::Null), t("size=unknown"));
        assert_eq!(case(&|p| { p["video"]["codec"] = json!("hevc"); p["audio_streams"][0]["codec"] = json!("ac3"); }), t("video_codec=hevc"));

        let a = |r: &str| ("remux_aac", r.to_string());
        assert_eq!(case(&|p| p["audio_streams"][0] = json!({ "codec": "ac3", "profile": null, "channels": 6, "decodable": true })), a("audio=ac3/null/6"));
        assert_eq!(case(&|p| p["audio_streams"][0]["channels"] = json!(6)), a("audio=aac/LC/6"));
        assert_eq!(case(&|p| p["audio_streams"][0]["profile"] = json!("HE-AAC")), a("audio=aac/HE-AAC/2"));
        // an APAC track with no decoder before the AAC one: the AAC one counts
        assert_eq!(case(&|p| p["audio_streams"] = json!([{ "codec": "apac", "decodable": false }, { "codec": "aac", "profile": "LC", "channels": 2, "decodable": true }])), remux);
        // only an audio track that does not decode: no audio, the video is remuxed
        assert_eq!(case(&|p| p["audio_streams"] = json!([{ "codec": "apac", "decodable": false }])), remux);

        // no short side limit: the condition is left out
        let mut p = remux_probe();
        p["video"]["width"] = json!(3840);
        p["video"]["height"] = json!(2160);
        let mut c: Cond = serde_json::from_value(json!({"max_fps": 60.5})).unwrap();
        assert!(video_holds(&p, &c).is_ok());
        c.max_short_side = Some(1080);
        assert_eq!(video_holds(&p, &c), Err("short_side=2160".into()));
    }
}
