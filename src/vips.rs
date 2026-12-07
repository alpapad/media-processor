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
}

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
