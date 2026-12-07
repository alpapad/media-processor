//! ImageMagick 7 (MagickWand, linked statically, configuration built in): the fallback of core's MagickRunner for
//! photos that libvips cannot read. `convert -limit memory .. -limit map .. [-define jpeg:size=..] <in> -auto-orient
//! -resize CxC> -colorspace sRGB -strip <out>`. The enum values are ImageMagick 7's (MagickCore/resource_.h,
//! MagickCore/colorspace.h, MagickCore/resample.h); build.rs reads them from the headers.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};

use serde_json::{json, Value};

type Wand = c_void;
type MagickBool = c_uint;

extern "C" {
    fn MagickWandGenesis();
    fn NewMagickWand() -> *mut Wand;
    fn DestroyMagickWand(wand: *mut Wand) -> *mut Wand;
    fn MagickSetResourceLimit(kind: c_int, limit: u64) -> MagickBool;
    fn MagickSetOption(wand: *mut Wand, key: *const c_char, value: *const c_char) -> MagickBool;
    fn MagickReadImage(wand: *mut Wand, path: *const c_char) -> MagickBool;
    fn MagickWriteImage(wand: *mut Wand, path: *const c_char) -> MagickBool;
    fn MagickAutoOrientImage(wand: *mut Wand) -> MagickBool;
    fn MagickResizeImage(wand: *mut Wand, columns: usize, rows: usize, filter: c_int) -> MagickBool;
    fn MagickTransformImageColorspace(wand: *mut Wand, colorspace: c_int) -> MagickBool;
    fn MagickStripImage(wand: *mut Wand) -> MagickBool;
    fn MagickGetImageWidth(wand: *mut Wand) -> usize;
    fn MagickGetImageHeight(wand: *mut Wand) -> usize;
    fn MagickGetImageFormat(wand: *mut Wand) -> *mut c_char;
    fn MagickGetException(wand: *mut Wand, severity: *mut c_int) -> *mut c_char;
    fn MagickRelinquishMemory(memory: *mut c_void) -> *mut c_void;
    fn GetMagickVersion(version: *mut usize) -> *const c_char;
}

// MAP_RESOURCE, MEMORY_RESOURCE, UNDEFINED_FILTER, SRGB_COLORSPACE: read from the headers by build.rs.
include!(concat!(env!("OUT_DIR"), "/magick_consts.rs"));

/// Starts ImageMagick in this (worker) process with core's resource limits.
pub fn init(memory_limit: u64, map_limit: u64) -> String {
    unsafe {
        MagickWandGenesis();
        MagickSetResourceLimit(MEMORY_RESOURCE, memory_limit);
        MagickSetResourceLimit(MAP_RESOURCE, map_limit);
        let mut number = 0usize;
        CStr::from_ptr(GetMagickVersion(&mut number)).to_string_lossy().into_owned()
    }
}

struct WandGuard(*mut Wand);

impl Drop for WandGuard {
    fn drop(&mut self) {
        unsafe { DestroyMagickWand(self.0) };
    }
}

fn error(wand: &WandGuard, what: &str) -> String {
    let mut severity: c_int = 0;
    let message = unsafe { MagickGetException(wand.0, &mut severity) };
    let text = if message.is_null() {
        String::new()
    } else {
        let text = unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned();
        unsafe { MagickRelinquishMemory(message.cast()) };
        text
    };
    format!("{what}: {}", if text.is_empty() { "ImageMagick failed" } else { &text })
}

fn check(ok: MagickBool, wand: &WandGuard, what: &str) -> Result<(), String> {
    if ok != 0 { Ok(()) } else { Err(error(wand, what)) }
}

/// Upright, at most `cap` x `cap` (never upscaled), sRGB, no metadata. The output format comes from its extension.
pub fn normalize(input: &str, output: &str, cap: usize, jpeg_size_hint: Option<&str>) -> Result<Value, String> {
    let c_input = CString::new(input).map_err(|_| "input has a zero byte")?;
    let c_output = CString::new(output).map_err(|_| "output has a zero byte")?;
    let wand = WandGuard(unsafe { NewMagickWand() });
    if let Some(hint) = jpeg_size_hint {
        let key = CString::new("jpeg:size").unwrap();
        let value = CString::new(hint).map_err(|_| "jpeg_size has a zero byte")?;
        unsafe { MagickSetOption(wand.0, key.as_ptr(), value.as_ptr()) };
    }
    check(unsafe { MagickReadImage(wand.0, c_input.as_ptr()) }, &wand, "read")?;
    let format = unsafe {
        let raw = MagickGetImageFormat(wand.0);
        let text = CStr::from_ptr(raw).to_string_lossy().into_owned();
        MagickRelinquishMemory(raw.cast());
        text
    };
    let (source_width, source_height) = unsafe { (MagickGetImageWidth(wand.0), MagickGetImageHeight(wand.0)) };
    check(unsafe { MagickAutoOrientImage(wand.0) }, &wand, "auto-orient")?;

    // -resize CxC> : shrink only, keep the aspect ratio.
    let (width, height) = unsafe { (MagickGetImageWidth(wand.0), MagickGetImageHeight(wand.0)) };
    if width > cap || height > cap {
        let scale = (cap as f64 / width as f64).min(cap as f64 / height as f64);
        let new_width = ((width as f64 * scale).round() as usize).max(1);
        let new_height = ((height as f64 * scale).round() as usize).max(1);
        check(unsafe { MagickResizeImage(wand.0, new_width, new_height, UNDEFINED_FILTER) }, &wand, "resize")?;
    }
    check(unsafe { MagickTransformImageColorspace(wand.0, SRGB_COLORSPACE) }, &wand, "colorspace")?;
    check(unsafe { MagickStripImage(wand.0) }, &wand, "strip")?;
    check(unsafe { MagickWriteImage(wand.0, c_output.as_ptr()) }, &wand, "write")?;

    let (out_width, out_height) = unsafe { (MagickGetImageWidth(wand.0), MagickGetImageHeight(wand.0)) };
    Ok(json!({
        "source_format": format,
        "source_width": source_width as u64,
        "source_height": source_height as u64,
        "width": out_width as u64,
        "height": out_height as u64,
    }))
}
