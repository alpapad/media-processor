//! Links libvips and ImageMagick 7 (MagickWand) statically, from the prefix the Dockerfile builds
//! (PKG_CONFIG_PATH=/opt/static/lib/pkgconfig). FFmpeg is linked by ffmpeg-sys-next the same way.
//! With `-C target-feature=+crt-static` the linker runs with -static, so every -l resolves to a .a file.
//!
//! It also reads the ImageMagick enum values that src/magick.rs needs from the real headers (a small C program),
//! so they can never be the values of another ImageMagick version.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    pkg_config::Config::new().statik(true).probe("vips").expect("pkg-config: vips");
    let magick = pkg_config::Config::new()
        .statik(true)
        .probe("MagickWand-7.Q16HDRI")
        .expect("pkg-config: MagickWand-7.Q16HDRI");
    // libheif, zimg and ImageMagick have C++ parts.
    println!("cargo:rustc-link-lib=stdc++");

    let src = out.join("magick_consts.c");
    std::fs::write(
        &src,
        r#"#include <stdio.h>
#include <MagickWand/MagickWand.h>
int main(void) {
  printf("pub const MAP_RESOURCE: c_int = %d;\n", (int) MapResource);
  printf("pub const MEMORY_RESOURCE: c_int = %d;\n", (int) MemoryResource);
  printf("pub const AREA_RESOURCE: c_int = %d;\n", (int) AreaResource);
  printf("pub const DISK_RESOURCE: c_int = %d;\n", (int) DiskResource);
  printf("pub const WIDTH_RESOURCE: c_int = %d;\n", (int) WidthResource);
  printf("pub const HEIGHT_RESOURCE: c_int = %d;\n", (int) HeightResource);
  printf("pub const UNDEFINED_FILTER: c_int = %d;\n", (int) UndefinedFilter);
  printf("pub const SRGB_COLORSPACE: c_int = %d;\n", (int) sRGBColorspace);
  return 0;
}
"#,
    )
    .unwrap();
    let exe = out.join("magick_consts");
    let mut cc = Command::new(std::env::var("HOST_CC").unwrap_or_else(|_| "cc".into()));
    cc.arg(&src).arg("-o").arg(&exe);
    for dir in &magick.include_paths {
        cc.arg(format!("-I{}", dir.display()));
    }
    for (k, v) in &magick.defines {
        cc.arg(match v {
            Some(v) => format!("-D{k}={v}"),
            None => format!("-D{k}"),
        });
    }
    let status = cc.status().expect("cannot run cc");
    assert!(status.success(), "compiling magick_consts.c failed");
    let consts = Command::new(&exe).output().expect("cannot run magick_consts");
    assert!(consts.status.success());
    std::fs::write(out.join("magick_consts.rs"), consts.stdout).unwrap();
    // src/dovi_shim.c reads FFmpeg's Dolby Vision structs with FFmpeg's own headers (no Rust bindings for them).
    // ffmpeg-sys-next links libavutil; here only its include path is needed.
    let avutil = pkg_config::Config::new()
        .statik(true)
        .cargo_metadata(false)
        .probe("libavutil")
        .expect("pkg-config: libavutil");
    cc::Build::new().file("src/dovi_shim.c").includes(&avutil.include_paths).warnings(true).compile("mmp_dovi");
    println!("cargo:rerun-if-changed=src/dovi_shim.c");
    println!("cargo:rerun-if-changed=build.rs");
}
