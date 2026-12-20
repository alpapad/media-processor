//! libvips (linked): header and the thumbnail of core's VipsRunner (shrink-on-load, auto-orient, ICC to sRGB,
//! never upscale). The functions take NULL-terminated option lists, which Rust can call as C variadics.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr::null;

use serde_json::{json, Value};

type VipsImage = c_void;

extern "C" {
    fn vips_init(argv0: *const c_char) -> c_int;
    fn vips_concurrency_set(concurrency: c_int);
    fn vips_cache_set_max(max: c_int);
    fn vips_version_string() -> *const c_char;
    fn vips_error_buffer() -> *const c_char;
    fn vips_error_clear();
    fn vips_image_new_from_file(name: *const c_char, ...) -> *mut VipsImage;
    fn vips_thumbnail(filename: *const c_char, out: *mut *mut VipsImage, width: c_int, ...) -> c_int;
    fn vips_image_write_to_file(image: *mut VipsImage, name: *const c_char, ...) -> c_int;
    fn vips_image_get_width(image: *const VipsImage) -> c_int;
    fn vips_image_get_height(image: *const VipsImage) -> c_int;
    fn vips_image_get_bands(image: *const VipsImage) -> c_int;
    fn vips_image_hasalpha(image: *mut VipsImage) -> c_int;
    fn vips_image_get_int(image: *const VipsImage, name: *const c_char, out: *mut c_int) -> c_int;
    fn vips_image_get_string(image: *const VipsImage, name: *const c_char, out: *mut *const c_char) -> c_int;
    fn g_object_unref(object: *mut c_void);
    fn vips_thumbnail_image(input: *mut VipsImage, out: *mut *mut VipsImage, width: c_int, ...) -> c_int;
    fn vips_image_copy_memory(image: *mut VipsImage) -> *mut VipsImage;
    fn vips_extract_band(input: *mut VipsImage, out: *mut *mut VipsImage, band: c_int, ...) -> c_int;
    fn vips_min(input: *mut VipsImage, out: *mut f64, ...) -> c_int;
    fn vips_flatten(input: *mut VipsImage, out: *mut *mut VipsImage, ...) -> c_int;
    fn vips_autorot(input: *mut VipsImage, out: *mut *mut VipsImage, ...) -> c_int;
    fn vips_array_double_newv(n: c_int, ...) -> *mut c_void;
    fn vips_area_unref(area: *mut c_void);
    fn vips_image_get_blob(image: *const VipsImage, name: *const c_char, data: *mut *const c_void, len: *mut usize) -> c_int;
    fn vips_image_get_format(image: *const VipsImage) -> c_int;
    fn vips_image_get_interpretation(image: *const VipsImage) -> c_int;
    fn vips_enum_nick(enm: usize, value: c_int) -> *const c_char;
    fn vips_band_format_get_type() -> usize;
    fn vips_interpretation_get_type() -> usize;
    fn vips_image_get_array_int(image: *mut VipsImage, name: *const c_char, out: *mut *mut c_int, n: *mut c_int) -> c_int;
}

/// VipsSize: up or down.
const VIPS_SIZE_BOTH: c_int = 0;
/// VipsSize: never upscale.
const VIPS_SIZE_DOWN: c_int = 2;
/// core's UNBOUNDED_HEIGHT: only the width limits the thumbnail.
const UNBOUNDED_HEIGHT: c_int = 10_000_000;

/// Starts libvips in this (worker) process. libvips starts its thread pool here, so the server process must never
/// call it.
pub fn init(concurrency: i32) -> Result<String, String> {
    let name = CString::new("media-processor").unwrap();
    if unsafe { vips_init(name.as_ptr()) } != 0 {
        return Err(take_error());
    }
    unsafe { vips_concurrency_set(concurrency) };
    // A worker runs many jobs: the operation cache would keep images (memory) and could answer for an older
    // file at the same path. Off.
    unsafe { vips_cache_set_max(0) };
    Ok(unsafe { CStr::from_ptr(vips_version_string()) }.to_string_lossy().into_owned())
}

