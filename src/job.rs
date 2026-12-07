//! The request: one input file and the ops to run on it, in order. Shared by the server (checks) and the job
//! process (runs it).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;

pub const MAX_OPS: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub input: String,
    pub ops: Vec<Op>,
}

/// Crop of core's VideoCrop, as fractions of the source (0..1).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crop {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

fn crf() -> u32 {
    23
}
fn preset() -> String {
    "veryfast".into()
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    /// Container and every stream; `video` and `audio` summaries for core's probes.
    Probe,
    /// core's `decodes`: decode one stream to the end (`-map <stream> -f null -`).
    Decodes { stream: String },
    /// core's `transcodeToMp4`.
    TranscodeMp4 {
        output: String,
        #[serde(default = "crf")]
        crf: u32,
        #[serde(default = "preset")]
        preset: String,
        #[serde(default = "yes")]
        include_audio: bool,
        /// Input stream index of the audio (core's audioStreamIndex). None: no audio.
        audio_stream: Option<u32>,
        /// 0 = no cap. core's maxHeight (a cap of the short side).
        #[serde(default)]
        max_short_side: u32,
    },
    /// core's `transcodeStoryToMp4`.
    StoryMp4 {
        output: String,
        overlay: Option<String>,
        crop: Option<Crop>,
        #[serde(default = "crf")]
        crf: u32,
        #[serde(default = "preset")]
        preset: String,
        #[serde(default = "yes")]
        include_audio: bool,
        audio_stream: Option<u32>,
        #[serde(default)]
        max_short_side: u32,
    },
    /// core's `remuxToMp4`.
    RemuxMp4 {
        output: String,
        audio_stream: Option<u32>,
        #[serde(default)]
        reencode_audio: bool,
        audio_channels: Option<u32>,
    },
    /// core's `makeVideoThumbnailPng`: frame at the cover time (or the last frame, or the first), width 320.
    VideoThumbnail { output: String, cover_time_ms: Option<u64> },
    /// core's `extractFirstFramePng`.
    FirstFrame { output: String },
    /// core's `transcodeAnimatedToWebp`.
    AnimatedWebp {
        output: String,
        #[serde(default)]
        width: u32,
        #[serde(default = "quality")]
        quality: u32,
    },
    /// core's `transcodeImageToWebp`.
    ImageWebp { output: String },
    /// libvips: size, bands, alpha, EXIF orientation, loader (header only).
    VipsHeader,
    /// core's `vips thumbnail`.
    Thumbnail {
        output: String,
        width: u32,
        #[serde(default)]
        save: String,
        #[serde(default)]
        import_srgb: bool,
    },
    /// core's ImageMagick fallback.
    MagickNormalize { output: String, cap: u32, jpeg_size: Option<String> },
    TestCrash,
    TestSleep { secs: u64 },
    TestAlloc { mb: u64 },
}

fn quality() -> u32 {
    75
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Probe => "probe",
            Op::Decodes { .. } => "decodes",
            Op::TranscodeMp4 { .. } => "transcode_mp4",
            Op::StoryMp4 { .. } => "story_mp4",
            Op::RemuxMp4 { .. } => "remux_mp4",
            Op::VideoThumbnail { .. } => "video_thumbnail",
            Op::FirstFrame { .. } => "first_frame",
            Op::AnimatedWebp { .. } => "animated_webp",
            Op::ImageWebp { .. } => "image_webp",
            Op::VipsHeader => "vips_header",
            Op::Thumbnail { .. } => "thumbnail",
            Op::MagickNormalize { .. } => "magick_normalize",
            Op::TestCrash => "test_crash",
            Op::TestSleep { .. } => "test_sleep",
            Op::TestAlloc { .. } => "test_alloc",
        }
    }

    pub fn is_test(&self) -> bool {
        matches!(self, Op::TestCrash | Op::TestSleep { .. } | Op::TestAlloc { .. })
    }

    pub fn output(&self) -> Option<&String> {
        match self {
            Op::TranscodeMp4 { output, .. }
            | Op::StoryMp4 { output, .. }
            | Op::RemuxMp4 { output, .. }
            | Op::VideoThumbnail { output, .. }
            | Op::FirstFrame { output }
            | Op::AnimatedWebp { output, .. }
            | Op::ImageWebp { output }
            | Op::Thumbnail { output, .. }
            | Op::MagickNormalize { output, .. } => Some(output),
            _ => None,
        }
    }

    fn output_mut(&mut self) -> Option<&mut String> {
        match self {
            Op::TranscodeMp4 { output, .. }
            | Op::StoryMp4 { output, .. }
            | Op::RemuxMp4 { output, .. }
            | Op::VideoThumbnail { output, .. }
            | Op::FirstFrame { output }
            | Op::AnimatedWebp { output, .. }
            | Op::ImageWebp { output }
            | Op::Thumbnail { output, .. }
            | Op::MagickNormalize { output, .. } => Some(output),
            _ => None,
        }
    }

    /// Time limits of core's FfmpegRunner (REMUX 5 min, TRANSCODE 20 min, thumbnails 2 min).
    pub fn timeout(&self) -> Duration {
        let s = match self {
            Op::Probe | Op::VipsHeader => 15,
            Op::TranscodeMp4 { .. } | Op::StoryMp4 { .. } => 20 * 60,
            Op::RemuxMp4 { .. } | Op::Decodes { .. } | Op::AnimatedWebp { .. } => 5 * 60,
            Op::VideoThumbnail { .. } | Op::FirstFrame { .. } | Op::ImageWebp { .. } => 2 * 60,
            Op::Thumbnail { .. } | Op::MagickNormalize { .. } => 2 * 60,
            Op::TestCrash | Op::TestAlloc { .. } => 15,
            Op::TestSleep { secs } => secs + 5,
        };
        Duration::from_secs(s)
    }
}

