//! Links the system media libraries without any crate: it runs `pkg-config` and `cc` directly.
//!
//! - shim.c reads the ffmpeg structs (AVFormatContext, AVStream, AVCodecParameters), so the Rust code never depends
//!   on their memory layout. It is compiled with the ffmpeg flags into a static library.
//! - libvips and MagickWand have plain C functions; Rust declares them itself (src/vips.rs, src/magick.rs).

use std::env;
use std::path::PathBuf;
use std::process::Command;

const FFMPEG: &[&str] = &["libavformat", "libavcodec", "libavutil"];
const OTHERS: &[&str] = &["vips", "MagickWand"];

fn pkg_config(args: &[&str], libs: &[&str]) -> Vec<String> {
    let out = Command::new("pkg-config")
        .args(args)
        .args(libs)
        .output()
        .expect("pkg-config must be installed");
    if !out.status.success() {
        panic!("pkg-config {:?} {:?} failed: {}", args, libs, String::from_utf8_lossy(&out.stderr));
    }
    String::from_utf8(out.stdout).unwrap().split_whitespace().map(str::to_owned).collect()
}

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=src/shim.c");

    // 1. shim.c -> libmmpshim.a
    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let object = out_dir.join("shim.o");
    let status = Command::new(&cc)
        .args(["-c", "-O2", "-fPIC", "-Wall", "-Wno-deprecated-declarations", "src/shim.c", "-o"])
        .arg(&object)
        .args(pkg_config(&["--cflags"], FFMPEG))
        .status()
        .expect("a C compiler must be installed");
    assert!(status.success(), "compiling src/shim.c failed");
    let archive = out_dir.join("libmmpshim.a");
    let _ = std::fs::remove_file(&archive);
    let status = Command::new("ar").arg("rcs").arg(&archive).arg(&object).status().expect("ar must be installed");
    assert!(status.success(), "ar failed");
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=mmpshim");

    // 2. The shared libraries: ffmpeg, libvips (with glib), MagickWand.
    let all: Vec<&str> = FFMPEG.iter().chain(OTHERS.iter()).copied().collect();
    for flag in pkg_config(&["--libs"], &all) {
        if let Some(dir) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(lib) = flag.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