fn take_error() -> String {
    let text = unsafe { CStr::from_ptr(vips_error_buffer()) }.to_string_lossy().trim().to_owned();
    unsafe { vips_error_clear() };
    if text.is_empty() { "libvips failed".to_owned() } else { text }
}

struct Image(*mut VipsImage);

impl Drop for Image {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { g_object_unref(self.0) };
        }
    }
}

fn describe(image: &Image) -> Value {
    let mut orientation: c_int = 1;
    let key = CString::new("orientation").unwrap();
    let has_orientation = unsafe { vips_image_get_int(image.0, key.as_ptr(), &mut orientation) } == 0;
    let mut loader: *const c_char = null();
    let loader_key = CString::new("vips-loader").unwrap();
    let loader = if unsafe { vips_image_get_string(image.0, loader_key.as_ptr(), &mut loader) } == 0 {
        Some(unsafe { CStr::from_ptr(loader) }.to_string_lossy().into_owned())
    } else {
        None
    };
    unsafe { vips_error_clear() };
    json!({
        "width": unsafe { vips_image_get_width(image.0) },
        "height": unsafe { vips_image_get_height(image.0) },
        "bands": unsafe { vips_image_get_bands(image.0) },
        "has_alpha": unsafe { vips_image_hasalpha(image.0) } != 0,
        "orientation": has_orientation.then_some(orientation),
        "loader": loader,
    })
}

/// Width, height, bands, alpha, EXIF orientation and loader. Reads only the header.
pub fn header(path: &str) -> Result<Value, String> {
    let c_path = CString::new(path).map_err(|_| "path has a zero byte")?;
    let image = Image(unsafe { vips_image_new_from_file(c_path.as_ptr(), null::<c_char>()) });
    if image.0.is_null() {
        return Err(take_error());
    }
    Ok(describe(&image))
}