impl Request {
    pub fn timeout(&self, config: &Config) -> Duration {
        let sum: Duration = self.ops.iter().map(Op::timeout).sum();
        sum.min(Duration::from_secs(config.max_timeout_secs))
    }

    pub fn outputs(&self) -> Vec<&String> {
        self.ops.iter().filter_map(Op::output).collect()
    }

    /// Checks the request and makes every path canonical. The job process gets the checked request only.
    pub fn validate(mut self, config: &Config) -> Result<Request, String> {
        if self.ops.is_empty() || self.ops.len() > MAX_OPS {
            return Err(format!("ops: 1 to {MAX_OPS}"));
        }
        if !config.test_ops {
            if let Some(op) = self.ops.iter().find(|op| op.is_test()) {
                return Err(format!("op {} is off (MMP_TEST_OPS)", op.name()));
            }
        }
        self.input = check_input(&self.input, config)?;
        let mut seen = Vec::new();
        for op in &mut self.ops {
            if let Op::StoryMp4 { overlay: Some(overlay), .. } = op {
                *overlay = check_input(overlay, config)?;
            }
            if let Some(output) = op.output_mut() {
                *output = check_output(output, config)?;
                if *output == self.input || seen.contains(output) {
                    return Err(format!("output {output}: same as the input or another output"));
                }
                seen.push(output.clone());
            }
        }
        Ok(self)
    }
}

fn inside_root(path: &Path, config: &Config) -> bool {
    config.root.as_ref().is_none_or(|root| path.starts_with(root))
}

fn check_input(path: &str, config: &Config) -> Result<String, String> {
    if !Path::new(path).is_absolute() {
        return Err(format!("input {path}: not an absolute path"));
    }
    let real = std::fs::canonicalize(path).map_err(|e| format!("input {path}: {e}"))?;
    if !real.is_file() {
        return Err(format!("input {path}: not a file"));
    }
    if !inside_root(&real, config) {
        return Err(format!("input {path}: outside MMP_ROOT"));
    }
    Ok(real.to_string_lossy().into_owned())
}

fn check_output(path: &str, config: &Config) -> Result<String, String> {
    let p = Path::new(path);
    let name = p.file_name().and_then(|n| n.to_str()).ok_or(format!("output {path}: no file name"))?;
    if !p.is_absolute() || name.starts_with('.') {
        return Err(format!("output {path}: not an absolute path, or a hidden name"));
    }
    let dir = p.parent().ok_or(format!("output {path}: no folder"))?;
    let real_dir = std::fs::canonicalize(dir).map_err(|e| format!("output folder of {path}: {e}"))?;
    if !inside_root(&real_dir, config) {
        return Err(format!("output {path}: outside MMP_ROOT"));
    }
    Ok(real_dir.join(name).to_string_lossy().into_owned())
}

/// The job writes each output to this name first and renames it when the op succeeds, so a killed job never
/// leaves a half-written file under the real name. The extension stays, because the format comes from it.
pub fn temp_output(output: &str, pid: u32) -> PathBuf {
    let p = Path::new(output);
    let name = p.file_name().unwrap().to_string_lossy();
    p.with_file_name(format!(".mmp-{pid}-{name}"))
}

/// What the server sends a worker: the checked request and its time budget (for the worker's CPU limit).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub timeout_secs: u64,
    pub request: Request,
}

/// A worker also takes a bare request (from a shell: `echo '{"input":..}' | media-processor worker`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Incoming {
    Envelope(Envelope),
    Request(Request),
}

impl Incoming {
    pub fn into_parts(self) -> (Request, u64) {
        match self {
            Incoming::Envelope(e) => (e.request, e.timeout_secs),
            Incoming::Request(r) => {
                let secs = r.ops.iter().map(|o| o.timeout().as_secs()).sum();
                (r, secs)
            }
        }
    }
}