/// core's createMaster + encode in one step: `vips thumbnail <in> <out>[<save>] <width> --height 10000000
/// --size down [--import-profile srgb] --export-profile srgb`.
pub fn thumbnail(input: &str, output: &str, width: i32, save_options: &str, import_srgb: bool) -> Result<Value, String> {
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let target = if save_options.is_empty() { output.to_owned() } else { format!("{output}[{save_options}]") };
    let c_output = CString::new(target).map_err(|_| "output has a zero byte")?;
    let height = CString::new("height").unwrap();
    let size = CString::new("size").unwrap();
    let import = CString::new("import_profile").unwrap();
    let export = CString::new("export_profile").unwrap();
    let srgb = CString::new("srgb").unwrap();

    let mut out: *mut VipsImage = std::ptr::null_mut();
    let ret = unsafe {
        if import_srgb {
            vips_thumbnail(c_input.as_ptr(), &mut out, width,
                height.as_ptr(), UNBOUNDED_HEIGHT, size.as_ptr(), VIPS_SIZE_DOWN,
                import.as_ptr(), srgb.as_ptr(), export.as_ptr(), srgb.as_ptr(), null::<c_char>())
        } else {
            vips_thumbnail(c_input.as_ptr(), &mut out, width,
                height.as_ptr(), UNBOUNDED_HEIGHT, size.as_ptr(), VIPS_SIZE_DOWN,
                export.as_ptr(), srgb.as_ptr(), null::<c_char>())
        }
    };
    if ret != 0 {
        return Err(take_error());
    }
    let image = Image(out);
    if unsafe { vips_image_write_to_file(image.0, c_output.as_ptr(), null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    Ok(describe(&image))
}

// ---------------------------------------------------------------- the photo ops of `/v1/media/run`

/// What core's VipsImageHeader has, plus the EXIF orientation and the ICC profile.
pub struct Info {
    pub width: i32,
    pub height: i32,
    pub bands: i32,
    /// `uchar`, `ushort`, `float`, ...
    pub format: String,
    /// `srgb`, `b-w`, `cmyk`, `rgb16`, `grey16`, `multiband`, ...
    pub interpretation: String,
    pub orientation: i32,
    pub icc: Option<Vec<u8>>,
}

impl Info {
    /// core: grey + alpha, or RGB + alpha (a 4-band CMYK image has no alpha).
    pub fn has_alpha_band(&self) -> bool {
        self.bands == 2 || (self.bands == 4 && self.interpretation != "cmyk")
    }
    /// core: fully opaque sample value for this band format.
    pub fn opaque_value(&self) -> f64 {
        if self.format == "ushort" { 65535.0 } else { 255.0 }
    }
    /// core: only 8-bit RGB takes the sRGB import profile.
    pub fn is_eight_bit_srgb(&self) -> bool {
        self.format == "uchar" && self.interpretation == "srgb"
    }
    /// Width and height after the EXIF orientation.
    pub fn display(&self) -> (i32, i32) {
        if (5..=8).contains(&self.orientation) { (self.height, self.width) } else { (self.width, self.height) }
    }
}

fn nick(enum_type: usize, value: c_int) -> String {
    let p = unsafe { vips_enum_nick(enum_type, value) };
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

fn info_of(image: &Image) -> Info {
    let mut orientation: c_int = 1;
    let key = CString::new("orientation").unwrap();
    if unsafe { vips_image_get_int(image.0, key.as_ptr(), &mut orientation) } != 0 {
        orientation = 1;
    }
    let icc_key = CString::new("icc-profile-data").unwrap();
    let mut data: *const c_void = null();
    let mut len = 0usize;
    let icc = (unsafe { vips_image_get_blob(image.0, icc_key.as_ptr(), &mut data, &mut len) } == 0 && !data.is_null())
        .then(|| unsafe { std::slice::from_raw_parts(data as *const u8, len) }.to_vec());
    unsafe { vips_error_clear() };
    Info {
        width: unsafe { vips_image_get_width(image.0) },
        height: unsafe { vips_image_get_height(image.0) },
        bands: unsafe { vips_image_get_bands(image.0) },
        format: nick(unsafe { vips_band_format_get_type() }, unsafe { vips_image_get_format(image.0) }),
        interpretation: nick(unsafe { vips_interpretation_get_type() }, unsafe { vips_image_get_interpretation(image.0) }),
        orientation,
        icc,
    }
}

/// The header of a file (no decode).
pub fn info(path: &str) -> Result<Info, String> {
    let c_path = CString::new(path).map_err(|_| "path has a zero byte")?;
    let image = Image(unsafe { vips_image_new_from_file(c_path.as_ptr(), null::<c_char>()) });
    if image.0.is_null() {
        return Err(take_error());
    }
    Ok(info_of(&image))
}

/// A decoded image in memory.
pub struct Master(Image);

impl Master {
    pub fn info(&self) -> Info {
        info_of(&self.0)
    }
}

/// core's createMaster: `vips thumbnail <in> <width> --height 10000000 --size down [--import-profile srgb]
/// --export-profile srgb|p3`, kept in memory (core writes a TIFF; this libvips has no TIFF saver).
pub fn master(input: &str, width: i32, import_srgb: bool, export_profile: &str) -> Result<Master, String> {
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let (height, size, import, export) = (c"height", c"size", c"import_profile", c"export_profile");
    let srgb = c"srgb";
    let profile = CString::new(export_profile).map_err(|_| "bad profile")?;
    let mut out: *mut VipsImage = std::ptr::null_mut();
    let ret = unsafe {
        if import_srgb {
            vips_thumbnail(c_input.as_ptr(), &mut out, width, height.as_ptr(), UNBOUNDED_HEIGHT, size.as_ptr(),
                VIPS_SIZE_DOWN, import.as_ptr(), srgb.as_ptr(), export.as_ptr(), profile.as_ptr(), null::<c_char>())
        } else {
            vips_thumbnail(c_input.as_ptr(), &mut out, width, height.as_ptr(), UNBOUNDED_HEIGHT, size.as_ptr(),
                VIPS_SIZE_DOWN, export.as_ptr(), profile.as_ptr(), null::<c_char>())
        }
    };
    if ret != 0 {
        return Err(take_error());
    }
    let lazy = Image(out);
    let memory = Image(unsafe { vips_image_copy_memory(lazy.0) });
    if memory.0.is_null() {
        return Err(take_error());
    }
    Ok(Master(memory))
}

/// core's bandMin (`vips stats`, column 0 of the band's row): the minimum sample value of one band.
pub fn band_min(m: &Master, band: i32) -> Result<f64, String> {
    let mut b: *mut VipsImage = std::ptr::null_mut();
    if unsafe { vips_extract_band(m.0 .0, &mut b, band, null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    let b = Image(b);
    let mut min = 0f64;
    if unsafe { vips_min(b.0, &mut min, null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    Ok(min)
}

/// The alpha band composited onto `rgb` (0..255, scaled to the opaque value of the band format: core scales
/// nothing, so its white is dark grey for a 16-bit image) and dropped. A grey image takes the first value.
pub fn flatten(m: &Master, rgb: [f64; 3]) -> Result<Master, String> {
    let info = m.info();
    let scale = info.opaque_value() / 255.0;
    let background = unsafe {
        if info.bands <= 2 {
            vips_array_double_newv(1, rgb[0] * scale)
        } else {
            vips_array_double_newv(3, rgb[0] * scale, rgb[1] * scale, rgb[2] * scale)
        }
    };
    let mut out: *mut VipsImage = std::ptr::null_mut();
    let ret = unsafe { vips_flatten(m.0 .0, &mut out, c"background".as_ptr(), background, null::<c_char>()) };
    unsafe { vips_area_unref(background) };
    if ret != 0 {
        return Err(take_error());
    }
    let flat = Image(out);
    let memory = Image(unsafe { vips_image_copy_memory(flat.0) });
    if memory.0.is_null() {
        return Err(take_error());
    }
    Ok(Master(memory))
}

/// core's encodeWebp: `vips thumbnail <master> <out>[<save>] <width> --height 10000000 --size down
/// [--export-profile srgb]`. `save` is the libvips save options (for example `Q=80,keep=none` or
/// `lossless,keep=icc`). Returns the width and height written.
pub fn encode(m: &Master, output: &str, width: i32, save: &str, to_srgb: bool) -> Result<(i32, i32), String> {
    let target = CString::new(format!("{output}[{save}]")).map_err(|_| "output has a zero byte")?;
    let (height, size, export) = (c"height", c"size", c"export_profile");
    let mut out: *mut VipsImage = std::ptr::null_mut();
    let ret = unsafe {
        if to_srgb {
            vips_thumbnail_image(m.0 .0, &mut out, width, height.as_ptr(), UNBOUNDED_HEIGHT, size.as_ptr(),
                VIPS_SIZE_DOWN, export.as_ptr(), c"srgb".as_ptr(), null::<c_char>())
        } else {
            vips_thumbnail_image(m.0 .0, &mut out, width, height.as_ptr(), UNBOUNDED_HEIGHT, size.as_ptr(),
                VIPS_SIZE_DOWN, null::<c_char>())
        }
    };
    if ret != 0 {
        return Err(take_error());
    }
    let image = Image(out);
    if unsafe { vips_image_write_to_file(image.0, target.as_ptr(), null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    Ok(unsafe { (vips_image_get_width(image.0), vips_image_get_height(image.0)) })
}

/// The whole image, decoded, turned upright and saved with `save` options (format from the extension of
/// `output`); no colour conversion and no resize. Returns the width and height written.
pub fn reencode(input: &str, output: &str, save: &str) -> Result<(i32, i32), String> {
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let image = Image(unsafe { vips_image_new_from_file(c_input.as_ptr(), null::<c_char>()) });
    if image.0.is_null() {
        return Err(take_error());
    }
    let mut upright: *mut VipsImage = std::ptr::null_mut();
    if unsafe { vips_autorot(image.0, &mut upright, null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    let upright = Image(upright);
    let target = CString::new(format!("{output}[{save}]")).map_err(|_| "output has a zero byte")?;
    if unsafe { vips_image_write_to_file(upright.0, target.as_ptr(), null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    Ok(unsafe { (vips_image_get_width(upright.0), vips_image_get_height(upright.0)) })
}

/// An animated WebP: every frame (`n=-1`), `width` wide (with `upscale` false, never wider than the source), saved
/// as an animated WebP with `save` options. libvips holds the frames of the source as one tall image (width ×
/// height × frames), so the caller's pixel limits must also cover the frames. FFmpeg has no animated WebP decoder,
/// so this is libvips.
pub fn animated_webp_sized(input: &str, output: &str, width: i32, save: &str, upscale: bool) -> Result<(i32, i32), String> {
    let size = if upscale { VIPS_SIZE_BOTH } else { VIPS_SIZE_DOWN };
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let target = CString::new(format!("{output}[{save}]")).map_err(|_| "output has a zero byte")?;
    let all = Image(unsafe { vips_image_new_from_file(c_input.as_ptr(), c"n".as_ptr(), -1 as c_int, null::<c_char>()) });
    if all.0.is_null() {
        return Err(take_error());
    }
    let mut out: *mut VipsImage = std::ptr::null_mut();
    let ret = unsafe {
        vips_thumbnail_image(all.0, &mut out, width, c"height".as_ptr(), UNBOUNDED_HEIGHT, c"size".as_ptr(),
            size, null::<c_char>())
    };
    if ret != 0 {
        return Err(take_error());
    }
    let image = Image(out);
    if unsafe { vips_image_write_to_file(image.0, target.as_ptr(), null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    let mut page_height: c_int = 0;
    let key = CString::new("page-height").unwrap();
    let h = if unsafe { vips_image_get_int(image.0, key.as_ptr(), &mut page_height) } == 0 {
        page_height
    } else {
        unsafe { vips_image_get_height(image.0) }
    };
    unsafe { vips_error_clear() };
    Ok((unsafe { vips_image_get_width(image.0) }, h))
}

/// How long each frame of an animation is shown, in milliseconds (libvips's `delay`); empty for a still image or
/// one with no delays.
pub fn frame_delays(input: &str) -> Result<Vec<i32>, String> {
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let all = Image(unsafe { vips_image_new_from_file(c_input.as_ptr(), c"n".as_ptr(), -1 as c_int, null::<c_char>()) });
    if all.0.is_null() {
        return Err(take_error());
    }
    let mut data: *mut c_int = std::ptr::null_mut();
    let mut n: c_int = 0;
    let key = CString::new("delay").unwrap();
    if unsafe { vips_image_get_array_int(all.0, key.as_ptr(), &mut data, &mut n) } != 0 || data.is_null() || n <= 0 {
        unsafe { vips_error_clear() };
        return Ok(Vec::new());
    }
    Ok(unsafe { std::slice::from_raw_parts(data, n as usize) }.to_vec())
}

/// Frame `page` (from 0) of an animation, at most `width` wide, as a PNG with no metadata.
pub fn page_png(input: &str, page: i32, width: i32, output: &str) -> Result<(), String> {
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let one = Image(unsafe { vips_image_new_from_file(c_input.as_ptr(), c"page".as_ptr(), page as c_int, null::<c_char>()) });
    if one.0.is_null() {
        return Err(take_error());
    }
    let mut out: *mut VipsImage = std::ptr::null_mut();
    let ret = unsafe {
        vips_thumbnail_image(one.0, &mut out, width, c"height".as_ptr(), UNBOUNDED_HEIGHT, c"size".as_ptr(),
            VIPS_SIZE_DOWN, null::<c_char>())
    };
    if ret != 0 {
        return Err(take_error());
    }
    let image = Image(out);
    let target = CString::new(format!("{output}[keep=none]")).map_err(|_| "output has a zero byte")?;
    if unsafe { vips_image_write_to_file(image.0, target.as_ptr(), null::<c_char>()) } != 0 {
        return Err(take_error());
    }
    Ok(())
}
